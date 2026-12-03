// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::fmt;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop};
use core::ptr::{self, NonNull};

use super::node::NodeRef;
use super::util::{
    Allocations, Allocator, InsertError, Item, Key, NoopObserver, Observer, PathTracker, Position,
    btree_check,
};

type TreeNode<K, V, O, const N: usize, const C: bool, const PB: usize, const NB: usize> =
    NodeRef<K, V, <O as Observer<K, V>>::State, N, C, PB, NB>;
type Location<K, V, O, const N: usize, const C: bool, const PB: usize, const NB: usize> =
    Position<TreeNode<K, V, O, N, C, PB, NB>>;
type Path<K, V, O, const N: usize, const C: bool, const PB: usize, const NB: usize> =
    PathTracker<TreeNode<K, V, O, N, C, PB, NB>>;

/// Unwraps a node that the tree's structure guarantees: the root of a nonempty tree, the endpoint
/// links of an intermediate root, a path entry, or the leaf of a valid position. Checked only with
/// `VALIDATE`.
///
/// # Safety
/// `node` is `Some`.
#[inline]
#[track_caller]
unsafe fn node_of<
    K: Key,
    V,
    S: Copy + Default,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
>(
    node: Option<NodeRef<K, V, S, N, C, PB, NB>>,
) -> NodeRef<K, V, S, N, C, PB, NB> {
    btree_check!(C, node.is_some(), "missing node");
    // SAFETY: The caller guarantees the node exists.
    unsafe { node.unwrap_unchecked() }
}

/// The node size of a tree that does not choose one: the default `NODE_SIZE` of every type here.
pub const DEFAULT_NODE_SIZE: usize = 256;

/// The default `PREV_DATA_BITS` and `NEXT_DATA_BITS`: how many low bits of each node link hold
/// packed data (see `fbl::PackedPointer`). Every node block is at least 32 bytes on a 64-bit
/// target, so five bits are always free, and they hold every layout with at most 31 items per
/// node. A layout that needs more (and whose smallest node is aligned enough to provide them)
/// passes larger values; a combination that does not fit is rejected at compile time.
pub const DEFAULT_DATA_BITS: usize = 5;

/// A dense ordered container with inline owned values and fallible node allocation.
/// Values' destructors and observer callbacks must not unwind through a mutation. If they do,
/// the detached tree is leaked rather than exposing partially moved values or freed nodes.
#[repr(C)]
pub struct BTree<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V> = NoopObserver,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> {
    /// If the tree is empty the root is always `None`, otherwise the root can be one of:
    ///
    ///  * A leaf node of varying size.
    ///  * An intermediate node of varying size.
    ///
    /// Whether the root is a leaf or intermediate node is known by querying `is_leaf()` on it.
    /// Nodes (intermediate or leaf) in the tree are never empty, and intermediate nodes always hold
    /// at least two items (as holding one item is redundant). All non root nodes are of the same
    /// final (i.e. largest) size.
    ///
    /// As this is a B+tree variant all leaf nodes are at the same 'depth' in the tree, and only
    /// leaf nodes hold user supplied data. The actual depth of the tree is not recorded, and
    /// traversal instead knows when it has found the leaf by checking `is_leaf()` on the node.
    ///
    /// The Nodes store a prev/next link that can take on different meanings. For leaf nodes, all
    /// leaf nodes participate in being part of a doubly linked list through these links. This
    /// allows for efficient forwards/backwards traversal of cursors.
    /// For the root node, when it is not a leaf, the prev/next links are used to store the left
    /// most and right most leaf nodes respectively. This allows for `first()` and `end()` to not
    /// require walking through the tree. Storing them in the root node, although requiring an
    /// extra indirection, saves space.
    /// Other (non root) intermediate nodes do not use the prev/next links.
    root: Option<TreeNode<K, V, O, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>>,
    allocator: A,
}

// SAFETY: Moving the tree transfers exclusive ownership of its allocations and inline contents.
unsafe impl<
    K: Key + Send,
    V: Send,
    A: Allocator + Send,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Send for BTree<K, V, A, O, N, C, PB, NB>
where
    O::State: Send,
{
}
// SAFETY: Shared operations only read nodes, values, and states; mutation requires an exclusive
// borrow.
unsafe impl<
    K: Key + Sync,
    V: Sync,
    A: Allocator + Sync,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Sync for BTree<K, V, A, O, N, C, PB, NB>
where
    O::State: Sync,
{
}

/// Action returned by the `subtree` callback of [`BTree::walk`] to control traversal of an
/// intermediate node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtreeAction {
    /// Descend into the subtree's children.
    Descend,
    /// Skip this subtree and continue to the next sibling.
    Skip,
    /// Terminate the walk early and return `Ok(())`.
    Stop,
}

/// Action returned by the `leaf` callback of [`BTree::walk`] to control traversal after visiting a
/// leaf node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafAction {
    /// Continue walking to the next leaf.
    Continue,
    /// Terminate the walk early and return `Ok(())`.
    Stop,
}

/// Allocation and value counts, calculated by walking the entire tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Utilization<const NODE_SIZE: usize = DEFAULT_NODE_SIZE> {
    /// Size in bytes of the root node (0 if the tree is empty).
    pub root_size_bytes: usize,
    /// Number of non-root nodes in the tree (each of size `NODE_SIZE`).
    pub num_non_root_nodes: u32,
    /// Total number of key-value pairs stored across all leaf nodes.
    pub stored_values: usize,
}
impl<const NODE_SIZE: usize> Utilization<NODE_SIZE> {
    /// Helper to calculate, in bytes, the total size of all nodes in the tree. This serves to
    /// represent all outstanding allocations against the [`Allocator`] interface.
    pub fn nodes_in_bytes(&self) -> u64 {
        self.root_size_bytes as u64 + u64::from(self.num_non_root_nodes) * NODE_SIZE as u64
    }
}

impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> BTree<K, V, A, O, N, C, PB, NB>
{
    /// Creates an empty tree that allocates its nodes from `allocator`. A key, value and state
    /// layout that the node packing cannot represent, or a `NODE_SIZE` that the allocator does not
    /// serve, is rejected at compile time.
    pub const fn new(allocator: A) -> Self {
        const {
            TreeNode::<K, V, O, N, C, PB, NB>::check_layout();
            assert!(N <= A::MAX_NODE_SIZE, "NODE_SIZE exceeds what the allocator serves");
            // Keeps every sum of two node counts within `u32`.
            assert!(
                TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES <= u32::MAX / 2,
                "MAX_VALUES exceeds u32::MAX / 2"
            );
        }
        Self { root: None, allocator }
    }
    /// Returns whether the tree holds no items.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }
    /// Returns a cursor to the first item, or `end()` if the tree is empty.
    #[inline]
    pub fn first(&self) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self, pos: self.first_position() }
    }
    /// Returns a cursor to the last item, or `end()` if the tree is empty.
    #[inline]
    pub fn last(&self) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self, pos: self.last_position() }
    }
    /// Returns the past-the-end cursor. It names no item; `move_prev` from it reaches the last
    /// item.
    #[inline]
    pub fn end(&self) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self, pos: self.end_position() }
    }
    /// As [`first`](Self::first), with an exclusive cursor.
    #[inline]
    pub fn first_mut(&mut self) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.first_position();
        CursorMut { tree: self, pos }
    }
    /// As [`last`](Self::last), with an exclusive cursor.
    #[inline]
    pub fn last_mut(&mut self) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.last_position();
        CursorMut { tree: self, pos }
    }
    /// As [`end`](Self::end), with an exclusive cursor.
    #[inline]
    pub fn end_mut(&mut self) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.end_position();
        CursorMut { tree: self, pos }
    }
    /// Return a cursor to the item whose key is exactly `key`, or `end()` if no such item.
    pub fn find(&self, key: &K) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self, pos: self.find_position(key) }
    }
    /// Return a cursor to the first item whose key is greater than or equal to `key`, or `end()`
    /// if no such item.
    pub fn lower_bound(&self, key: &K) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        let mut pos = self.upper_bound_slot_internal(key, None, None);
        // In the case where the key exists we may have overshot with upper_bound, so check the
        // previous slot (if it exists).
        // SAFETY: `pos` is in a live leaf of this borrowed tree (possibly one past its items), or
        // has no node for an empty tree.
        unsafe { pos.move_prev() };
        // SAFETY: `position_valid(pos)` ensures `pos.node` is a live leaf and `pos.index` is a
        // valid item index, so its key is readable.
        let before = unsafe { Self::position_valid(pos).then(|| node_of(pos.node).key(pos.index)) };
        if before.is_none_or(|found| found < *key) {
            // SAFETY: `pos` belongs to a live leaf of this borrowed tree, or has no node.
            unsafe { pos.move_next() };
        }
        Cursor { tree: self, pos }
    }
    /// Return a cursor to the first item whose key is strictly greater than `key`, or `end()` if
    /// no such item.
    pub fn upper_bound(&self, key: &K) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        let mut pos = self.upper_bound_slot_internal(key, None, None);
        // upper_bound_slot_internal may return an invalid index to a leaf node, in which case need
        // to update to make it valid. See the helper method for more details.
        // SAFETY: The slot is in a live leaf of this borrowed tree, or has no node (empty tree).
        unsafe {
            pos.wrap_to_next();
        }
        Cursor { tree: self, pos }
    }
    /// As [`find`](Self::find), with an exclusive cursor.
    pub fn find_mut(&mut self, key: &K) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.find_position(key);
        CursorMut { tree: self, pos }
    }
    /// As [`lower_bound`](Self::lower_bound), with an exclusive cursor.
    pub fn lower_bound_mut(&mut self, key: &K) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.lower_bound(key).pos;
        CursorMut { tree: self, pos }
    }
    /// As [`upper_bound`](Self::upper_bound), with an exclusive cursor.
    pub fn upper_bound_mut(&mut self, key: &K) -> CursorMut<'_, K, V, A, O, N, C, PB, NB> {
        let pos = self.upper_bound(key).pos;
        CursorMut { tree: self, pos }
    }
    /// Returns the value stored with exactly `key`, if any.
    pub fn get(&self, key: &K) -> Option<&V> {
        self.find(key).value()
    }
    /// Returns whether the tree holds an item with exactly `key`.
    pub fn contains_key(&self, key: &K) -> bool {
        self.find(key).is_valid()
    }
    /// Inserts the provided value using the specified key, returning a cursor to the new item.
    ///
    /// Inserting a duplicate key fails with [`InsertError::DuplicateKey`]. If nodes needed to,
    /// but could not be, allocated, or the tree would exceed its fixed depth limit, it fails with
    /// [`InsertError::OutOfMemory`]. In both cases the value is handed back and the tree is left
    /// in an unmodified state.
    ///
    /// To insert near a known position, use [`CursorMut::insert`] with a cursor as the hint.
    pub fn insert(
        &mut self,
        key: K,
        value: V,
    ) -> Result<CursorMut<'_, K, V, A, O, N, C, PB, NB>, InsertError<V>> {
        // SAFETY: `Item::new` makes a new leaf item owning `value`.
        let pos = self.mutate(|tree| unsafe { tree.insert_internal(Item::new(key, value)) })?;
        // Checks that the returned position is the one `find` gives for the key. This searches the
        // tree again, so it is made with `VALIDATE` only.
        btree_check!(C, pos == self.find_position(&key));
        Ok(CursorMut { tree: self, pos })
    }
    /// Removes the item whose key is exactly `key` and returns ownership of it, or `None` if there
    /// is no such item.
    pub fn remove(&mut self, key: &K) -> Option<(K, V)> {
        self.find_mut(key).remove()
    }
    /// Clears all content from the tree, returning it to the empty state. Every value is dropped.
    pub fn clear(&mut self) {
        self.mutate(|tree| tree.clear_internal());
    }
    /// Returns a double-ended iterator over the items in key order.
    #[inline]
    pub fn iter(&self) -> Iter<'_, K, V, A, O, N, C, PB, NB> {
        Iter { tree: self, front: self.first_position(), end: self.end_position() }
    }
    /// Efficiently walks the tree, leveraging the augmented state at each node to potentially
    /// prune entire subtrees from the traversal.
    ///
    /// `subtree` is called for each intermediate node. Returning `Descend` will cause the walk to
    /// descend into the node's children. Returning `Skip` will skip the subtree entirely.
    ///
    /// `leaf` is called for each leaf node with an iterator over the items in the leaf.
    ///
    /// Both can return `Stop` to terminate the walk early and return `Ok`. Any error will also
    /// terminate the walk and be returned to the caller.
    pub fn walk<'a, E, Subtree, Leaf>(
        &'a self,
        mut subtree: Subtree,
        mut leaf: Leaf,
    ) -> Result<(), E>
    where
        Subtree: FnMut(&'a O::State) -> Result<SubtreeAction, E>,
        Leaf: FnMut(&'a O::State, Iter<'a, K, V, A, O, N, C, PB, NB>) -> Result<LeafAction, E>,
    {
        let Some(root) = self.root else {
            return Ok(());
        };
        // `cur` points to the parent of the node we are about to process. We initialize it to
        // `None` as a fake parent for the `root` node. This elegantly allows the backtracking
        // logic to naturally terminate the traversal when `cur` is restored to `None`.
        let mut cur: Option<TreeNode<K, V, O, N, C, PB, NB>> = None;
        let mut path = PathTracker::new();
        let mut index = 0;
        loop {
            // If `cur` is `None`, we are on the first iteration and should process the `root`.
            // Otherwise, we fetch the child node from the current index in `cur`.
            // SAFETY: `cur`, if any, is a live intermediate node of this borrowed tree, and `index`
            // is below its count: it is 0 after a descent and is checked after every advance. So
            // `next` is a live node, whose header and state stay readable for the tree borrow.
            let (next, is_leaf, state) = unsafe {
                let next = cur.map_or(root, |node| node.child(index));
                (next, next.is_leaf(), next.aug_state())
            };
            if !is_leaf {
                // Evaluate the intermediate node's augmented state.
                match subtree(state)? {
                    SubtreeAction::Descend => {
                        // If the subtree callback succeeds, descend into the first child.
                        // We push the current node (`cur`) and `index` to the path. On the
                        // very first descent from the root, this pushes `{None, 0}`, which
                        // acts as the termination marker.
                        path.push(Position { node: cur, index });
                        cur = Some(next);
                        index = 0;
                        continue;
                    }
                    // Skip means skip this subtree and continue to the next sibling.
                    SubtreeAction::Skip => {}
                    SubtreeAction::Stop => return Ok(()),
                }
            } else {
                // Evaluate the leaf node's content.
                // SAFETY: `next` is a live leaf, which is never empty, and its links are live.
                let items = unsafe {
                    let mut end = Position { node: Some(next), index: next.count() - 1 };
                    end.move_next();
                    Iter { tree: self, front: Position { node: Some(next), index: 0 }, end }
                };
                // Leaves have no children, so `Continue` just advances to the next
                // sibling/ancestor below.
                if leaf(state, items)? == LeafAction::Stop {
                    return Ok(());
                }
            }
            // Advance to the next item in the current node. If we have exhausted the children
            // of the current node, traverse back up the path until we find an ancestor with
            // remaining unvisited children.
            index += 1;
            // SAFETY: `cur` and every node on the path are live intermediate nodes of this tree.
            while cur.is_some_and(|node| unsafe { !node.valid_index(index) }) {
                let parent = path.pop();
                cur = parent.node;
                index = parent.index + 1;
            }
            if cur.is_none() {
                return Ok(());
            }
        }
    }
    /// Walks the tree and counts how many nodes there are and how utilized they are. This method is
    /// essentially O(N) as all nodes must be walked.
    // TODO(https://fxbug.dev/494059275): Provide an option to select between persistently
    // storing this utilization, at the cost of increasing the storage of the BTree struct, and
    // having this be a slow method.
    pub fn calculate_utilization_slow(&self) -> Utilization<N> {
        let mut util = Utilization::default();
        let Some(root) = self.root else {
            return util;
        };
        let mut path = PathTracker::new();
        let mut cur = root;
        let mut index = 0;
        // SAFETY: `root` is the live root of this shared tree.
        let (root_size, root_is_leaf, root_count) =
            unsafe { (root.size_bytes(), root.is_leaf(), root.count()) };
        util.root_size_bytes = root_size;
        if root_is_leaf {
            util.stored_values = root_count as usize;
            return util;
        }
        loop {
            // Walk down and left to the next leaf.
            loop {
                // SAFETY: `cur` is a live node of this shared tree, and `index` is below its count
                // when intermediate.
                let child = unsafe { (!cur.is_leaf()).then(|| cur.child(index)) };
                let Some(child) = child else {
                    break;
                };
                path.push(Position { node: Some(cur), index });
                cur = child;
                util.num_non_root_nodes += 1;
                index = 0;
            }
            // SAFETY: `cur` is a live leaf of this shared tree.
            util.stored_values += unsafe { cur.count() as usize };
            // Walk up and right until we find a valid slot.
            loop {
                let parent = path.pop();
                // SAFETY: `parent.node` is a live intermediate node on `path`.
                let (parent_node, has_next) = unsafe {
                    let parent_node = node_of(parent.node);
                    (parent_node, parent_node.valid_index(parent.index + 1))
                };
                cur = parent_node;
                index = parent.index + 1;
                if cur == root || has_next {
                    break;
                }
            }
            // SAFETY: `cur` is a live intermediate node of this shared tree.
            if unsafe { !cur.valid_index(index) } {
                return util;
            }
        }
    }
    /// Debug helper that checks key ordering, leaf links, depth, and augmented state, intended for
    /// use in unittests and/or during development. Is implemented using recursion and returns
    /// `false` on an invalid tree, or panics when `VALIDATE` is on.
    ///
    /// The traversal itself trusts the tree's structure (child pointers and counts), which no `Key`
    /// or `Observer` implementation can corrupt.
    pub fn debug_validate_tree(&self) -> bool {
        let Some(root) = self.root else {
            return true;
        };
        let mut last_leaf = None;
        let mut leaf_depth = None;
        // SAFETY: `root` is the live root of this shared tree, and its first key is only read when
        // it has at least one item.
        let root_min =
            unsafe { if root.is_leaf() || root.is_empty() { None } else { Some(root.key(0)) } };
        let mut valid = root_min.is_none_or(|min| min == K::MIN);
        // The rightmost path has no upper bound: the order of the keys in each node and the
        // `last_leaf` check below already put every key at or below the last one.
        // SAFETY: `root` and every node reached from it are live nodes of this shared tree.
        valid &=
            unsafe { Self::subtree_valid(root, K::MIN, None, 0, &mut last_leaf, &mut leaf_depth) };
        valid &= last_leaf == self.right_most_leaf();
        if let Some(last) = last_leaf {
            // SAFETY: `last` is a live leaf of this shared tree.
            valid &= unsafe { last.next().is_none() };
        }
        // SAFETY: `left_most_leaf()` returns a live leaf of this shared tree if nonempty.
        valid &= self.left_most_leaf().is_some_and(|leaf| unsafe { leaf.prev().is_none() });
        // This reports validity, so without `VALIDATE` an invalid tree returns `false`.
        btree_check!(C, valid, "invalid tree");
        valid
    }

    // Private helpers.

    /// Detach before user code can run during a mutation. ManuallyDrop deliberately leaks on
    /// unwinding, since an interrupted bitwise transfer need not leave a traversable tree.
    fn mutate<R>(&mut self, f: impl FnOnce(&mut BTree<K, V, &mut A, O, N, C, PB, NB>) -> R) -> R {
        let mut working =
            ManuallyDrop::new(BTree { root: self.root.take(), allocator: &mut self.allocator });
        let result = f(&mut working);
        self.root = working.root.take();
        result
    }
    /// If the root node exists, and is not a leaf node, then the otherwise unused left/right links
    /// are used to store the left most and right most leaf nodes, of which helpers to retrieve are
    /// provided here.
    #[inline]
    fn left_most_leaf(&self) -> Option<TreeNode<K, V, O, N, C, PB, NB>> {
        self.root.map(|root| {
            // SAFETY: The shared tree owns this live root and its endpoint links.
            unsafe {
                if root.is_leaf() {
                    return root;
                }
                let left = node_of(root.prev());
                btree_check!(C, left.is_leaf() && left.prev().is_none());
                left
            }
        })
    }
    /// See `left_most_leaf`.
    #[inline]
    fn right_most_leaf(&self) -> Option<TreeNode<K, V, O, N, C, PB, NB>> {
        self.root.map(|root| {
            // SAFETY: The shared tree owns this live root and its endpoint links.
            unsafe {
                if root.is_leaf() {
                    return root;
                }
                let right = node_of(root.next());
                btree_check!(C, right.is_leaf() && right.next().is_none());
                right
            }
        })
    }
    #[inline]
    fn first_position(&self) -> Location<K, V, O, N, C, PB, NB> {
        Position { node: self.left_most_leaf(), index: 0 }
    }
    #[inline]
    fn end_position(&self) -> Location<K, V, O, N, C, PB, NB> {
        let node = self.right_most_leaf();
        Position {
            node,
            index: if node.is_some() { TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES } else { 0 },
        }
    }
    #[inline]
    fn last_position(&self) -> Location<K, V, O, N, C, PB, NB> {
        let mut pos = self.end_position();
        // SAFETY: The endpoint and its links are live for this tree borrow.
        unsafe {
            pos.move_prev();
        }
        pos
    }

    /// Helper that searches the tree for an upper bound target. Due to how intermediate nodes work
    /// this will always return the node that key is either in, or should be inserted into. This
    /// can result in an index that is one past the end of the items in the node (i.e. an invalid
    /// index) and the caller is responsible for fixing / handling this. An empty tree has no such
    /// node and yields the default position.
    /// Accepts an optional target node to cease traversing at (this allows finding the parent of
    /// another node), and an optional PathTracker to record walk for more efficient parent
    /// finding. `target` is only compared, never dereferenced, which is why this helper is safe.
    /// Always inlined: with `VALIDATE` (or debug-build precondition checks) the checks inflate it
    /// past LLVM's inlining threshold, which would cost every search a call.
    #[inline(always)]
    fn upper_bound_slot_internal(
        &self,
        key: &K,
        target: Option<TreeNode<K, V, O, N, C, PB, NB>>,
        mut path: Option<&mut Path<K, V, O, N, C, PB, NB>>,
    ) -> Location<K, V, O, N, C, PB, NB> {
        let Some(mut cur) = self.root else {
            return Position::default();
        };
        // SAFETY: Each child is owned by the live tree. child_index never compares the first
        // bound, so it returns a valid child index whatever `Ord` does (a key below a wrong
        // `Key::MIN` descends into child 0).
        unsafe {
            loop {
                if Some(cur) == target || cur.is_leaf() {
                    return Position { node: Some(cur), index: cur.upper_bound(key) };
                }
                let index = cur.child_index(key);
                if let Some(path) = &mut path {
                    path.push(Position { node: Some(cur), index });
                }
                cur = cur.child(index);
            }
        }
    }
    /// The position of the item whose key is exactly `key`, or the end position.
    ///
    /// The leaf the search lands in is the only one that can hold `key`, in the slot just before
    /// the upper bound (the same fact that makes duplicate detection O(1) in insert), so this
    /// compares that one slot instead of going through `lower_bound`: one compare on a hit
    /// instead of two, and no step into the neighbouring leaf on a miss.
    fn find_position(&self, key: &K) -> Location<K, V, O, N, C, PB, NB> {
        let pos = self.upper_bound_slot_internal(key, None, None);
        match pos.node {
            Some(node) if pos.index > 0 => {
                // SAFETY: `node` is a live leaf of this shared tree, and `pos.index - 1` is below
                // its count.
                let found = unsafe { node.key(pos.index - 1) };
                if found == *key {
                    return Position { node: Some(node), index: pos.index - 1 };
                }
            }
            _ => {}
        }
        self.end_position()
    }
    /// Every position that leaves the tree's internals (cursors, iterators, and lower_bound after
    /// its move_prev) is normalized: an item index below the leaf's count, the MAX_VALUES end
    /// sentinel, or the u32::MAX before-begin sentinel. So a node and an index below MAX_VALUES
    /// name an item without loading the leaf's count.
    ///
    /// # Safety
    /// `pos.node`, if any, is a live leaf of a borrowed tree.
    #[inline]
    unsafe fn position_valid(pos: Location<K, V, O, N, C, PB, NB>) -> bool {
        let valid = pos.node.is_some() && pos.index < TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES;
        // SAFETY: The caller guarantees that the position's leaf, if any, is live.
        btree_check!(C, !valid || unsafe { node_of(pos.node).valid_index(pos.index) });
        valid
    }

    // Following are different methods to help update the augmented state in the tree. Various
    // helpers allow for updating single nodes, or updating and propagating as required all the way
    // to the root, depending on what the caller needs.
    // Although these methods are called unconditionally by the btree code, for `NoopObserver` they
    // return at once through `Observer::IS_NOOP`, so no code is emitted for them. Mutations call
    // them only after completing an item's ownership transfer.
    //
    // Node handles (`TreeNode`, and the positions and paths that hold them) are raw: nothing ties
    // one to a tree or keeps its block alive, so every helper that takes one is an `unsafe fn`. In
    // their `# Safety` sections a "live" node is one that the tree being operated on currently
    // owns (reachable from its root, or detached earlier in the same mutation and not yet freed),
    // and "borrowed" means that the caller holds, for the whole call, the tree borrow the access
    // needs: shared to read, exclusive to write.

    /// Updates the state of a leaf node, without propagating to the root. This is used when changes
    /// are still to be made to the parent, and so there is no point yet in propagating. Returns if
    /// it has a new value that needs propagating.
    ///
    /// # Safety
    /// `leaf` is a live leaf of an exclusively borrowed tree, and every item up to its count is
    /// initialized (no ownership transfer is in flight).
    unsafe fn update_leaf_augmented_state(leaf: TreeNode<K, V, O, N, C, PB, NB>) -> bool {
        // SAFETY: The caller guarantees a live leaf, whose header is readable.
        btree_check!(C, unsafe { leaf.is_leaf() });
        if O::IS_NOOP {
            return false;
        }
        // SAFETY: The caller guarantees a live, exclusively borrowed leaf whose item prefix is
        // fully initialized, so its values may be read and its state written.
        unsafe {
            let state = O::calculate(leaf.items().iter().map(|item| (item.key, &*item.slot.value)));
            let changed = state != *leaf.aug_state();
            if changed {
                *leaf.aug_state_mut() = state;
            }
            changed
        }
    }
    /// The fold of the states of an intermediate node's children, in key order.
    ///
    /// # Safety
    /// `node` is a live intermediate node (so it has a child) of a borrowed tree.
    unsafe fn intermediate_state(node: TreeNode<K, V, O, N, C, PB, NB>) -> O::State {
        // SAFETY: The caller guarantees a live intermediate node, whose children are live nodes of
        // the same borrowed tree; their states have already been updated.
        unsafe {
            let mut state = *node.child(0).aug_state();
            for index in 1..node.count() {
                state = O::fold(state, *node.child(index).aug_state());
            }
            state
        }
    }
    /// Updates the state of an intermediate node, returning whether it has a new value that needs
    /// propagating.
    ///
    /// # Safety
    /// `node` is a live intermediate node of an exclusively borrowed tree.
    unsafe fn update_intermediate_augmented_state(node: TreeNode<K, V, O, N, C, PB, NB>) -> bool {
        // SAFETY: The caller guarantees a live intermediate node, whose header is readable.
        btree_check!(C, unsafe { !node.is_leaf() });
        if O::IS_NOOP {
            return false;
        }
        // SAFETY: The caller guarantees a live intermediate node of an exclusively borrowed tree,
        // so its children's states may be read and its own state written.
        unsafe {
            let state = Self::intermediate_state(node);
            let changed = state != *node.aug_state();
            if changed {
                *node.aug_state_mut() = state;
            }
            changed
        }
    }
    /// Updates the state of an arbitrary node, returning whether it has a new value that needs
    /// propagating.
    ///
    /// # Safety
    /// `node` is a live node of an exclusively borrowed tree that meets the contract of
    /// `update_leaf_augmented_state` or of `update_intermediate_augmented_state`, by its kind.
    unsafe fn update_augmented_state(node: TreeNode<K, V, O, N, C, PB, NB>) -> bool {
        if O::IS_NOOP {
            return false;
        }
        // SAFETY: The caller guarantees a live node, whose initialized header gives its kind and
        // so the contract it meets.
        unsafe {
            if node.is_leaf() {
                Self::update_leaf_augmented_state(node)
            } else {
                Self::update_intermediate_augmented_state(node)
            }
        }
    }
    /// Given an updated node, propagates its changes to its parents up the tree (the ancestors
    /// remaining in `path`). The node itself is not updated.
    ///
    /// # Safety
    /// Every entry still in `path` is a live intermediate node of one exclusively borrowed tree:
    /// the updated node's ancestors.
    unsafe fn propagate_augmented_state(path: &mut Path<K, V, O, N, C, PB, NB>) {
        if O::IS_NOOP {
            return;
        }
        while let Some(parent) = path.try_pop() {
            // SAFETY: The caller guarantees that the entries remaining in `path` are live
            // intermediate nodes of an exclusively borrowed tree.
            unsafe {
                let parent = node_of(parent.node);
                if !Self::update_intermediate_augmented_state(parent) {
                    break;
                }
            }
        }
    }
    /// Updates the state of a leaf node, and propagates to the root if required.
    ///
    /// # Safety
    /// As for `update_leaf_augmented_state`, and `path` holds `leaf`'s ancestors, as for
    /// `propagate_augmented_state`.
    unsafe fn update_leaf_and_propagate_augmented_state(
        leaf: TreeNode<K, V, O, N, C, PB, NB>,
        path: &mut Path<K, V, O, N, C, PB, NB>,
    ) {
        // SAFETY: The caller guarantees the leaf contract and that `path` holds its ancestors.
        unsafe {
            if Self::update_leaf_augmented_state(leaf) {
                Self::propagate_augmented_state(path);
            }
        }
    }
    /// Updates the state of an arbitrary node, and propagates to the root if required.
    ///
    /// # Safety
    /// As for `update_augmented_state`, and `path` holds `node`'s ancestors, as for
    /// `propagate_augmented_state`.
    unsafe fn update_and_propagate_augmented_state(
        node: TreeNode<K, V, O, N, C, PB, NB>,
        path: &mut Path<K, V, O, N, C, PB, NB>,
    ) {
        // SAFETY: The caller guarantees the node contract and that `path` holds its ancestors.
        unsafe {
            if Self::update_augmented_state(node) {
                Self::propagate_augmented_state(path);
            }
        }
    }
    /// Updates the state of a leaf node, and propagates to the root if required. Instead of taking
    /// a path, requires a key that is within the range managed by the node so that a path can be
    /// constructed if required.
    ///
    /// # Safety
    /// `leaf` is a live leaf of `self` with all its items initialized. `key` is not a safety
    /// condition: a key outside the leaf's range only leaves augmented state stale.
    unsafe fn update_leaf_and_propagate_by_key(
        &mut self,
        leaf: TreeNode<K, V, O, N, C, PB, NB>,
        key: &K,
    ) {
        // SAFETY: The caller guarantees the leaf contract for this exclusively borrowed tree. The
        // search records only live intermediate nodes of `self`, whatever `key` is, which is all
        // that propagation needs.
        unsafe {
            if Self::update_leaf_augmented_state(leaf) && Some(leaf) != self.root {
                let mut path = PathTracker::new();
                self.upper_bound_slot_internal(key, Some(leaf), Some(&mut path));
                Self::propagate_augmented_state(&mut path);
            }
        }
    }
    /// Updates the state of two arbitrary nodes and their parent, and then propagates the parent
    /// change to the root if required.
    ///
    /// # Safety
    /// `left` and `right` are live children of the live intermediate node `parent`, with no
    /// ownership transfer in flight in either, and `path` holds `parent`'s ancestors, all in one
    /// exclusively borrowed tree.
    unsafe fn update_pair_and_propagate(
        left: TreeNode<K, V, O, N, C, PB, NB>,
        right: TreeNode<K, V, O, N, C, PB, NB>,
        parent: TreeNode<K, V, O, N, C, PB, NB>,
        path: &mut Path<K, V, O, N, C, PB, NB>,
    ) {
        // SAFETY: The caller guarantees that each node meets its update contract and that `path`
        // holds the parent's ancestors.
        unsafe {
            Self::update_augmented_state(left);
            Self::update_augmented_state(right);
            if Self::update_intermediate_augmented_state(parent) {
                Self::propagate_augmented_state(path);
            }
        }
    }
    /// # Safety
    /// `parent` is a live intermediate node of a borrowed tree and `index` is below its count.
    unsafe fn left_node(
        parent: TreeNode<K, V, O, N, C, PB, NB>,
        index: u32,
    ) -> Option<TreeNode<K, V, O, N, C, PB, NB>> {
        // SAFETY: The caller guarantees a live intermediate parent with `index` below its count,
        // so `index - 1`, when it exists, is too.
        unsafe {
            btree_check!(C, !parent.is_leaf());
            index.checked_sub(1).map(|index| parent.child(index))
        }
    }
    /// # Safety
    /// As for `left_node`.
    unsafe fn right_node(
        parent: TreeNode<K, V, O, N, C, PB, NB>,
        index: u32,
    ) -> Option<TreeNode<K, V, O, N, C, PB, NB>> {
        // SAFETY: The caller guarantees a live intermediate parent, and the next slot is checked
        // against its count before the child is read.
        unsafe {
            btree_check!(C, !parent.is_leaf());
            index.checked_add(1).filter(|&i| parent.valid_index(i)).map(|i| parent.child(i))
        }
    }
    /// # Safety
    /// `node`'s block came from `allocator`. It is detached (nothing references it) and its items
    /// have been moved out or dropped; no copy of the handle is used again.
    unsafe fn free_node(allocator: &mut A, node: TreeNode<K, V, O, N, C, PB, NB>) {
        // SAFETY: The caller guarantees a detached node whose block came from `allocator`; the
        // original size is read from its header before the block is returned.
        unsafe {
            allocator.deallocate(node.size_bytes(), node.as_non_null().cast());
        }
    }
    /// Insert a new leaf node into the leaf list to the right of an existing node.
    ///
    /// # Safety
    /// All in one exclusively borrowed tree: `root` is its root, `existing` a leaf in its leaf
    /// list, and `new_right` a fresh leaf that is not yet linked.
    unsafe fn insert_leaf_list(
        root: TreeNode<K, V, O, N, C, PB, NB>,
        existing: TreeNode<K, V, O, N, C, PB, NB>,
        new_right: TreeNode<K, V, O, N, C, PB, NB>,
    ) {
        // SAFETY: The caller guarantees three live nodes of one exclusively borrowed tree, with
        // `new_right` fresh, so every link read or written here is to a live node.
        unsafe {
            btree_check!(C, existing.is_leaf() && new_right.is_leaf());
            let next = existing.next();
            new_right.set_next(next);
            existing.set_next(Some(new_right));
            if let Some(next) = next {
                next.set_prev(Some(new_right));
            } else {
                // This is a new right most node, update the right most pointer in the root.
                root.set_next(Some(new_right));
            }
            new_right.set_prev(Some(existing));
        }
    }
    /// Remove a leaf node from the leaf list. This needs to both update the immediate next/prev
    /// nodes to point around the node being removed, but also update the left most and right most
    /// pointers in the root node if this was either of those nodes.
    ///
    /// # Safety
    /// `node` is a live leaf in `self`'s leaf list (so `self` is not empty).
    unsafe fn erase_leaf_list(&mut self, node: TreeNode<K, V, O, N, C, PB, NB>) {
        // SAFETY: The caller guarantees a live leaf of this exclusively borrowed, nonempty tree,
        // so the root and the leaf's neighbours are live. The leaf is detached before freeing.
        unsafe {
            btree_check!(C, node.is_leaf());
            let root = node_of(self.root);
            if let Some(next) = node.next() {
                next.set_prev(node.prev());
            } else {
                root.set_next(node.prev());
            }
            if let Some(prev) = node.prev() {
                prev.set_next(node.next());
            } else {
                root.set_prev(node.next());
            }
            node.set_next(None);
            node.set_prev(None);
        }
    }
    /// Helper to split the contents of a node into a newly allocated `right` node, and potentially
    /// updates the provided target position if the node it was referring to is now in `right`.
    ///
    /// # Safety
    /// `target.node` is a live full node and `right` a fresh empty node of the same kind and size,
    /// both exclusively borrowed, and `target.index` is at most the count.
    unsafe fn split_node_contents(
        target: &mut Location<K, V, O, N, C, PB, NB>,
        right: TreeNode<K, V, O, N, C, PB, NB>,
    ) {
        // SAFETY: The caller guarantees a full source and a fresh, empty destination of the same
        // kind and size, which are distinct exclusive allocations.
        unsafe {
            let node = node_of(target.node);
            let items_to_move = node.count().div_ceil(2);
            let split_index = node.count() - items_to_move;
            let insert_right = target.index > split_index;
            node.rotate_right(right, items_to_move - u32::from(insert_right));
            if insert_right {
                *target = Position { node: Some(right), index: target.index - split_index - 1 };
            }
        }
    }

    /// # Safety
    /// `item` was made by `Item::new`: its slot holds an initialized value.
    unsafe fn insert_internal(
        &mut self,
        item: Item<K, V>,
    ) -> Result<Location<K, V, O, N, C, PB, NB>, InsertError<V>> {
        // SAFETY: The caller guarantees a leaf item that owns its value, which is either inserted
        // or handed back. This exclusively borrowed tree keeps every accessed node live. All moves
        // update counts, and no fallible allocation occurs after the reservation pass.
        unsafe {
            // Handle insertion into an empty tree.
            if self.is_empty() {
                // Start the root node at the smallest size.
                let size = TreeNode::<K, V, O, N, C, PB, NB>::SMALLEST_ONE_ITEM_NODE;
                let Some(block) = self.allocator.allocate(size) else {
                    core::hint::cold_path();
                    // Nothing modified yet, can just abort the operation.
                    return Err(InsertError::OutOfMemory(item.into_value()));
                };
                let leaf = TreeNode::<K, V, O, N, C, PB, NB>::init(block, size, true, [item]);
                self.root = Some(leaf);
                Self::update_augmented_state(leaf);
                return Ok(Position { node: Some(leaf), index: 0 });
            }
            // Search for the insertion slot.
            let mut path = PathTracker::new();
            let target = self.upper_bound_slot_internal(&item.key, None, Some(&mut path));
            let node = node_of(target.node);
            // Only the slot before the upper bound can hold the key (see `find_position`).
            if target.index > 0 && node.key(target.index - 1) == item.key {
                core::hint::cold_path();
                return Err(InsertError::DuplicateKey(item.into_value()));
            }
            if !node.is_full() {
                node.insert(target.index, item);
                Self::update_leaf_and_propagate_augmented_state(node, &mut path);
                return Ok(target);
            }
            core::hint::cold_path();
            // The leaf is full, so making room may take new nodes, and allocating them may fail.
            // Nothing may be modified until every allocation has succeeded, so the walk up the
            // tree is made twice: once to reserve the nodes, and once more to insert.
            let mut allocations = Allocations::new(&mut self.allocator);
            let root = &mut self.root;
            if Self::insert_upwards::<true>(root, &mut allocations, &mut path, target, None)
                .is_none()
            {
                core::hint::cold_path();
                return Err(InsertError::OutOfMemory(item.into_value()));
            }
            // Put the path back to the start so it can be traversed again.
            path.reset_path();
            let pos = Self::insert_upwards::<false>(
                root,
                &mut allocations,
                &mut path,
                target,
                Some(item),
            );
            Ok(pos.expect("an insertion whose nodes are reserved cannot fail"))
        }
    }

    /// Makes room for one more item at `target`, a slot of a full leaf, and inserts `item` there.
    /// Starting at the leaf, the walk goes up the tree for as long as the node it is at is full.
    /// A full root is moved into a node of twice the size or, once it is at full size, is split
    /// under a new root, which makes the tree one level deeper. Any other full node hands items
    /// to a sibling that has room or else is split, which leaves its new right-hand half to be
    /// inserted into the parent in turn.
    /// Kept out of line and cold: only an insertion into a full leaf gets here, and each pass has
    /// one call site, so it would otherwise be inlined, splits and all, into every insertion.
    ///
    /// Growing and splitting allocate nodes, and an allocation that failed part of the way up
    /// would leave the tree modified. So the walk is made twice, both times by this method, so
    /// that the two passes cannot take different decisions. With `DRY_RUN` it modifies nothing:
    /// every allocation that the walk needs is reserved in `allocations`, and the result is `None`
    /// if one cannot be, or if the tree cannot get any deeper (the position in a `Some` means
    /// nothing). Without `DRY_RUN` it takes those reservations, in the order in which they were
    /// made, and returns the position of the inserted item; it cannot fail.
    ///
    /// # Safety
    /// `root` is the root of a nonempty, exclusively borrowed tree whose nodes come from the
    /// allocator of `allocations`. `target` is a slot (an index at most the count) of a full leaf
    /// of that tree, and `path` holds that leaf's ancestors as the search for the slot recorded
    /// them. With `DRY_RUN`, `item` is `None`. Without it, `item` is a leaf item that owns its
    /// value and belongs at `target`, and `allocations` holds what a `DRY_RUN` call with the same
    /// `root`, `path` and `target` reserved, the tree being unmodified since.
    #[cold]
    #[inline(never)]
    unsafe fn insert_upwards<const DRY_RUN: bool>(
        root: &mut Option<TreeNode<K, V, O, N, C, PB, NB>>,
        allocations: &mut Allocations<'_, A>,
        path: &mut Path<K, V, O, N, C, PB, NB>,
        mut target: Location<K, V, O, N, C, PB, NB>,
        mut item: Option<Item<K, V>>,
    ) -> Option<Location<K, V, O, N, C, PB, NB>> {
        // The dry run has no item. The other pass has one at every step, so `item.take()?` below
        // never returns: first the caller's, then the branch item of each node that is split off.
        debug_assert!(item.is_none() == DRY_RUN);
        // Whether `target` is still in the leaf, as opposed to one of its ancestors.
        let mut leaf_insert = true;
        // Where the caller's item goes. The step that inserts into the leaf decides it.
        let mut ret = target;
        // SAFETY: The caller guarantees a full leaf of an exclusively borrowed tree, a slot in it
        // and its ancestors in `path`. Every node reached from those (parents from the path,
        // siblings through a parent, the root) is live, and each `target` is an index at most its
        // node's count. Every step that moves items updates the counts with them, and each block
        // taken from `allocations` is fresh storage of the size asked for. The first item is of
        // the kind that the leaf takes; each later one is a branch item for an intermediate node.
        unsafe {
            loop {
                let node = node_of(target.node);
                if !node.is_full() {
                    // The walk starts at a full leaf, so only an ancestor can have room.
                    btree_check!(C, !node.is_leaf() && !leaf_insert);
                    if !DRY_RUN {
                        node.insert(target.index, item.take()?);
                        Self::update_and_propagate_augmented_state(node, path);
                    }
                    return Some(ret);
                }
                if Some(node) == *root {
                    let size = node.size_bytes();
                    if size < N {
                        // The root can still be expanded: move it into a node of twice the size.
                        let new_size = size << 1;
                        if DRY_RUN {
                            return allocations.reserve(new_size).then_some(ret);
                        }
                        let new_root = TreeNode::<K, V, O, N, C, PB, NB>::init_copy_insert(
                            allocations.take_next(new_size),
                            new_size,
                            node,
                            item.take()?,
                            target.index,
                        );
                        if leaf_insert {
                            ret.node = Some(new_root);
                        }
                        // SAFETY: `node` is the detached old root whose block came from
                        // `allocations`'s allocator; its items moved bitwise into `new_root`, and
                        // it is not held in `allocations`'s reservation queue.
                        allocations.deallocate(node.size_bytes(), node.as_non_null().cast());
                        *root = Some(new_root);
                        Self::update_augmented_state(new_root);
                        return Some(ret);
                    }
                    // The root is at full size: split it, and put a new root above the two halves.
                    let new_root_size = TreeNode::<K, V, O, N, C, PB, NB>::SMALLEST_TWO_ITEM_NODE;
                    if DRY_RUN {
                        // Increasing the depth of the tree requires another slot in the path
                        // tracker.
                        let reserved = !path.is_full()
                            && allocations.reserve(N)
                            && allocations.reserve(new_root_size);
                        return reserved.then_some(ret);
                    }
                    let (right, inserted) = Self::split_full_node(
                        node,
                        allocations.take_next(N),
                        target,
                        item.take()?,
                        leaf_insert,
                    );
                    if leaf_insert {
                        ret = inserted;
                    }
                    let new_root = TreeNode::<K, V, O, N, C, PB, NB>::init(
                        allocations.take_next(new_root_size),
                        new_root_size,
                        false,
                        [
                            Item::branch(K::MIN, node.as_non_null()),
                            Item::branch(right.key(0), right.as_non_null()),
                        ],
                    );
                    // The root, being a non-leaf node, needs to track the left most and right most
                    // leaves. These are either inherited from the old root (if it was an
                    // intermediate), or constructed as the two leaf nodes we have.
                    if node.is_leaf() {
                        new_root.set_prev(Some(node));
                        new_root.set_next(Some(right));
                    } else {
                        new_root.set_prev(node.prev());
                        new_root.set_next(node.next());
                    }
                    *root = Some(new_root);
                    Self::update_augmented_state(new_root);
                    return Some(ret);
                }
                let parent = path.pop();
                let parent_node = node_of(parent.node);
                // Before splitting, first check if we can rebalance with an adjacent node. Whether
                // balancing into the left or right we perform the same basic steps.
                //  1. Calculate, based on key, which node the item we still need to insert will
                //     end up.
                //  2. Based on (1) rotate a certain number of items between the nodes.
                //  3. Insert our item into its target node.
                if let Some(right) =
                    Self::right_node(parent_node, parent.index).filter(|n| !n.is_full())
                {
                    if !DRY_RUN {
                        // `node` is full and `right` is not, so `node` holds more items. This is
                        // `(node.count() + right.count() + 1) / 2 - right.count()` without the
                        // sum, which could overflow.
                        let amount = (node.count() - right.count()).div_ceil(2);
                        let split = node.count() - amount;
                        let insert_right = target.index > split;
                        let insert_target = if insert_right {
                            Position { node: Some(right), index: target.index - split - 1 }
                        } else {
                            target
                        };
                        node.rotate_right(right, amount - u32::from(insert_right));
                        node_of(insert_target.node).insert(insert_target.index, item.take()?);
                        if leaf_insert {
                            ret = insert_target;
                        }
                        parent_node.update_key(parent.index + 1, right.key(0));
                        Self::update_pair_and_propagate(node, right, parent_node, path);
                    }
                    return Some(ret);
                }
                if let Some(left) =
                    Self::left_node(parent_node, parent.index).filter(|n| !n.is_full())
                {
                    if !DRY_RUN {
                        let item = item.take()?;
                        if target.index == TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES
                            && leaf_insert
                            && node.next().is_none()
                        {
                            // If this is a tail insertion then make as much space as possible
                            // under the assumption of future tail insertions.
                            node.rotate_left_max(left);
                            ret.index = node.count();
                            node.push(item);
                        } else {
                            // Overflow-free `(node.count() + left.count() + 1) / 2 - left.count()`.
                            let amount = (node.count() - left.count()).div_ceil(2);
                            let insert_left = target.index < amount;
                            let insert_target = if insert_left {
                                Position { node: Some(left), index: left.count() + target.index }
                            } else {
                                Position { node: Some(node), index: target.index - amount }
                            };
                            node.rotate_left(left, amount - u32::from(insert_left));
                            node_of(insert_target.node).insert(insert_target.index, item);
                            if leaf_insert {
                                ret = insert_target;
                            }
                        }
                        parent_node.update_key(parent.index, node.key(0));
                        Self::update_pair_and_propagate(left, node, parent_node, path);
                    }
                    return Some(ret);
                }
                // Need to allocate a new node. This is not the root node and so is always the
                // largest size.
                if DRY_RUN {
                    if !allocations.reserve(N) {
                        return None;
                    }
                } else {
                    let (right, inserted) = Self::split_full_node(
                        node_of(*root),
                        allocations.take_next(N),
                        target,
                        item.take()?,
                        leaf_insert,
                    );
                    if leaf_insert {
                        ret = inserted;
                    }
                    item = Some(Item::branch(right.key(0), right.as_non_null()));
                }
                // Loop around to insert the new right-hand node into the parent.
                leaf_insert = false;
                target = Position { node: parent.node, index: parent.index + 1 };
            }
        }
    }

    /// Splits the full node of `target` to make room for `item`, and inserts it. The new node,
    /// built in `block`, takes the upper items and, for a leaf, follows the node in the leaf list.
    /// An insertion at the very end of the tree moves nothing: on the assumption that more tail
    /// insertions follow, the new leaf starts with just the new item. Returns the new node, which
    /// the caller has yet to insert into the parent, and the position that `item` went to.
    ///
    /// # Safety
    /// All in one exclusively borrowed tree: `root` is its root, and `target` is a slot (an index
    /// at most the count) of a full node of size `NODE_SIZE`, which is a leaf exactly if `leaf`.
    /// `block` is fresh storage for a node of that size, and `item` is of the kind that the node
    /// takes.
    unsafe fn split_full_node(
        root: TreeNode<K, V, O, N, C, PB, NB>,
        block: NonNull<u8>,
        mut target: Location<K, V, O, N, C, PB, NB>,
        item: Item<K, V>,
        leaf: bool,
    ) -> (TreeNode<K, V, O, N, C, PB, NB>, Location<K, V, O, N, C, PB, NB>) {
        // SAFETY: The caller guarantees a live full node, the live root, and fresh storage of the
        // node's size and kind, so the new node is distinct from every node that is touched.
        unsafe {
            let node = node_of(target.node);
            let right = TreeNode::<K, V, O, N, C, PB, NB>::init(block, N, leaf, []);
            if leaf {
                Self::insert_leaf_list(root, node, right);
            }
            // In the case of tail insertion do not rebalance.
            if target.index == TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES
                && leaf
                && right.next().is_none()
            {
                target = Position { node: Some(right), index: 0 };
                right.push(item);
            } else {
                Self::split_node_contents(&mut target, right);
                node_of(target.node).insert(target.index, item);
            }
            Self::update_augmented_state(right);
            Self::update_augmented_state(node);
            (right, target)
        }
    }

    /// # Safety
    /// As for `insert_internal`, and `hint.node`, if any, is a live leaf of `self` (at any index).
    unsafe fn insert_hint_internal(
        &mut self,
        mut hint: Location<K, V, O, N, C, PB, NB>,
        item: Item<K, V>,
    ) -> Result<Location<K, V, O, N, C, PB, NB>, InsertError<V>> {
        // SAFETY: The caller guarantees a leaf item that owns its value and a hint whose leaf, if
        // any, is live in this exclusively borrowed tree. Strict key
        // comparisons keep duplicates on the checked slow path. Every key read is at an index
        // clamped below the count, whatever `Ord` does.
        unsafe {
            // Skip empty trees and full nodes.
            let Some(node) = hint.node.filter(|n| !n.is_full()) else {
                core::hint::cold_path();
                return self.insert_internal(item);
            };
            let count = node.count();
            btree_check!(C, count > 0);
            // For simplicity clamp the index to the valid range, and test for tail insertion at
            // the same time.
            if hint.index >= count - 1 {
                if node.key(count - 1) < item.key {
                    if node.next().is_none() {
                        let key = item.key;
                        node.push(item);
                        self.update_leaf_and_propagate_by_key(node, &key);
                        return Ok(Position { node: Some(node), index: count });
                    }
                    core::hint::cold_path();
                    return self.insert_internal(item);
                }
                hint.index = count - 1;
            }
            // Test for head insertion.
            if hint.index <= 1 && node.key(0) > item.key {
                if node.prev().is_none() {
                    let key = item.key;
                    node.insert(0, item);
                    self.update_leaf_and_propagate_by_key(node, &key);
                    return Ok(Position { node: Some(node), index: 0 });
                }
                core::hint::cold_path();
                return self.insert_internal(item);
            }
            // Slide to the right?
            if node.key(hint.index) < item.key {
                hint.index += 1;
            }
            // Inserting in place?
            // One fused compare (0 < index < count) keeps an inconsistent `Ord`, which could have
            // left the index at 0 or slid it to the count, from reading outside the leaf.
            if hint.index.wrapping_sub(1) < count - 1
                && node.key(hint.index) > item.key
                && node.key(hint.index - 1) < item.key
            {
                let key = item.key;
                node.insert(hint.index, item);
                self.update_leaf_and_propagate_by_key(node, &key);
                return Ok(hint);
            }
            core::hint::cold_path();
            self.insert_internal(item)
        }
    }

    /// # Safety
    /// The root is an intermediate node with exactly one child.
    unsafe fn reduce_root(&mut self) {
        // SAFETY: The caller guarantees a one-child intermediate root, which this exclusively
        // borrowed tree owns along with its child; the root is detached before it is freed.
        unsafe {
            let root = node_of(self.root);
            btree_check!(C, root.count() == 1);
            let next = root.child(0);
            // If reducing to another intermediate node then propagate down our knowledge of the
            // left most and right most leaf nodes.
            if !next.is_leaf() {
                next.set_prev(root.prev());
                next.set_next(root.next());
            }
            Self::free_node(&mut self.allocator, root);
            self.root = Some(next);
        }
    }
    /// # Safety
    /// `left` and `node` are distinct live nodes of the same kind, and `node` is the child of the
    /// live intermediate node `parent` at `index`, all exclusively borrowed. `left` has at least
    /// `count` items and `node` room for `count` more, and `node` holds at least one item
    /// afterwards (it is not empty, or `count` is not zero).
    #[inline]
    unsafe fn rotate_right(
        parent: TreeNode<K, V, O, N, C, PB, NB>,
        index: u32,
        left: TreeNode<K, V, O, N, C, PB, NB>,
        node: TreeNode<K, V, O, N, C, PB, NB>,
        count: u32,
    ) {
        // SAFETY: The caller guarantees distinct live nodes with the items and room for the
        // transfer, after which `node`'s first key is the bound of its slot in `parent`.
        unsafe {
            left.rotate_right(node, count);
            parent.update_key(index, node.key(0));
        }
    }
    /// # Safety
    /// As for `rotate_right`, with `node` holding more than `count` items and `left` room for
    /// `count` more.
    #[inline]
    unsafe fn rotate_left(
        parent: TreeNode<K, V, O, N, C, PB, NB>,
        index: u32,
        left: TreeNode<K, V, O, N, C, PB, NB>,
        node: TreeNode<K, V, O, N, C, PB, NB>,
        count: u32,
    ) {
        // SAFETY: As in `rotate_right`; `node` keeps at least one item for the new bound.
        unsafe {
            node.rotate_left(left, count);
            parent.update_key(index, node.key(0));
        }
    }
    /// # Safety
    /// `above` and `below` are live nodes of a borrowed tree.
    #[inline]
    unsafe fn rebalance_amount(
        above: TreeNode<K, V, O, N, C, PB, NB>,
        below: TreeNode<K, V, O, N, C, PB, NB>,
    ) -> u32 {
        // SAFETY: The caller guarantees live nodes, whose counts are readable.
        unsafe {
            btree_check!(C, above.count() > below.count());
            (above.count() - below.count()) / 2
        }
    }
    /// # Safety
    /// `iter` names an item of `self` whose value the caller has already moved out.
    unsafe fn erase_internal(
        &mut self,
        mut iter: Location<K, V, O, N, C, PB, NB>,
    ) -> Location<K, V, O, N, C, PB, NB> {
        // SAFETY: The caller guarantees an item of this exclusively borrowed tree whose value has
        // been moved out. Every following erase transfers items without dropping them; detached
        // nodes are freed only after cursor/link fixups.
        unsafe {
            let mut path = PathTracker::new();
            let mut node = node_of(iter.node);
            if Some(node) != self.root {
                let found = self.upper_bound_slot_internal(
                    &node.key(iter.index),
                    Some(node),
                    Some(&mut path),
                );
                // Kept in release: with an inconsistent `Ord` the search can land in another leaf,
                // and rebalancing along that path could free a node its real parent references.
                assert!(found.node == Some(node), "key ordering changed the path to the cursor");
            }
            let mut index = iter.index;
            let mut needs_fixup = true;
            loop {
                node.erase(index, 1);
                // Normalize the cursor once, right after the leaf erase: it then names an item or
                // is the end sentinel of the last leaf, and every fixup below keeps it that way.
                if needs_fixup {
                    iter.wrap_to_next();
                }
                needs_fixup = false;
                // Root nodes do not underflow and merge, but can need removing.
                if Some(node) == self.root {
                    if node.is_leaf() {
                        if node.is_empty() {
                            core::hint::cold_path();
                            btree_check!(C, iter.node == self.root);
                            // Tree is now empty.
                            Self::free_node(&mut self.allocator, node);
                            self.root = None;
                            return self.end_position();
                        }
                    } else if node.count() == 1 {
                        core::hint::cold_path();
                        self.reduce_root();
                    }
                    Self::update_augmented_state(node_of(self.root));
                    return iter;
                }
                // If we haven't underflowed then can return.
                if node.count() >= TreeNode::<K, V, O, N, C, PB, NB>::TARGET_MIN_VALUES {
                    Self::update_and_propagate_augmented_state(node, &mut path);
                    return iter;
                }
                core::hint::cold_path();
                // We need to either rebalance with a sibling or merge.
                let parent = path.pop();
                let parent_node = node_of(parent.node);
                let left = Self::left_node(parent_node, parent.index);
                let right = Self::right_node(parent_node, parent.index);
                // If the node is empty, we can remove it from the parent and continue erasing up
                // the tree. An empty node can occur when erasing from an underfull node created
                // from optimized tail insertion.
                if node.is_empty() {
                    if node.is_leaf() {
                        self.erase_leaf_list(node);
                        // If the cursor is still pointing at the removed node then we had just
                        // erased the last item, in which case end() is the next.
                        if iter.node == Some(node) {
                            iter = self.end_position();
                        }
                    }
                    Self::free_node(&mut self.allocator, node);
                    node = parent_node;
                    index = parent.index;
                    continue;
                }
                // Try to merge with the left sibling.
                if let Some(left) = left.filter(|left| {
                    node.count() <= TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES - left.count()
                }) {
                    let count = left.count();
                    left.merge_from(node);
                    if node.is_leaf() {
                        self.erase_leaf_list(node);
                        // Update the cursor to point to the equivalent location in the left
                        // node. In the case where we erased the last item point to end().
                        if iter.node == Some(node) {
                            iter = if !iter.end_sentinel() {
                                Position { node: Some(left), index: iter.index + count }
                            } else {
                                self.end_position()
                            };
                        }
                    }
                    Self::free_node(&mut self.allocator, node);
                    Self::update_augmented_state(left);
                    node = parent_node;
                    index = parent.index;
                    continue;
                }
                // Try to merge with the right sibling.
                if let Some(right) = right.filter(|right| {
                    node.count() <= TreeNode::<K, V, O, N, C, PB, NB>::MAX_VALUES - right.count()
                }) {
                    let count = node.count();
                    node.merge_from(right);
                    if right.is_leaf() {
                        self.erase_leaf_list(right);
                        if iter.node == Some(right) {
                            iter = Position { node: Some(node), index: iter.index + count };
                        }
                    }
                    Self::free_node(&mut self.allocator, right);
                    Self::update_augmented_state(node);
                    node = parent_node;
                    index = parent.index + 1;
                    continue;
                }
                // If we can't merge, try to steal from siblings to rebalance.
                if let Some(right) = right.filter(|right| {
                    right.count() > TreeNode::<K, V, O, N, C, PB, NB>::TARGET_MIN_VALUES
                }) {
                    let shift = Self::rebalance_amount(right, node);
                    if iter.node == Some(right) && !iter.end_sentinel() {
                        if iter.index >= shift {
                            iter.index -= shift;
                        } else {
                            iter = Position { node: Some(node), index: node.count() + iter.index };
                        }
                    }
                    Self::rotate_left(parent_node, parent.index + 1, node, right, shift);
                    Self::update_pair_and_propagate(node, right, parent_node, &mut path);
                    return iter;
                }
                if let Some(left) = left.filter(|left| {
                    left.count() > TreeNode::<K, V, O, N, C, PB, NB>::TARGET_MIN_VALUES
                }) {
                    let shift = Self::rebalance_amount(left, node);
                    btree_check!(C, iter.node != Some(left));
                    Self::rotate_right(parent_node, parent.index, left, node, shift);
                    if iter.node == Some(node) && !iter.end_sentinel() {
                        iter.index += shift;
                    }
                    Self::update_pair_and_propagate(left, node, parent_node, &mut path);
                    return iter;
                }
                // If we can't merge or rebalance, we just leave the node underfull.
                // In B-trees this is usually avoided, but here we allow it for simplicity as long
                // as the node is not empty.
                // We popped this ancestor to inspect siblings, but still must update its state.
                path.push(parent);
                Self::update_and_propagate_augmented_state(node, &mut path);
                return iter;
            }
        }
    }
    /// Drops every value of a leaf and leaves it empty.
    ///
    /// # Safety
    /// `leaf` is a live, exclusively borrowed leaf with all its items initialized. Its values are
    /// dropped here and must never be touched again.
    unsafe fn empty_leaf(leaf: TreeNode<K, V, O, N, C, PB, NB>) {
        // SAFETY: The caller guarantees a live, exclusively borrowed leaf whose values are all
        // initialized and are not used after this. Values are
        // destroyed from last to first; if a destructor unwinds, mutate leaks the detached tree
        // with the rest of this leaf, so no value is dropped twice.
        unsafe {
            if mem::needs_drop::<V>() {
                for index in (0..leaf.count()).rev() {
                    ptr::drop_in_place(leaf.value_mut(index));
                }
            }
            leaf.set_count(0);
        }
    }
    fn clear_internal(&mut self) {
        let Some(root) = self.root else {
            return;
        };
        // SAFETY: `root` is the live root node owned by `self`. On the single-leaf fast path it is
        // detached first so unwinding out of a value destructor leaves `self` empty without
        // double-dropping or freeing the block twice.
        unsafe {
            if root.is_leaf() {
                self.root = None;
                Self::empty_leaf(root);
                Self::free_node(&mut self.allocator, root);
                return;
            }
        }
        self.clear_non_leaf();
    }

    #[inline(never)]
    fn clear_non_leaf(&mut self) {
        let Some(mut cur) = self.root else {
            return;
        };
        // To avoid recursion we clear from right->left as this allows for gradually erasing
        // elements without needing to repeatedly shuffle the remaining values down each time one
        // is erased. Shuffling down would otherwise be necessary as there is no guarantee that the
        // `path` does not overflow, in which case we need the tree to be valid (enough) to perform
        // a re-walk to find our parent.
        let mut path = PathTracker::new();
        // SAFETY: The detached tree owns all nodes; walking right-to-left removes trailing slots
        // without shifting or recursion. Each block is freed once after its children/values.
        unsafe {
            loop {
                // Walk down and to the right until we find a leaf node.
                while !cur.is_leaf() {
                    let index = cur.count() - 1;
                    path.push(Position { node: Some(cur), index });
                    cur = cur.child(index);
                }
                Self::empty_leaf(cur);
                // Walk up erasing empty parents.
                loop {
                    if Some(cur) == self.root {
                        Self::free_node(&mut self.allocator, cur);
                        self.root = None;
                        return;
                    }
                    let parent = path.pop();
                    let parent_node = node_of(parent.node);
                    btree_check!(C, cur.is_empty());
                    Self::free_node(&mut self.allocator, cur);
                    parent_node.erase(parent.index, 1);
                    cur = parent_node;
                    if !cur.is_empty() {
                        break;
                    }
                }
            }
        }
    }

    /// Debugging helper that checks if a given subtree is 'valid', i.e. has keys, its own subtrees
    /// in sorted order and any augmented state is correct, and its leaf links and depth. Every key
    /// must be at least `lower` and strictly below `upper`: a key equal to the separator that
    /// follows a subtree belongs to the next one. Only the rightmost path has no upper bound.
    ///
    /// # Safety
    /// `node`, and `*last_leaf` if set, are live nodes of one borrowed tree.
    unsafe fn subtree_valid(
        node: TreeNode<K, V, O, N, C, PB, NB>,
        lower: K,
        upper: Option<K>,
        depth: usize,
        last_leaf: &mut Option<TreeNode<K, V, O, N, C, PB, NB>>,
        leaf_depth: &mut Option<usize>,
    ) -> bool {
        // SAFETY: The caller guarantees live nodes of a borrowed tree, and recursive children
        // belong to it too. Every index comes from a node's count, never from a key comparison, so
        // key errors only return false.
        unsafe {
            if node.is_empty()
                || depth > Path::<K, V, O, N, C, PB, NB>::MAX_PATH
                || (depth > 0 && node.size_bytes() != N)
            {
                return false;
            }
            // Validate bounds, then validate the keys.
            let in_bounds = |key: K| key >= lower && upper.is_none_or(|upper| key < upper);
            if !node.items().iter().all(|item| in_bounds(item.key))
                || node.items().windows(2).any(|items| items[0].key >= items[1].key)
            {
                return false;
            }
            if node.is_leaf() {
                if node.prev() != *last_leaf
                    || last_leaf.is_some_and(|last| last.next() != Some(node))
                {
                    return false;
                }
                if let Some(previous_depth) = *leaf_depth {
                    if previous_depth != depth {
                        return false;
                    }
                } else {
                    *leaf_depth = Some(depth);
                }
                *last_leaf = Some(node);
            } else {
                if node.count() < 2 {
                    return false;
                }
                for index in 0..node.count() {
                    let next_lower = if index == 0 { lower } else { node.key(index) };
                    // Only the last child shares this node's upper bound.
                    let next_upper =
                        if node.valid_index(index + 1) { Some(node.key(index + 1)) } else { upper };
                    if !Self::subtree_valid(
                        node.child(index),
                        next_lower,
                        next_upper,
                        depth + 1,
                        last_leaf,
                        leaf_depth,
                    ) {
                        return false;
                    }
                }
            }
            // As in the update helpers, a no-op observer has no state to check, and its callbacks
            // are not called.
            if O::IS_NOOP {
                return true;
            }
            let expected = if node.is_leaf() {
                O::calculate(node.items().iter().map(|item| (item.key, &*item.slot.value)))
            } else {
                Self::intermediate_state(node)
            };
            *node.aug_state() == expected
        }
    }
}

impl<
    K: Key,
    V,
    A: Allocator + Default,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Default for BTree<K, V, A, O, N, C, PB, NB>
{
    fn default() -> Self {
        Self::new(A::default())
    }
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Drop for BTree<K, V, A, O, N, C, PB, NB>
{
    fn drop(&mut self) {
        self.clear();
    }
}
impl<
    K: Key + fmt::Debug,
    V: fmt::Debug,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> fmt::Debug for BTree<K, V, A, O, N, C, PB, NB>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        /// Helper for dumping a tree. Is implemented via recursion, bounded by the tree's fixed
        /// depth limit.
        ///
        /// # Safety
        /// `node` is a live node of a tree borrowed for the call.
        unsafe fn dump<
            K: Key + fmt::Debug,
            V: fmt::Debug,
            S: Copy + Default,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        >(
            node: NodeRef<K, V, S, N, C, PB, NB>,
            depth: usize,
            f: &mut fmt::Formatter<'_>,
        ) -> fmt::Result {
            // SAFETY: The caller guarantees a live node of a borrowed tree.
            let (count, max_count, is_leaf) =
                unsafe { (node.count(), node.max_count(), node.is_leaf()) };
            writeln!(
                f,
                "{:indent$}{:p} ({count}/{max_count})",
                "",
                node.as_non_null(),
                indent = depth * 2
            )?;
            for index in 0..count {
                if is_leaf {
                    // SAFETY: `node` is a live leaf of a borrowed tree and `index < count`.
                    let (key, value) = unsafe {
                        let item = node.get(index);
                        (item.key, &*item.slot.value)
                    };
                    writeln!(f, "{:indent$}[{index}:{key:?}]: {value:?}", "", indent = depth * 2)?;
                } else {
                    // SAFETY: `node` is a live intermediate node of a borrowed tree and
                    // `index < count`.
                    let (key, child) = unsafe { (node.key(index), node.child(index)) };
                    writeln!(
                        f,
                        "{:indent$}[{index}:{key:?}]: {:p}",
                        "",
                        child.as_non_null(),
                        indent = depth * 2
                    )?;
                    // SAFETY: `child` is a live child node of the same borrowed tree.
                    unsafe { dump(child, depth + 1, f) }?;
                }
            }
            Ok(())
        }
        if let Some(root) = self.root {
            // SAFETY: The root of this borrowed tree is live.
            unsafe { dump(root, 0, f) }
        } else {
            f.write_str("BTree(empty)")
        }
    }
}

/// A copyable shared cursor. Moving past the last item reaches `end()` and stays there; moving
/// before the first item reaches a before-begin position and stays there (see `move_prev`).
#[repr(C)]
pub struct Cursor<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V> = NoopObserver,
    const N: usize = DEFAULT_NODE_SIZE,
    const C: bool = false,
    const PB: usize = DEFAULT_DATA_BITS,
    const NB: usize = DEFAULT_DATA_BITS,
> {
    tree: &'a BTree<K, V, A, O, N, C, PB, NB>,
    pos: Location<K, V, O, N, C, PB, NB>,
}
/// An exclusive cursor that remains at the following item after removal.
#[repr(C)]
pub struct CursorMut<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V> = NoopObserver,
    const N: usize = DEFAULT_NODE_SIZE,
    const C: bool = false,
    const PB: usize = DEFAULT_DATA_BITS,
    const NB: usize = DEFAULT_DATA_BITS,
> {
    tree: &'a mut BTree<K, V, A, O, N, C, PB, NB>,
    pos: Location<K, V, O, N, C, PB, NB>,
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Copy for Cursor<'_, K, V, A, O, N, C, PB, NB>
{
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Clone for Cursor<'_, K, V, A, O, N, C, PB, NB>
{
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Cursor<'a, K, V, A, O, N, C, PB, NB>
{
    /// Returns the key and value of the item the cursor names, or `None` if it names no item.
    #[inline]
    pub fn get(&self) -> Option<(K, &'a V)> {
        if !self.is_valid() {
            return None;
        }
        // SAFETY: The cursor's shared borrow keeps the leaf value alive and immutable for 'a, and
        // a valid position names an item.
        unsafe {
            let item = node_of(self.pos.node).get(self.pos.index);
            Some((item.key, &*item.slot.value))
        }
    }
    /// Returns the value of the item the cursor names, or `None` if it names no item.
    #[inline]
    pub fn value(&self) -> Option<&'a V> {
        self.get().map(|(_, value)| value)
    }
    /// Returns the item after the one the cursor names, without moving the cursor.
    #[inline]
    pub fn peek_next(&self) -> Option<(K, &'a V)> {
        let mut next = *self;
        next.move_next();
        next.get()
    }
    /// Returns the item before the one the cursor names, without moving the cursor.
    #[inline]
    pub fn peek_prev(&self) -> Option<(K, &'a V)> {
        let mut prev = *self;
        prev.move_prev();
        prev.get()
    }
}
impl<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> CursorMut<'a, K, V, A, O, N, C, PB, NB>
{
    /// Returns the key and value of the item the cursor names, or `None` if it names no item.
    #[inline]
    pub fn get(&self) -> Option<(K, &V)> {
        self.as_cursor().get()
    }
    /// Returns the value of the item the cursor names, or `None` if it names no item.
    #[inline]
    pub fn value(&self) -> Option<&V> {
        self.get().map(|(_, value)| value)
    }
    /// Returns the item after the one the cursor names, without moving the cursor.
    #[inline]
    pub fn peek_next(&self) -> Option<(K, &V)> {
        self.as_cursor().peek_next()
    }
    /// Returns the item before the one the cursor names, without moving the cursor.
    #[inline]
    pub fn peek_prev(&self) -> Option<(K, &V)> {
        self.as_cursor().peek_prev()
    }
    /// Returns a shared cursor at the same position, borrowing this one.
    #[inline]
    pub fn as_cursor(&self) -> Cursor<'_, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self.tree, pos: self.pos }
    }
    /// Converts this cursor into a shared cursor at the same position, for the same lifetime.
    #[inline]
    pub fn into_cursor(self) -> Cursor<'a, K, V, A, O, N, C, PB, NB> {
        Cursor { tree: self.tree, pos: self.pos }
    }
    /// Removes the item the cursor names and returns ownership of it. The cursor is left at the
    /// item following the removed one. If the cursor names no item, returns `None` and changes
    /// nothing.
    pub fn remove(&mut self) -> Option<(K, V)> {
        if !self.is_valid() {
            return None;
        }
        let pos = mem::take(&mut self.pos);
        let (next, key, value) = self.tree.mutate(|tree| {
            // SAFETY: A valid position names an initialized item of the exclusively borrowed tree.
            // `take_value` moves the value out once; `erase_internal` only reads keys (to find the
            // path) before it erases the slot, so the moved-from value is never read or dropped
            // again, even if that search panics (the detached tree is leaked).
            unsafe {
                let node = node_of(pos.node);
                let key = node.key(pos.index);
                let value = node.take_value(pos.index);
                let next = tree.erase_internal(pos);
                // Checks that the returned position is the upper bound of the removed key. This
                // searches the tree again, so it is made with `VALIDATE` only.
                btree_check!(C, next == tree.upper_bound(&key).pos);
                (next, key, value)
            }
        });
        self.pos = next;
        Some((key, value))
    }
    /// Replaces the value of the item the cursor names and returns the old value. Panics if the
    /// cursor is invalid. As this does not change the structure of the tree, the cursor stays
    /// where it is.
    pub fn replace(&mut self, value: V) -> V {
        self.modify(|old| mem::replace(old, value))
    }
    /// Mutates a value and propagates augmented state. Panics if the cursor is invalid.
    /// The callback must not unwind; on unwind the tree's detached allocations are leaked.
    pub fn modify<R>(&mut self, f: impl FnOnce(&mut V) -> R) -> R {
        assert!(self.is_valid(), "invalid cursor");
        let pos = mem::take(&mut self.pos);
        let result = self.tree.mutate(|tree| {
            // SAFETY: The exclusive cursor permits a temporary mutable borrow of its one value.
            let (node, key, value) = unsafe {
                let node = node_of(pos.node);
                (node, node.key(pos.index), node.value_mut(pos.index))
            };
            let result = f(value);
            // SAFETY: `node` is a live leaf of `tree` with all its items initialized.
            unsafe { tree.update_leaf_and_propagate_by_key(node, &key) };
            result
        });
        self.pos = pos;
        result
    }
    /// Inserts `value` with `key`, using this cursor as a hint of an item to insert near. The
    /// cursor may be at any position, including `end()`, before the first item, or reset; a hint
    /// that does not help costs a full search. On success the cursor is left at the new item. On
    /// failure (see [`BTree::insert`] for the errors) the value is handed back and both the cursor
    /// and the tree are unchanged.
    pub fn insert(&mut self, key: K, value: V) -> Result<(), InsertError<V>> {
        let old = mem::take(&mut self.pos);
        // SAFETY: `old` is this cursor's position in its tree; the item is a new leaf item.
        match self
            .tree
            .mutate(|tree| unsafe { tree.insert_hint_internal(old, Item::new(key, value)) })
        {
            Ok(pos) => {
                // Checks that the returned position is the one `find` gives for the key. This
                // searches the tree again, so it is made with `VALIDATE` only, as in
                // `BTree::insert`.
                btree_check!(C, pos == self.tree.find_position(&key));
                self.pos = pos;
                Ok(())
            }
            Err(error) => {
                core::hint::cold_path();
                self.pos = old;
                Err(error)
            }
        }
    }
    /// Clears the cursor's position without traversing the tree.
    #[inline]
    pub fn reset(&mut self) {
        self.pos = Position::default();
    }
}

// Cursor movement and seeking have identical implementations for shared and exclusive borrows.
macro_rules! cursor_methods {
    ($cursor:ident) => {
        impl<
            K: Key,
            V,
            A: Allocator,
            O: Observer<K, V>,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        > $cursor<'_, K, V, A, O, N, C, PB, NB>
        {
            /// Returns whether the cursor names an item, as opposed to being at `end()`, before
            /// the first item, reset, or on an empty tree. A stale cursor cannot arise: the cursor
            /// borrows its tree.
            #[inline]
            pub fn is_valid(&self) -> bool {
                // SAFETY: The cursor's tree borrow keeps the leaf its position names live.
                unsafe { BTree::<K, V, A, O, N, C, PB, NB>::position_valid(self.pos) }
            }
            /// Returns the key of the item the cursor names, or `None` if it names no item.
            #[inline]
            pub fn key(&self) -> Option<K> {
                self.get().map(|(key, _)| key)
            }
            /// Moves to the next item, or to `end()` after the last one. From before the first
            /// item it moves back to the first; at `end()` it stays.
            #[inline]
            pub fn move_next(&mut self) {
                // SAFETY: The cursor's tree borrow keeps its leaf and links live.
                unsafe {
                    self.pos.move_next();
                }
            }
            /// Moves to the previous item, from `end()` to the last item. From the first item it
            /// moves to before the first item, where it stays.
            #[inline]
            pub fn move_prev(&mut self) {
                // SAFETY: The cursor's tree borrow keeps its leaf and links live.
                unsafe {
                    self.pos.move_prev();
                }
            }
            /// Moves to the first item, or to `end()` if the tree is empty.
            #[inline]
            pub fn seek_first(&mut self) {
                self.pos = self.tree.first_position();
            }
            /// Moves to the last item, or to `end()` if the tree is empty.
            #[inline]
            pub fn seek_last(&mut self) {
                self.pos = self.tree.last_position();
            }
            /// Moves to `end()`.
            #[inline]
            pub fn seek_end(&mut self) {
                self.pos = self.tree.end_position();
            }
            /// Moves to the item whose key is exactly `key`, or to `end()` if there is no such
            /// item. Returns whether it was found.
            pub fn seek(&mut self, key: &K) -> bool {
                self.pos = self.tree.find_position(key);
                self.is_valid()
            }
            /// Moves to the first item whose key is greater than or equal to `key`, or to `end()`.
            pub fn seek_lower_bound(&mut self, key: &K) {
                self.pos = self.tree.lower_bound(key).pos;
            }
            /// Moves to the first item whose key is strictly greater than `key`, or to `end()`.
            pub fn seek_upper_bound(&mut self, key: &K) {
                self.pos = self.tree.upper_bound(key).pos;
            }
        }
        impl<
            K: Key + fmt::Debug,
            V: fmt::Debug,
            A: Allocator,
            O: Observer<K, V>,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        > fmt::Debug for $cursor<'_, K, V, A, O, N, C, PB, NB>
        {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($cursor)).field(&self.get()).finish()
            }
        }
    };
}
cursor_methods!(Cursor);
cursor_methods!(CursorMut);
macro_rules! cursor_eq {
    ($left:ident,$right:ident) => {
        impl<
            K: Key,
            V,
            A: Allocator,
            O: Observer<K, V>,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        > PartialEq<$right<'_, K, V, A, O, N, C, PB, NB>> for $left<'_, K, V, A, O, N, C, PB, NB>
        {
            #[inline]
            fn eq(&self, other: &$right<'_, K, V, A, O, N, C, PB, NB>) -> bool {
                self.pos == other.pos
            }
        }
    };
}
cursor_eq!(Cursor, Cursor);
cursor_eq!(Cursor, CursorMut);
cursor_eq!(CursorMut, Cursor);
cursor_eq!(CursorMut, CursorMut);
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Eq for Cursor<'_, K, V, A, O, N, C, PB, NB>
{
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Eq for CursorMut<'_, K, V, A, O, N, C, PB, NB>
{
}

/// Double-ended iteration over a range of items.
pub struct Iter<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V> = NoopObserver,
    const N: usize = DEFAULT_NODE_SIZE,
    const C: bool = false,
    const PB: usize = DEFAULT_DATA_BITS,
    const NB: usize = DEFAULT_DATA_BITS,
> {
    tree: &'a BTree<K, V, A, O, N, C, PB, NB>,
    /// The half-open range [front, end). Both are normalized positions, so each item and the end
    /// sentinel have exactly one representation and the range is empty exactly when they are
    /// equal.
    front: Location<K, V, O, N, C, PB, NB>,
    /// See `front`.
    end: Location<K, V, O, N, C, PB, NB>,
}
impl<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Iter<'a, K, V, A, O, N, C, PB, NB>
{
    /// The next item from the front, or the tree's end once the iterator is exhausted.
    #[inline]
    pub fn front_cursor(&self) -> Cursor<'a, K, V, A, O, N, C, PB, NB> {
        // An exhausted range can still start at a valid item (a walk leaf's successor, or a range
        // consumed from the back), so it is replaced by the tree's end.
        let pos = if self.front == self.end { self.tree.end_position() } else { self.front };
        Cursor { tree: self.tree, pos }
    }
    /// The next item from the back, or the tree's end once the iterator is exhausted.
    #[inline]
    pub fn back_cursor(&self) -> Cursor<'a, K, V, A, O, N, C, PB, NB> {
        let pos = if self.front == self.end {
            self.tree.end_position()
        } else {
            let mut back = self.end;
            // SAFETY: The iterator borrows the tree, and a nonempty range has an item before end.
            unsafe {
                back.move_prev();
            }
            back
        };
        Cursor { tree: self.tree, pos }
    }
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Clone for Iter<'_, K, V, A, O, N, C, PB, NB>
{
    #[inline]
    fn clone(&self) -> Self {
        Self { tree: self.tree, front: self.front, end: self.end }
    }
}
impl<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Iterator for Iter<'a, K, V, A, O, N, C, PB, NB>
{
    type Item = (K, &'a V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.front == self.end {
            core::hint::cold_path();
            return None;
        }
        // SAFETY: The iterator keeps the tree borrowed, and the front of a nonempty range is an
        // item.
        unsafe {
            let node = node_of(self.front.node);
            let item = node.get(self.front.index);
            self.front.move_next_in(node);
            Some((item.key, &*item.slot.value))
        }
    }
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> DoubleEndedIterator for Iter<'_, K, V, A, O, N, C, PB, NB>
{
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front == self.end {
            core::hint::cold_path();
            return None;
        }
        // SAFETY: The iterator keeps the tree borrowed, and a nonempty range has an item before
        // its end.
        unsafe {
            self.end.move_prev();
            let item = node_of(self.end.node).get(self.end.index);
            Some((item.key, &*item.slot.value))
        }
    }
}
impl<
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> core::iter::FusedIterator for Iter<'_, K, V, A, O, N, C, PB, NB>
{
}
impl<
    K: Key + fmt::Debug,
    V: fmt::Debug,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> fmt::Debug for Iter<'_, K, V, A, O, N, C, PB, NB>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}
impl<
    'a,
    K: Key,
    V,
    A: Allocator,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> IntoIterator for &'a BTree<K, V, A, O, N, C, PB, NB>
{
    type Item = (K, &'a V);
    type IntoIter = Iter<'a, K, V, A, O, N, C, PB, NB>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Mutable iteration is available only without augmented state. Every value is yielded once,
/// including when front and back iteration are interleaved.
pub struct IterMut<
    'a,
    K: Key,
    V,
    A: Allocator,
    const N: usize = DEFAULT_NODE_SIZE,
    const C: bool = false,
    const PB: usize = DEFAULT_DATA_BITS,
    const NB: usize = DEFAULT_DATA_BITS,
> {
    /// The half-open range [front, end), as in `Iter`.
    front: Location<K, V, NoopObserver, N, C, PB, NB>,
    /// See `front`.
    end: Location<K, V, NoopObserver, N, C, PB, NB>,
    marker: PhantomData<&'a mut BTree<K, V, A, NoopObserver, N, C, PB, NB>>,
}
impl<K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    BTree<K, V, A, NoopObserver, N, C, PB, NB>
{
    /// Returns a mutable reference to the value stored with exactly `key`, if any. Only available
    /// without augmented state, which a direct write could not keep current; with an observer use
    /// [`CursorMut::modify`].
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let cursor = self.find(key);
        if !cursor.is_valid() {
            return None;
        }
        let pos = cursor.pos;
        // SAFETY: The exclusive tree borrow covers the selected live leaf value.
        unsafe { Some(node_of(pos.node).value_mut(pos.index)) }
    }
    /// Returns a double-ended iterator over the items in key order, with mutable values. Only
    /// available without augmented state, which a direct write could not keep current.
    #[inline]
    pub fn iter_mut(&mut self) -> IterMut<'_, K, V, A, N, C, PB, NB> {
        IterMut { front: self.first_position(), end: self.end_position(), marker: PhantomData }
    }
}
impl<K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    CursorMut<'_, K, V, A, NoopObserver, N, C, PB, NB>
{
    /// Returns a mutable reference to the value of the item the cursor names, or `None` if it
    /// names no item. Only available without augmented state; with an observer use
    /// [`modify`](Self::modify).
    #[inline]
    pub fn value_mut(&mut self) -> Option<&mut V> {
        if !self.is_valid() {
            return None;
        }
        // SAFETY: Borrowing the cursor exclusively prevents any concurrent access to this value.
        unsafe { Some(node_of(self.pos.node).value_mut(self.pos.index)) }
    }
}
impl<'a, K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    Iterator for IterMut<'a, K, V, A, N, C, PB, NB>
{
    type Item = (K, &'a mut V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.front == self.end {
            core::hint::cold_path();
            return None;
        }
        let pos = self.front;
        // SAFETY: Exclusive tree borrowing prevents structural changes. Movement reads only header
        // fields, key reads project only that field, and the front of the nonempty range is an
        // item that has never been yielded.
        unsafe {
            let node = node_of(pos.node);
            self.front.move_next_in(node);
            Some((node.key(pos.index), node.value_mut(pos.index)))
        }
    }
}
impl<K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    DoubleEndedIterator for IterMut<'_, K, V, A, N, C, PB, NB>
{
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front == self.end {
            core::hint::cold_path();
            return None;
        }
        // SAFETY: As for next; the range shrinks by one item per yield, so meeting endpoints stop
        // iteration before any value is yielded twice.
        unsafe {
            self.end.move_prev();
            let pos = self.end;
            let node = node_of(pos.node);
            Some((node.key(pos.index), node.value_mut(pos.index)))
        }
    }
}
impl<K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    core::iter::FusedIterator for IterMut<'_, K, V, A, N, C, PB, NB>
{
}
impl<K: Key, V, A: Allocator, const N: usize, const C: bool, const PB: usize, const NB: usize>
    fmt::Debug for IterMut<'_, K, V, A, N, C, PB, NB>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IterMut").field("done", &(self.front == self.end)).finish_non_exhaustive()
    }
}

// Cursors and iterators are a tree borrow plus a position, so they may cross threads exactly when
// the corresponding tree borrow may: shared ones when the tree is `Sync`, exclusive ones when it is
// `Send` (and `Sync` for sharing them).
macro_rules! shared_borrow_send_sync {
    ($($ty:ident),*) => {$(
        // SAFETY: Holds `&BTree` and a position into it; sending or sharing it is sending or
        // sharing a `&BTree`, which requires the tree to be `Sync`.
        unsafe impl<
            K: Key + Sync,
            V: Sync,
            A: Allocator + Sync,
            O: Observer<K, V>,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        > Send for $ty<'_, K, V, A, O, N, C, PB, NB>
        where
            O::State: Sync,
        {
        }
        // SAFETY: As above; all shared operations only read.
        unsafe impl<
            K: Key + Sync,
            V: Sync,
            A: Allocator + Sync,
            O: Observer<K, V>,
            const N: usize,
            const C: bool,
            const PB: usize,
            const NB: usize,
        > Sync for $ty<'_, K, V, A, O, N, C, PB, NB>
        where
            O::State: Sync,
        {
        }
    )*};
}
shared_borrow_send_sync!(Cursor, Iter);
// SAFETY: Holds `&mut BTree` and a position; sending it is sending the exclusive tree borrow, which
// requires the tree to be `Send`.
unsafe impl<
    K: Key + Send,
    V: Send,
    A: Allocator + Send,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Send for CursorMut<'_, K, V, A, O, N, C, PB, NB>
where
    O::State: Send,
{
}
// SAFETY: Sharing `&CursorMut` only permits reads, like sharing `&BTree`.
unsafe impl<
    K: Key + Sync,
    V: Sync,
    A: Allocator + Sync,
    O: Observer<K, V>,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Sync for CursorMut<'_, K, V, A, O, N, C, PB, NB>
where
    O::State: Sync,
{
}
// SAFETY: `IterMut` stands in for an exclusive tree borrow, so sending it requires the tree to be
// `Send`. It is `!Sync` through the `NonNull` in its positions; sharing `&IterMut` would be
// harmless anyway, since every method takes `&mut self`.
unsafe impl<
    K: Key + Send,
    V: Send,
    A: Allocator + Send,
    const N: usize,
    const C: bool,
    const PB: usize,
    const NB: usize,
> Send for IterMut<'_, K, V, A, N, C, PB, NB>
{
}

#[cfg(test)]
mod tests {
    use crate::*;

    use rand::rngs::SmallRng;
    use rand::seq::SliceRandom as _;
    use rand::{RngExt as _, SeedableRng as _};
    use std::alloc::Layout;
    use std::cell::{Cell, RefCell};
    use std::cmp::Ordering;
    use std::collections::{BTreeMap, BTreeSet};
    use std::convert::Infallible;
    use std::ops::Bound;
    use std::panic::{self, AssertUnwindSafe};
    use std::ptr::{self, NonNull};
    use std::rc::Rc;
    use std::sync::Once;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Behavior {
        Succeed,
        Fail,
        Random,
    }

    /// Testing allocator that is backed by the heap and can be controlled to succeed and fail
    /// allocations in different ways. All state is in `Cell`s so that `&HeapTestingAllocator` can
    /// be the tree's allocator while the test keeps adjusting it.
    struct HeapTestingAllocator {
        behavior: Cell<Behavior>,
        allow_allocs: Cell<u64>,
        outstanding_allocs: Cell<usize>,
        rng: RefCell<SmallRng>,
    }

    impl HeapTestingAllocator {
        fn new() -> Self {
            Self::with_seed(0x8a34_4d45_e080_e324)
        }

        fn with_seed(seed: u64) -> Self {
            Self {
                behavior: Cell::new(Behavior::Succeed),
                allow_allocs: Cell::new(u64::MAX),
                outstanding_allocs: Cell::new(0),
                rng: RefCell::new(SmallRng::seed_from_u64(seed)),
            }
        }

        fn outstanding_allocs(&self) -> usize {
            self.outstanding_allocs.get()
        }

        /// Cause allocations to be failed based on a fixed pseudo-random pattern.
        fn set_random(&self) {
            self.behavior.set(Behavior::Random);
            self.allow_allocs.set(u64::MAX);
        }

        /// Fail all allocations.
        fn set_fail(&self) {
            self.behavior.set(Behavior::Fail);
        }

        /// Succeed allocations.
        fn set_succeed(&self) {
            self.behavior.set(Behavior::Succeed);
            self.allow_allocs.set(u64::MAX);
        }

        /// Succeed the specified number of allocations, behavior switching to failing them.
        fn set_succeed_n(&self, count: u64) {
            self.behavior.set(Behavior::Succeed);
            self.allow_allocs.set(count);
        }

        /// Allocation interface that the tree expects: a block of `size_align` bytes aligned to
        /// `size_align`, or `None` when told to fail.
        fn allocate_block(&self, size_align: usize) -> Option<NonNull<u8>> {
            match self.behavior.get() {
                Behavior::Fail => return None,
                Behavior::Random => {
                    if self.rng.borrow_mut().random::<bool>() {
                        return None;
                    }
                }
                Behavior::Succeed => {}
            }
            let remaining = self.allow_allocs.get() - 1;
            self.allow_allocs.set(remaining);
            if remaining == 0 {
                self.behavior.set(Behavior::Fail);
            }
            let layout = Layout::from_size_align(size_align, size_align).unwrap();
            // SAFETY: `Layout::from_size_align(size_align, size_align)` succeeded, so `size_align`
            // is a nonzero power of two and `layout` has non-zero size.
            let block = NonNull::new(unsafe { std::alloc::alloc(layout) })?;
            self.outstanding_allocs.set(self.outstanding_allocs.get() + 1);
            Some(block)
        }

        /// Deallocation interface that the tree expects.
        ///
        /// # Safety
        /// `ptr` must be a live, exclusively owned block returned by `allocate_block(size_align)`
        /// (no live references or concurrent accesses) and must not be used or freed again.
        unsafe fn deallocate_block(&self, size_align: usize, ptr: NonNull<u8>) {
            self.outstanding_allocs.set(self.outstanding_allocs.get() - 1);
            let layout = Layout::from_size_align(size_align, size_align).unwrap();
            // SAFETY: Per `# Safety`, `ptr` is a live, exclusively owned block allocated with
            // `std::alloc::alloc(layout)` that will not be used or deallocated again.
            unsafe { std::alloc::dealloc(ptr.as_ptr(), layout) }
        }
    }

    impl Drop for HeapTestingAllocator {
        fn drop(&mut self) {
            // Ensure no memory leaks. All allocations should have been returned. Skipped while
            // unwinding from a failed assertion so the original failure is reported.
            if !std::thread::panicking() {
                assert_eq!(self.outstanding_allocs.get(), 0);
            }
        }
    }

    // SAFETY: Blocks come from `std::alloc::alloc` with `Layout::from_size_align(size, size)`
    // (which panics on invalid sizes), so every returned block is exclusively owned, valid for
    // `size` bytes within a single allocated object, aligned to `size`, and non-overlapping until
    // deallocated.
    unsafe impl Allocator for &HeapTestingAllocator {
        fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
            self.allocate_block(size)
        }

        /// # Safety
        /// As for `Allocator::deallocate`: `ptr` must be a live, exclusively owned block returned
        /// by `allocate(size)` on this allocator with the same `size`, with no live references or
        /// concurrent accesses, and must not be used or deallocated again.
        unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
            // SAFETY: Forwarded from the caller's contract.
            unsafe { self.deallocate_block(size, ptr) }
        }
    }

    /// Testing allocator for the tests in which a panic unwinds out of a mutation, which leaks the
    /// detached nodes by design. It is an arena over `HeapTestingAllocator`: it tracks the blocks
    /// it has handed out and frees the ones still outstanding when it is dropped, so that leak
    /// checkers (LeakSanitizer, Miri) have nothing to report.
    struct ArenaTestingAllocator {
        heap: HeapTestingAllocator,
        // Safety invariant: holds exactly the outstanding blocks of `heap`, keyed by
        // `block.addr().get()`, each storing the original `NonNull<u8>` (preserving provenance)
        // and the size that it was allocated with.
        live: RefCell<BTreeMap<usize, (NonNull<u8>, usize)>>,
    }

    impl ArenaTestingAllocator {
        fn new() -> Self {
            Self { heap: HeapTestingAllocator::new(), live: RefCell::new(BTreeMap::new()) }
        }

        fn outstanding_allocs(&self) -> usize {
            self.heap.outstanding_allocs()
        }
    }

    impl Drop for ArenaTestingAllocator {
        fn drop(&mut self) {
            for (block, size) in core::mem::take(self.live.get_mut()).into_values() {
                // SAFETY: By the invariant of `live`, `block` is a live block returned by
                // `self.heap.allocate_block(size)`. Every allocator handle borrows the arena, so
                // nothing can still use the block, and it is not freed again.
                unsafe { self.heap.deallocate_block(size, block) }
            }
        }
    }

    // SAFETY: Blocks come from `HeapTestingAllocator::allocate_block`, which meets the block
    // requirements (see its impl above). An outstanding block is freed only by `deallocate` or
    // when the arena is dropped, which the trait permits and which cannot happen while a
    // `&ArenaTestingAllocator` is alive.
    unsafe impl Allocator for &ArenaTestingAllocator {
        fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
            let block = self.heap.allocate_block(size)?;
            assert!(self.live.borrow_mut().insert(block.addr().get(), (block, size)).is_none());
            Some(block)
        }

        /// # Safety
        /// As for `Allocator::deallocate`: `ptr` must be a live, exclusively owned block returned
        /// by `allocate(size)` on this allocator with the same `size`, with no live references or
        /// concurrent accesses, and must not be used or deallocated again.
        unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
            assert_eq!(self.live.borrow_mut().remove(&ptr.addr().get()), Some((ptr, size)));
            // SAFETY: Forwarded from the caller's contract. The block is no longer in `live`, so
            // dropping the arena does not free it again.
            unsafe { self.heap.deallocate_block(size, ptr) }
        }
    }

    /// Tree with the heap test allocator, no observer and validation on.
    type TestTree<'a, K, V, const N: usize = DEFAULT_NODE_SIZE> =
        BTree<K, V, &'a HeapTestingAllocator, NoopObserver, N, true>;

    /// `u64 -> u64` tree with an augmented-state observer.
    type ObsTree<'a, O> = BTree<u64, u64, &'a HeapTestingAllocator, O, DEFAULT_NODE_SIZE, true>;

    /// Counts its drops in a shared counter.
    #[derive(Debug)]
    struct DropTracker {
        drops: Rc<Cell<usize>>,
    }

    impl DropTracker {
        fn new(drops: &Rc<Cell<usize>>) -> Self {
            Self { drops: Rc::clone(drops) }
        }
    }

    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    /// Reference-counted test value (used through `Rc`).
    #[derive(Debug)]
    struct TestNode {
        value: u64,
    }

    // ---------------------------------------------------------------------------------------------
    // Core behaviour.
    // ---------------------------------------------------------------------------------------------

    /// Basic insert, find, iterate and erase of a single item.
    #[test]
    fn smoke() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, *const u64>::new(&alloc);
        let item: u64 = 42;

        // Initially empty.
        assert!(tree.is_empty());
        assert!(tree.first() == tree.end());

        // Insert a single item.
        {
            let c = tree.insert(3, &item).unwrap();
            // Seek a copy of the cursor instead of re-borrowing the tree.
            let here = c.as_cursor();
            let mut found = here;
            assert!(found.seek(&3));
            assert!(found == here);
            let (key, value) = c.get().unwrap();
            assert_eq!(key, 3);
            assert!(ptr::eq(*value, &item));
        }

        // No longer empty.
        assert!(tree.first() != tree.end());
        assert!(!tree.is_empty());

        // Single item definitely first item.
        {
            let (key, value) = tree.first().get().unwrap();
            assert_eq!(key, 3);
            assert!(ptr::eq(*value, &item));
        }

        // Find should not return the wrong item.
        assert!(tree.find(&4) == tree.end());
        assert!(tree.find(&2) == tree.end());

        // Erasing should make the tree empty.
        assert_eq!(tree.first_mut().remove().map(|(k, _)| k), Some(3));
        assert!(tree.first() == tree.end());

        assert!(tree.find(&3) == tree.end());
    }

    /// Plain, owning (`Box`) and ref-counted (`Rc`) values are stored and released correctly.
    #[test]
    fn managed_pointers() {
        let alloc = HeapTestingAllocator::new();
        {
            let mut tree = TestTree::<u64, u64>::new(&alloc);
            let c = tree.insert(10, 20).unwrap();
            assert!(c.is_valid());
            let c = tree.first();
            assert!(c != tree.end());
            assert_eq!(c.value(), Some(&20));
            assert_eq!(tree.first_mut().remove(), Some((10, 20)));
            assert!(tree.is_empty());
        }
        {
            let mut tree = TestTree::<u64, Box<DropTracker>>::new(&alloc);
            let destroyed = Rc::new(Cell::new(0));
            let val = Box::new(DropTracker::new(&destroyed));
            let c = tree.insert(1, val).unwrap();
            assert!(c.is_valid());
            // `val` was moved into the tree; the compiler enforces this.
            assert_eq!(destroyed.get(), 0);
            let removed = tree.first_mut().remove();
            assert!(removed.is_some());
            drop(removed);
            assert!(tree.is_empty());
            assert_eq!(destroyed.get(), 1);
        }
        {
            let mut tree = TestTree::<u64, Rc<TestNode>>::new(&alloc);
            let node = Rc::new(TestNode { value: 42 });
            let c = tree.insert(1, Rc::clone(&node)).unwrap();
            assert!(c.is_valid());
            assert_eq!(node.value, 42);
            assert_eq!(Rc::strong_count(&node), 2);
            drop(node);
            // The tree's reference keeps the value alive after the external reference is gone.
            let c = tree.find(&1);
            let stored = c.value().unwrap();
            assert_eq!(stored.value, 42);
            assert_eq!(Rc::strong_count(stored), 1);
            assert!(tree.find_mut(&1).remove().is_some());
            assert!(tree.is_empty());
        }
    }

    /// Allocation failures during insertion return the value and leave the tree unmodified.
    #[test]
    fn allocation_failure() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        // An empty tree must allocate to insert.
        alloc.set_fail();
        assert_eq!(tree.insert(0, 0), Err(InsertError::OutOfMemory(0)));
        assert!(tree.is_empty());
        assert_eq!(alloc.outstanding_allocs(), 0);

        // Attempt to construct a completely full 4 level hierarchy where:
        // Level 1: 1 root node, 3 slots
        // Level 2: 3 intermediate nodes, each 15 slots
        // Level 3: 3 * 15 intermediate nodes, each 15 slots
        // Level 4: 3 * 15 * 15 leaf nodes, each 15 slots
        const ROOT_SLOTS: usize = 3;
        const LEVEL2_NODES: usize = ROOT_SLOTS;
        const LEVEL3_NODES: usize = LEVEL2_NODES * 15;
        const LEAF_NODES: usize = LEVEL3_NODES * 15;
        const LEAF_SLOTS: usize = LEAF_NODES * 15;
        const LEAF_SLOTS_KEY: u64 = LEAF_SLOTS as u64;

        alloc.set_succeed();
        for i in 0..LEAF_SLOTS_KEY {
            let c = tree.insert(i, i).unwrap();
            assert_eq!(c.get(), Some((i, &i)));
        }

        // Validate allocated nodes are as we expect.
        let util = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 64);
        assert_eq!(util.stored_values, LEAF_SLOTS);
        assert_eq!(util.num_non_root_nodes as usize, LEVEL2_NODES + LEVEL3_NODES + LEAF_NODES);

        // Attempting to insert again should fail with allocations disallowed.
        alloc.set_fail();
        assert_eq!(
            tree.insert(LEAF_SLOTS_KEY, LEAF_SLOTS_KEY),
            Err(InsertError::OutOfMemory(LEAF_SLOTS_KEY))
        );

        // An allocation needs to be done at every level before the insertion can succeed.
        for i in 1..4 {
            alloc.set_succeed_n(i);
            assert_eq!(
                tree.insert(LEAF_SLOTS_KEY, LEAF_SLOTS_KEY),
                Err(InsertError::OutOfMemory(LEAF_SLOTS_KEY))
            );
        }
        alloc.set_succeed_n(4);
        let c = tree.insert(LEAF_SLOTS_KEY, LEAF_SLOTS_KEY).unwrap();
        assert_eq!(c.get(), Some((LEAF_SLOTS_KEY, &LEAF_SLOTS_KEY)));
    }

    /// Insertion strategies to test insertion hints.
    #[derive(Clone, Copy, Debug)]
    enum InsertStrategy {
        /// `tree.insert(key, value)`.
        Plain,
        /// `tree.upper_bound_mut(&key).insert(key, value)`.
        HintUpperBound,
        /// `let mut c = tree.upper_bound_mut(&key); c.move_prev(); c.insert(key, value)`.
        HintBeforeUpperBound,
    }

    /// Different insert/erase orderings.
    #[derive(Clone, Copy, Debug)]
    enum Shuffle {
        Identity,
        SwapEnds,
        Reverse,
        Seeded(u64),
    }

    impl Shuffle {
        fn apply(self, vec: &mut [usize]) {
            match self {
                Shuffle::Identity => {}
                Shuffle::SwapEnds => {
                    let last = vec.len() - 1;
                    vec.swap(0, last);
                }
                Shuffle::Reverse => vec.reverse(),
                Shuffle::Seeded(seed) => vec.shuffle(&mut SmallRng::seed_from_u64(seed)),
            }
        }
    }

    type ManyTree<'a> = TestTree<'a, u64, *const u64>;

    /// Performs one insertion attempt. Returns `None` if the allocator failed it, otherwise the
    /// item at the returned cursor and whether that cursor equals `find(key)`.
    fn insert_with(
        tree: &mut ManyTree<'_>,
        strategy: InsertStrategy,
        key: u64,
        value: *const u64,
    ) -> Option<(Option<(u64, *const u64)>, bool)> {
        let result = match strategy {
            InsertStrategy::Plain => tree.insert(key, value),
            InsertStrategy::HintUpperBound | InsertStrategy::HintBeforeUpperBound => {
                // May step to before-begin (an invalid hint): a before-begin cursor is a valid (if
                // useless) hint, so the tree falls back to a full insert.
                let step_back = matches!(strategy, InsertStrategy::HintBeforeUpperBound);
                let mut c = tree.upper_bound_mut(&key);
                if step_back {
                    c.move_prev();
                }
                match c.insert(key, value) {
                    Ok(()) => Ok(c),
                    Err(err) => {
                        let after = c.as_cursor();
                        let mut hint = after;
                        hint.seek_upper_bound(&key);
                        if step_back {
                            hint.move_prev();
                        }
                        assert!(after == hint);
                        Err(err)
                    }
                }
            }
        };
        match result {
            Ok(c) => {
                let here = c.as_cursor();
                let mut found = here;
                let is_find = found.seek(&key) && found == here;
                Some((here.get().map(|(k, v)| (k, *v)), is_find))
            }
            Err(InsertError::OutOfMemory(v)) => {
                assert_eq!(v, value);
                None
            }
            Err(InsertError::DuplicateKey(_)) => panic!("unexpected duplicate key {key}"),
        }
    }

    fn check_bounds(tree: &ManyTree<'_>, expected: &BTreeSet<u64>, probe: u64) {
        let want_lower = expected.range(probe..).next().copied();
        let lower = tree.lower_bound(&probe);
        assert_eq!(lower.key(), want_lower);
        if want_lower.is_none() {
            assert!(lower == tree.end());
        }
        let want_upper = expected.range((Bound::Excluded(probe), Bound::Unbounded)).next().copied();
        let upper = tree.upper_bound(&probe);
        assert_eq!(upper.key(), want_upper);
        if want_upper.is_none() {
            assert!(upper == tree.end());
        }
    }

    /// Helper for performing a test that inserts, finds and then erases in different patterns.
    fn single_insert_find_erase_many_test(
        key_space: usize,
        num_keys: usize,
        strategy: InsertStrategy,
        shuffle_insert: Shuffle,
        shuffle_erase: Shuffle,
        run: u64,
    ) {
        assert!(num_keys <= key_space);

        // Initialize the key space.
        let items: Vec<u64> = (0..key_space as u64).collect();
        let item_ptr = |key: u64| -> *const u64 { &items[key as usize] };

        // Determine the actual items we will be inserting and their order.
        let mut order: Vec<usize> = (0..key_space).collect();
        shuffle_insert.apply(&mut order);
        order.truncate(num_keys);

        // Set the allocator to randomly fail. We will just keep retrying any failed insertion until
        // it succeeds.
        let alloc = HeapTestingAllocator::with_seed(
            0x8a34_4d45_e080_e324 ^ run.wrapping_mul(0x9e37_79b9_7f4a_7c15),
        );
        alloc.set_random();
        let mut tree = ManyTree::new(&alloc);

        // Keep a parallel set of expected keys to simplify validity checks later on.
        let mut expected = BTreeSet::new();
        let validate_every_step = num_keys <= 40;
        for &index in &order {
            let key = items[index];
            let (item, is_find) = loop {
                if let Some(inserted) = insert_with(&mut tree, strategy, key, item_ptr(key)) {
                    break inserted;
                }
                if validate_every_step {
                    assert!(tree.debug_validate_tree());
                    assert!(tree.iter().map(|(k, _)| k).eq(expected.iter().copied()));
                }
            };
            assert_eq!(item, Some((key, item_ptr(key))));
            assert!(is_find);
            expected.insert(key);
        }

        assert!(tree.debug_validate_tree());
        for probe in (0..=key_space as u64).step_by((key_space / 1024).max(1)) {
            check_bounds(&tree, &expected, probe);
        }

        assert!(tree.first() != tree.end());
        // Test forwards iteration.
        {
            let mut expected_it = expected.iter();
            for (key, value) in &tree {
                let want = *expected_it.next().expect("tree has more items than expected");
                assert_eq!(key, want);
                assert_eq!(*value, item_ptr(want));
            }
            assert!(expected_it.next().is_none());
        }
        // Test reverse iteration.
        {
            let mut expected_it = expected.iter().rev();
            let first = tree.first();
            let mut c = tree.end();
            while c != first {
                c.move_prev();
                let want = *expected_it.next().expect("tree has more items than expected");
                assert_eq!(c.get().map(|(k, v)| (k, *v)), Some((want, item_ptr(want))));
            }
            assert!(expected_it.next().is_none());
        }

        // Ensure that after inserting everything all items are findable.
        for &key in &expected {
            let c = tree.find(&key);
            assert!(c.is_valid());
            assert_eq!(c.get().map(|(k, v)| (k, *v)), Some((key, item_ptr(key))));
        }

        // Create the erase order.
        order.sort_unstable();
        shuffle_erase.apply(&mut order);

        for (erased, &index) in order.iter().enumerate() {
            let key = items[index];
            // Erase from both the tree and the expected set, validating that the cursor is left at
            // the next item.
            let mut c = tree.find_mut(&key);
            assert_eq!(c.remove(), Some((key, item_ptr(key))));
            assert!(expected.remove(&key));
            let next_expected = expected.range(key..).next().copied();
            assert_eq!(c.key(), next_expected);
            assert!(tree.find(&key) == tree.end());
            check_bounds(&tree, &expected, key);
            check_bounds(&tree, &expected, key.saturating_sub(1));
            if erased % (num_keys / 16).max(1) == 0 {
                assert!(tree.debug_validate_tree());
            }
        }
        assert!(tree.is_empty());
    }

    /// Inserts, finds and erases many items across all combinations of tree size, key space,
    /// insertion strategy and insert/erase orderings.
    #[test]
    fn insert_find_erase_many() {
        let shuffles = [
            Shuffle::Identity,
            Shuffle::SwapEnds,
            Shuffle::Reverse,
            Shuffle::Seeded(0x8a34_4d45_e080_e324),
            Shuffle::Seeded(0xadbf_f188_0c9c_e89b),
            Shuffle::Seeded(0x9a06_8f41_344e_ec43),
        ];
        let inserts = [
            InsertStrategy::Plain,
            InsertStrategy::HintUpperBound,
            InsertStrategy::HintBeforeUpperBound,
        ];

        // Number of items that place in the tree. The larger sizes are too slow under Miri.
        let num_items: &[usize] = if cfg!(miri) { &[1, 4, 40] } else { &[1, 4, 40, 600, 10000] };

        // Multiplier applied to the number of items to determine key space. Key space > number of
        // items allows for final tree to not necessarily hold purely consecutive keys.
        let key_multiplier = [1, 2, 8];

        // Try all permutations.
        let mut run = 0u64;
        for &items in num_items {
            for mult in key_multiplier {
                for insert in inserts {
                    for insert_shuffle in shuffles {
                        for erase_shuffle in shuffles {
                            single_insert_find_erase_many_test(
                                items * mult,
                                items,
                                insert,
                                insert_shuffle,
                                erase_shuffle,
                                run,
                            );
                            run += 1;
                        }
                    }
                }
            }
        }
    }

    fn run_bounds_test(insertion_order: &[u64]) {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        // Empty tree.
        assert!(tree.lower_bound(&10) == tree.end());
        assert!(tree.upper_bound(&10) == tree.end());

        for &i in insertion_order {
            let c = tree.insert(i, i).unwrap();
            assert!(c.is_valid());
        }

        assert!(tree.debug_validate_tree());
        assert!(tree.calculate_utilization_slow().num_non_root_nodes >= 4);

        for i in 1..=60u64 {
            assert_eq!(tree.lower_bound(&(i * 10)).key(), Some(i * 10));
            if i < 60 {
                assert_eq!(tree.upper_bound(&(i * 10)).key(), Some((i + 1) * 10));
            } else {
                assert!(tree.upper_bound(&(i * 10)) == tree.end());
            }
            assert_eq!(tree.lower_bound(&(i * 10 - 5)).key(), Some(i * 10));
            assert_eq!(tree.upper_bound(&(i * 10 - 5)).key(), Some(i * 10));
        }

        assert!(tree.lower_bound(&605) == tree.end());
        assert!(tree.upper_bound(&605) == tree.end());
    }

    /// `lower_bound` and `upper_bound` for trees built by ascending, descending and shuffled
    /// inserts.
    #[test]
    fn bounds() {
        let ascending: Vec<u64> = (1..=60).map(|i| i * 10).collect();
        let descending: Vec<u64> = ascending.iter().copied().rev().collect();
        let mut shuffled = ascending.clone();
        shuffled.shuffle(&mut SmallRng::seed_from_u64(0x9a06_8f41_344e_ec43));

        // Test with ascending (tail insertion: leaves split without rebalancing).
        run_bounds_test(&ascending);

        // Test with descending (splits and rebalancing at the front).
        run_bounds_test(&descending);

        // Test with shuffled (splits and rebalancing throughout).
        run_bounds_test(&shuffled);
    }

    /// Stepping backwards from `end()` visits every item in descending order.
    #[test]
    fn reverse_iteration() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        for i in 0..100 {
            let c = tree.insert(i, i).unwrap();
            assert!(c.is_valid());
        }

        let mut c = tree.end();
        for i in (1..=100).rev() {
            c.move_prev();
            assert_eq!(c.key(), Some(i - 1));
        }
        assert!(c == tree.first());
    }

    /// Clearing a populated tree, and clearing an already empty tree.
    #[test]
    fn clear() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        for i in 0..1000 {
            let c = tree.insert(i, i).unwrap();
            assert!(c.is_valid());
        }
        assert!(!tree.is_empty());
        tree.clear();
        assert!(tree.is_empty());
        assert!(tree.first() == tree.end());
        // Clear on an empty tree.
        tree.clear();
        assert!(tree.is_empty());
    }

    /// Removing through a cursor hands back the key and value and leaves other items in place.
    #[test]
    fn take() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        assert!(tree.insert(1, 10).unwrap().is_valid());
        assert!(tree.insert(2, 20).unwrap().is_valid());

        let (key, value) = tree.find_mut(&1).remove().unwrap();
        assert_eq!(key, 1);
        assert_eq!(value, 10);
        assert!(tree.find(&1) == tree.end());
        assert_eq!(tree.find(&2).value(), Some(&20));
    }

    /// Erasing the only, first and last items of small trees.
    #[test]
    fn erase_edge_cases() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        // Erase from single element tree.
        assert!(tree.insert(1, 1).unwrap().is_valid());
        assert_eq!(tree.first_mut().remove(), Some((1, 1)));
        assert!(tree.is_empty());

        // Erase first.
        assert!(tree.insert(1, 1).unwrap().is_valid());
        assert!(tree.insert(2, 2).unwrap().is_valid());
        assert_eq!(tree.first_mut().remove(), Some((1, 1)));
        assert_eq!(tree.first().key(), Some(2));
        tree.clear();

        // Erase last.
        assert!(tree.insert(1, 1).unwrap().is_valid());
        assert!(tree.insert(2, 2).unwrap().is_valid());
        assert_eq!(tree.find_mut(&2).remove(), Some((2, 2)));
        assert_eq!(tree.first().key(), Some(1));
        let mut c = tree.first();
        c.move_next();
        assert!(c == tree.end());
    }

    /// Cursor-hinted insertion at the tail, head and middle of a leaf.
    #[test]
    fn hinted_insertion() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        // Tail insertion hint.
        {
            let mut c = tree.insert(1, 1).unwrap();
            assert!(c.is_valid());
            c.insert(2, 2).unwrap();
            assert!(c.is_valid());
            assert_eq!(c.key(), Some(2));
        }
        assert_eq!(tree.find(&2).value(), Some(&2));

        // Head insertion hint.
        {
            let mut c = tree.find_mut(&1);
            c.insert(0, 0).unwrap();
            assert!(c.is_valid());
            assert_eq!(c.key(), Some(0));
        }
        assert_eq!(tree.find(&0).value(), Some(&0));

        // Middle insertion hint.
        tree.clear();
        assert!(tree.insert(1, 1).unwrap().is_valid());
        assert!(tree.insert(3, 3).unwrap().is_valid());
        {
            let mut c = tree.find_mut(&3);
            c.insert(2, 2).unwrap();
            assert!(c.is_valid());
            assert_eq!(c.key(), Some(2));
        }
        assert_eq!(tree.find(&2).value(), Some(&2));
    }

    /// `calculate_utilization_slow` tracks root growth, multi-node trees and emptying.
    #[test]
    fn utilization() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);

        // Empty tree utilization.
        let util: Utilization = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 0);
        assert_eq!(util.num_non_root_nodes, 0);
        assert_eq!(util.stored_values, 0);
        assert_eq!(util.nodes_in_bytes(), 0);

        // Insert a few items to get a size class 0 root.
        assert!(tree.insert(1, 1).unwrap().is_valid());
        let util = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 32);
        assert_eq!(util.num_non_root_nodes, 0);
        assert_eq!(util.stored_values, 1);
        assert_eq!(util.nodes_in_bytes(), 32);

        // Insert to push it to class 1 (64 bytes -> max count 3).
        assert!(tree.insert(2, 2).unwrap().is_valid());
        let util = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 64);
        assert_eq!(util.num_non_root_nodes, 0);
        assert_eq!(util.stored_values, 2);
        assert_eq!(util.nodes_in_bytes(), 64);

        assert!(tree.insert(3, 3).unwrap().is_valid());
        let util = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 64);
        assert_eq!(util.num_non_root_nodes, 0);
        assert_eq!(util.stored_values, 3);
        assert_eq!(util.nodes_in_bytes(), 64);

        // Push to multiple nodes.
        for i in 4..=20 {
            assert!(tree.insert(i, i).unwrap().is_valid());
        }
        let util = tree.calculate_utilization_slow();
        // It should now have multiple nodes.
        assert!(util.num_non_root_nodes > 0);
        assert_eq!(util.stored_values, 20);

        // Calculate expected bytes.
        let expected_bytes = util.root_size_bytes as u64
            + u64::from(util.num_non_root_nodes) * DEFAULT_NODE_SIZE as u64;
        assert_eq!(util.nodes_in_bytes(), expected_bytes);

        // Erase all items to test emptiness again.
        for i in 1..=20 {
            assert_eq!(tree.find_mut(&i).remove(), Some((i, i)));
        }
        let util = tree.calculate_utilization_slow();
        assert_eq!(util.root_size_bytes, 0);
        assert_eq!(util.num_non_root_nodes, 0);
        assert_eq!(util.stored_values, 0);
        assert_eq!(util.nodes_in_bytes(), 0);
    }

    /// Signed, narrow and boolean integral values round-trip through the tree.
    #[test]
    fn integral_types() {
        let alloc = HeapTestingAllocator::new();
        {
            let mut tree = TestTree::<u64, i32>::new(&alloc);
            let mut c = tree.insert(1, -42).unwrap();
            assert!(c.is_valid());
            let value: i32 = *c.value().unwrap();
            assert_eq!(value, -42);
            assert_eq!(c.remove(), Some((1, -42)));
        }
        {
            let mut tree = TestTree::<u64, u8>::new(&alloc);
            let mut c = tree.insert(1, 255).unwrap();
            assert!(c.is_valid());
            let value: u8 = *c.value().unwrap();
            assert_eq!(value, 255);
            assert_eq!(c.remove(), Some((1, 255)));
        }
        {
            let mut tree = TestTree::<u64, bool>::new(&alloc);
            let mut c = tree.insert(1, true).unwrap();
            assert!(c.is_valid());
            let value: bool = *c.value().unwrap();
            assert!(value);
            assert_eq!(c.remove(), Some((1, true)));
        }
    }

    /// `CursorMut::replace` swaps in a new value, handing back (and so dropping) the old one.
    #[test]
    fn update() {
        let alloc = HeapTestingAllocator::new();
        {
            let mut tree = TestTree::<u64, u64>::new(&alloc);
            let mut c = tree.insert(10, 20).unwrap();
            assert!(c.is_valid());
            assert_eq!(c.replace(30), 20);
            assert_eq!(c.value(), Some(&30));
            // Cursor is still valid, can update twice.
            assert_eq!(c.replace(40), 30);
            assert_eq!(c.value(), Some(&40));

            let c = tree.find(&10);
            assert!(c.is_valid());
            assert_eq!(c.value(), Some(&40));
        }
        {
            let mut tree = TestTree::<u64, Box<DropTracker>>::new(&alloc);
            let destroyed1 = Rc::new(Cell::new(0));
            let destroyed2 = Rc::new(Cell::new(0));

            let val1 = Box::new(DropTracker::new(&destroyed1));
            let mut c = tree.insert(1, val1).unwrap();
            assert!(c.is_valid());
            assert_eq!(destroyed1.get(), 0);

            let val2 = Box::new(DropTracker::new(&destroyed2));
            // `replace` hands back the old value, which is dropped right away.
            drop(c.replace(val2));

            // The first value should be destroyed upon being overwritten.
            assert_eq!(destroyed1.get(), 1);
            assert_eq!(destroyed2.get(), 0);

            let removed = c.remove();
            assert!(removed.is_some());
            drop(removed);

            // The second value should be destroyed upon erasure.
            assert_eq!(destroyed2.get(), 1);
            assert!(tree.is_empty());
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct TwoWordState {
        val1: u64,
        val2: u64,
    }

    /// Observer maintaining an order-sensitive hash of the keys and values. The state is
    /// recalculated from scratch on every update.
    struct HashObserver;

    impl Observer<u64, u64> for HashObserver {
        type State = TwoWordState;

        fn calculate<'a>(items: impl Iterator<Item = (u64, &'a u64)> + Clone) -> TwoWordState {
            let mut hash: u64 = 0x1234_5678_90ab_cdef;
            for (k, v) in items {
                hash ^= k;
                hash = hash.rotate_left(13);
                hash = hash.wrapping_add(*v);
            }
            TwoWordState { val1: hash, val2: !hash }
        }

        fn fold(left: TwoWordState, right: TwoWordState) -> TwoWordState {
            let hash = left.val1 ^ right.val1;
            let res = hash.rotate_left(17);
            TwoWordState { val1: res, val2: !res }
        }
    }

    type HashTree<'a> = ObsTree<'a, HashObserver>;

    /// The hash augmented state stays consistent through hinted, plain and erasing operations.
    #[test]
    fn augmented_hash() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = HashTree::new(&alloc);

        assert!(tree.debug_validate_tree());

        // Insert ascending with end() hint (triggers hinted insertion).
        for i in 1..=200u64 {
            let mut hint = tree.end_mut();
            hint.insert(i * 10, i * 5).unwrap();
            assert!(hint.is_valid());
            assert!(tree.debug_validate_tree());
        }

        // Update elements.
        for i in (1..=200u64).step_by(3) {
            let mut c = tree.find_mut(&(i * 10));
            assert_eq!(c.replace(i * 7), i * 5);
            assert!(tree.debug_validate_tree());
            let mut walk_state = TwoWordState::default();
            let mut found = false;
            let status = tree.walk(
                |_| Ok::<_, Infallible>(SubtreeAction::Descend),
                |state, items| {
                    if !found {
                        for (k, _) in items {
                            if k == i * 10 {
                                walk_state = *state;
                                found = true;
                                return Ok(LeafAction::Stop);
                            }
                        }
                    }
                    Ok(LeafAction::Continue)
                },
            );
            assert!(status.is_ok());
            assert!(found);
            assert_eq!(walk_state.val2, !walk_state.val1);
        }

        // Insert descending with a first() hint. These keys are all above the current maximum, so
        // none is below the first item and every insert falls back from the hint to a full search;
        // `augmented_hash_head_insert` covers hinted insertion at the head.
        for i in (1800..=2000u64).rev() {
            let mut hint = tree.first_mut();
            hint.insert(i * 10, i * 5).unwrap();
            assert!(hint.is_valid());
            assert!(tree.debug_validate_tree());
        }

        // Insert in-place with hint.
        for i in 1..=50u64 {
            // `i * 10 - 5` is just below the hinted item `i * 10`: at the head for the first one,
            // in place between two items for the others.
            let mut hint = tree.find_mut(&(i * 10));
            hint.insert(i * 10 - 5, i * 2).unwrap();
            assert!(hint.is_valid());
            assert!(tree.debug_validate_tree());
        }

        // Erase front.
        for i in 1..=50u64 {
            assert!(tree.find_mut(&(i * 10 - 5)).remove().is_some());
            assert!(tree.debug_validate_tree());
            assert!(tree.find_mut(&(i * 10)).remove().is_some());
            assert!(tree.debug_validate_tree());
        }

        // Erase back.
        for i in (1950..=2000u64).rev() {
            assert!(tree.find_mut(&(i * 10)).remove().is_some());
            assert!(tree.debug_validate_tree());
        }

        // Erase middle.
        for i in 100..=150u64 {
            assert!(tree.find_mut(&(i * 10)).remove().is_some());
            assert!(tree.debug_validate_tree());
        }

        tree.clear();
        assert!(tree.debug_validate_tree());

        // Insert random.
        let mut rng = SmallRng::seed_from_u64(12345);
        let mut keys: Vec<u64> = (1..=300).map(|i| i * 10).collect();
        keys.shuffle(&mut rng);

        for &k in &keys {
            assert!(tree.insert(k, k * 2).unwrap().is_valid());
            assert!(tree.debug_validate_tree());
        }

        keys.shuffle(&mut rng);
        for &k in &keys {
            assert_eq!(tree.find_mut(&k).remove(), Some((k, k * 2)));
            assert!(tree.debug_validate_tree());
        }
        assert!(tree.is_empty());
    }

    /// A hinted insert below the first item (the head-insertion fast path) propagates the augmented
    /// state.
    #[test]
    fn augmented_hash_head_insert() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = HashTree::new(&alloc);
        for i in 1..=200u64 {
            tree.insert(i * 10, i * 5).unwrap();
        }
        assert!(tree.debug_validate_tree());
        // Ascending insertion left the leftmost leaf full, so the first insert below the minimum
        // splits it through the unhinted path. The others take the head-insertion fast path, and
        // debug_validate_tree checks that the augmented state was propagated from there.
        for k in (0..5u64).rev() {
            let mut hint = tree.first_mut();
            hint.insert(k, k * 5).unwrap();
            assert_eq!(hint.key(), Some(k));
            assert!(tree.debug_validate_tree());
        }
        for k in 0..5u64 {
            assert_eq!(tree.remove(&k), Some((k, k * 5)));
            assert!(tree.debug_validate_tree());
        }
    }

    /// Observer maintaining the sum of the keys.
    struct SumObserver;

    impl Observer<u64, u64> for SumObserver {
        type State = TwoWordState;

        fn calculate<'a>(items: impl Iterator<Item = (u64, &'a u64)> + Clone) -> TwoWordState {
            TwoWordState { val1: items.map(|(k, _)| k).sum(), val2: 0 }
        }

        fn fold(left: TwoWordState, right: TwoWordState) -> TwoWordState {
            TwoWordState { val1: left.val1 + right.val1, val2: 0 }
        }
    }

    type SumTree<'a> = ObsTree<'a, SumObserver>;

    /// Error returned from a walk callback.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct InternalError;

    /// `walk` visits every item, prunes skipped subtrees, stops early and propagates errors.
    #[test]
    fn walk() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = SumTree::new(&alloc);

        // Empty tree walk.
        let status = tree
            .walk(|_| Ok::<_, Infallible>(SubtreeAction::Descend), |_, _| Ok(LeafAction::Continue));
        assert!(status.is_ok());

        // Single-leaf root: subtree callback is never called, leaf callback once.
        for i in 1..=5u64 {
            assert!(tree.insert(i, i * 2).unwrap().is_valid());
        }
        {
            let mut subtree_calls = 0;
            let mut leaf_calls = 0;
            let mut leaf_sum = 0;
            let mut leaf_keys = Vec::new();
            tree.walk(
                |_| {
                    subtree_calls += 1;
                    Ok::<_, InternalError>(SubtreeAction::Descend)
                },
                |state, items| {
                    leaf_calls += 1;
                    leaf_sum = state.val1;
                    leaf_keys.extend(items.map(|(k, _)| k));
                    Ok(LeafAction::Continue)
                },
            )
            .unwrap();
            assert_eq!(subtree_calls, 0);
            assert_eq!(leaf_calls, 1);
            assert_eq!(leaf_sum, 15);
            assert_eq!(leaf_keys, [1, 2, 3, 4, 5]);

            let status = tree.walk(|_| Ok(SubtreeAction::Descend), |_, _| Err(InternalError));
            assert_eq!(status, Err(InternalError));
        }

        // Populate up to 1..=400 (14 items per node -> three levels).
        for i in 6..=400u64 {
            assert!(tree.insert(i, i * 2).unwrap().is_valid());
        }
        let total_expected_sum: u64 = (1..=400).sum();
        assert_eq!(total_expected_sum, 80_200);

        // Walk over all items and compute sum manually to verify full traversal.
        let mut walked_sum = 0;
        let mut subtree_calls = 0;
        let status = tree.walk(
            |_| {
                subtree_calls += 1;
                Ok::<_, Infallible>(SubtreeAction::Descend)
            },
            |_, items| {
                walked_sum += items.map(|(k, _)| k).sum::<u64>();
                Ok(LeafAction::Continue)
            },
        );
        assert!(status.is_ok());
        assert_eq!(walked_sum, total_expected_sum);
        assert!(subtree_calls >= 3);

        // Use `Skip` below the root to skip non-root subtrees.
        let mut calls = 0;
        let mut skipped_sum = 0;
        let mut pruned_sum = 0;
        let status = tree.walk(
            |state| {
                calls += 1;
                if calls == 1 {
                    Ok::<_, Infallible>(SubtreeAction::Descend)
                } else if calls % 2 == 0 {
                    skipped_sum += state.val1;
                    Ok(SubtreeAction::Skip)
                } else {
                    Ok(SubtreeAction::Descend)
                }
            },
            |_, items| {
                pruned_sum += items.map(|(k, _)| k).sum::<u64>();
                Ok(LeafAction::Continue)
            },
        );
        assert!(status.is_ok());
        assert_eq!(pruned_sum + skipped_sum, total_expected_sum);
        assert!(pruned_sum > 0);
        assert!(skipped_sum > 0);

        // Use `Stop` in leaf to stop early and capture a tree-borrowed reference and cursor.
        let mut partial_sum = 0;
        let mut stopped_value = None;
        let mut after_cursor = None;
        let status = tree.walk(
            |_| Ok::<_, Infallible>(SubtreeAction::Descend),
            |_, mut items| {
                while let Some((k, v)) = items.next() {
                    partial_sum += k;
                    if k == 50 {
                        stopped_value = Some(v);
                        after_cursor = Some(items.front_cursor());
                        return Ok(LeafAction::Stop);
                    }
                }
                Ok(LeafAction::Continue)
            },
        );
        assert!(status.is_ok());
        let expected_partial: u64 = (1..=50).sum();
        assert_eq!(partial_sum, expected_partial);
        assert_eq!(stopped_value, Some(&100));
        assert_eq!(after_cursor.unwrap().key(), Some(51));

        // Use `Stop` below the root to stop after the first child subtree.
        let mut calls = 0;
        let mut first_child_sum = 0;
        let mut leaf_sum = 0;
        let status = tree.walk(
            |state| {
                calls += 1;
                match calls {
                    1 => Ok::<_, Infallible>(SubtreeAction::Descend),
                    2 => {
                        first_child_sum = state.val1;
                        Ok(SubtreeAction::Descend)
                    }
                    _ => Ok(SubtreeAction::Stop),
                }
            },
            |_, items| {
                leaf_sum += items.map(|(k, _)| k).sum::<u64>();
                Ok(LeafAction::Continue)
            },
        );
        assert!(status.is_ok());
        assert_eq!(leaf_sum, first_child_sum);
        assert!(leaf_sum > 0 && leaf_sum < total_expected_sum);

        // Use `Stop` in subtree at the root to stop early before exploring.
        let mut early_subtree_sum = 0;
        let status = tree.walk(
            |_| Ok::<_, Infallible>(SubtreeAction::Stop),
            |_, items| {
                early_subtree_sum += items.map(|(k, _)| k).sum::<u64>();
                Ok(LeafAction::Continue)
            },
        );
        assert!(status.is_ok());
        assert_eq!(early_subtree_sum, 0);

        // Error at the root aborts the walk and is returned.
        let status = tree.walk(|_| Err(InternalError), |_, _| Ok(LeafAction::Continue));
        assert_eq!(status, Err(InternalError));

        // Error below the root aborts before any leaf is visited.
        let mut calls = 0;
        let mut leaf_calls = 0;
        let status = tree.walk(
            |_| {
                calls += 1;
                if calls == 1 { Ok(SubtreeAction::Descend) } else { Err(InternalError) }
            },
            |_, _| {
                leaf_calls += 1;
                Ok(LeafAction::Continue)
            },
        );
        assert_eq!(status, Err(InternalError));
        assert_eq!(leaf_calls, 0);

        // Error from a leaf aborts the walk after visiting that leaf.
        let mut leaf_calls = 0;
        let status = tree.walk(
            |_| Ok(SubtreeAction::Descend),
            |_, _| {
                leaf_calls += 1;
                if leaf_calls == 2 { Err(InternalError) } else { Ok(LeafAction::Continue) }
            },
        );
        assert_eq!(status, Err(InternalError));
        assert_eq!(leaf_calls, 2);
    }

    /// Composite 8-byte key ordered field by field.
    #[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
    struct CustomSmallKey {
        part1: u32,
        part2: u16,
        part3: u16,
    }

    impl Key for CustomSmallKey {
        const MIN: Self = Self { part1: 0, part2: 0, part3: 0 };
    }

    /// Insert, find and remove with a small (8-byte) composite key.
    #[test]
    fn custom_small_key() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<CustomSmallKey, u64>::new(&alloc);

        for i in 1..=100u32 {
            let key = CustomSmallKey { part1: i, part2: 0, part3: 0 };
            assert!(tree.insert(key, u64::from(i) * 2).unwrap().is_valid());
        }

        let key = CustomSmallKey { part1: 50, part2: 0, part3: 0 };
        let c = tree.find(&key);
        assert!(c != tree.end());
        assert_eq!(c.value(), Some(&100));
        assert!(tree.debug_validate_tree());

        assert_eq!(tree.find_mut(&key).remove(), Some((key, 100)));
        assert!(tree.find(&key) == tree.end());
    }

    /// 16-byte key of two words.
    #[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
    struct CustomMediumKey {
        part1: u64,
        part2: u64,
    }

    impl Key for CustomMediumKey {
        const MIN: Self = Self { part1: 0, part2: 0 };
    }

    /// Insert, find and remove with a medium (16-byte) composite key.
    #[test]
    fn custom_medium_key() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<CustomMediumKey, u64>::new(&alloc);

        for i in 1..=100u64 {
            assert!(tree.insert(CustomMediumKey { part1: i, part2: i * 2 }, i).unwrap().is_valid());
        }

        let key = CustomMediumKey { part1: 50, part2: 100 };
        let c = tree.find(&key);
        assert!(c != tree.end());
        assert_eq!(c.value(), Some(&50));
        assert!(tree.debug_validate_tree());

        assert_eq!(tree.find_mut(&key).remove(), Some((key, 50)));
        assert!(tree.find(&key) == tree.end());
    }

    /// 64-byte key.
    #[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
    struct CustomLargeKey {
        parts: [u64; 8],
    }

    impl Key for CustomLargeKey {
        const MIN: Self = Self { parts: [0; 8] };
    }

    /// Insert, find and remove with a large (64-byte) composite key, on a larger node size.
    #[test]
    fn custom_large_key() {
        let alloc = HeapTestingAllocator::new();
        // The node size must be able to hold at least a few items. A 256 byte node can hold ~2-3
        // 72-byte items which is too few so we must override the node size.
        let mut tree = TestTree::<CustomLargeKey, u64, 1024>::new(&alloc);

        for i in 1..=50u64 {
            let mut key = CustomLargeKey::default();
            key.parts[0] = i;
            key.parts[7] = i * 2;
            assert!(tree.insert(key, i).unwrap().is_valid());
        }

        let mut search_key = CustomLargeKey::default();
        search_key.parts[0] = 25;
        search_key.parts[7] = 50;
        let c = tree.find(&search_key);
        assert!(c != tree.end());
        assert_eq!(c.value(), Some(&25));
        assert!(tree.debug_validate_tree());

        assert_eq!(tree.find_mut(&search_key).remove(), Some((search_key, 25)));
        assert!(tree.find(&search_key) == tree.end());
    }

    // ---------------------------------------------------------------------------------------------
    // Ownership, drop guarantees and duplicate keys.
    // ---------------------------------------------------------------------------------------------

    /// Values are dropped exactly once, only when they leave the tree: never by splits, merges or
    /// rotations; once by `replace` (the returned old value), `remove`, `clear` and tree `Drop`;
    /// and never by a failed insert (the value is handed back).
    #[test]
    fn drop_counts_exact() {
        let alloc = HeapTestingAllocator::new();
        let drops = Rc::new(Cell::new(0));
        let mut rng = SmallRng::seed_from_u64(0x0dd5_eed5_0dd5_eed5);
        {
            let mut tree = TestTree::<u64, DropTracker>::new(&alloc);

            // A failed insert hands the value back undropped.
            alloc.set_fail();
            match tree.insert(1, DropTracker::new(&drops)) {
                Err(InsertError::OutOfMemory(v)) => {
                    assert_eq!(drops.get(), 0);
                    drop(v);
                }
                _ => panic!("insert into an empty tree must fail with allocations disallowed"),
            }
            assert_eq!(drops.get(), 1);
            alloc.set_succeed();
            let base = drops.get();

            // Random-order inserts: splits and rebalancing rotations.
            let mut keys: Vec<u64> = (0..2000).collect();
            keys.shuffle(&mut rng);
            for &k in &keys {
                assert!(tree.insert(k, DropTracker::new(&drops)).unwrap().is_valid());
            }
            assert_eq!(drops.get(), base);
            assert!(tree.debug_validate_tree());

            // Replace every tenth value.
            for k in (0..2000u64).step_by(10) {
                let before = drops.get();
                let old = tree.find_mut(&k).replace(DropTracker::new(&drops));
                assert_eq!(drops.get(), before);
                drop(old);
                assert_eq!(drops.get(), before + 1);
            }

            // Duplicate key: the value is handed back and the stored one is untouched.
            let before = drops.get();
            match tree.insert(7, DropTracker::new(&drops)) {
                Err(InsertError::DuplicateKey(v)) => {
                    assert_eq!(drops.get(), before);
                    drop(v);
                }
                _ => panic!("duplicate insert must fail"),
            }
            assert_eq!(drops.get(), before + 1);

            // Remove half in random order: merges and rotations.
            keys.shuffle(&mut rng);
            for &k in &keys[..1000] {
                let before = drops.get();
                let removed = tree.remove(&k);
                assert_eq!(removed.as_ref().map(|(key, _)| *key), Some(k));
                assert_eq!(drops.get(), before);
                drop(removed);
                assert_eq!(drops.get(), before + 1);
            }
            assert!(tree.debug_validate_tree());

            // Cursor removal while walking forward.
            let before = drops.get();
            let mut c = tree.first_mut();
            let mut removed = 0;
            while c.is_valid() {
                if c.key().unwrap().is_multiple_of(3) {
                    drop(c.remove());
                    removed += 1;
                } else {
                    c.move_next();
                }
            }
            assert_eq!(drops.get(), before + removed);
            let remaining = tree.iter().count();

            // `clear` drops everything left.
            let before = drops.get();
            tree.clear();
            assert_eq!(drops.get(), before + remaining);

            // Refill and let the tree's `Drop` release it.
            for k in 0..500 {
                assert!(tree.insert(k, DropTracker::new(&drops)).unwrap().is_valid());
            }
            let before = drops.get();
            drop(tree);
            assert_eq!(drops.get(), before + 500);
        }
    }

    fn check_duplicates_rejected(num_keys: u64) {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);
        for i in 0..num_keys {
            assert!(tree.insert(i, i * 3).unwrap().is_valid());
        }
        let before = tree.calculate_utilization_slow();
        let mid = num_keys / 2;
        let last = num_keys - 1;

        assert_eq!(tree.insert(mid, 999), Err(InsertError::DuplicateKey(999)));
        {
            // Hint at the key itself; on failure the cursor is unchanged.
            let mut c = tree.find_mut(&mid);
            assert_eq!(c.insert(mid, 998), Err(InsertError::DuplicateKey(998)));
            assert_eq!(c.key(), Some(mid));
        }
        {
            // Tail hint with the last key.
            let mut c = tree.end_mut();
            assert_eq!(c.insert(last, 997), Err(InsertError::DuplicateKey(997)));
        }
        {
            // Head hint with the first key.
            let mut c = tree.first_mut();
            assert_eq!(c.insert(0, 996), Err(InsertError::DuplicateKey(996)));
            assert_eq!(c.key(), Some(0));
        }
        {
            // Hint just past the key.
            let mut c = tree.upper_bound_mut(&mid);
            assert_eq!(c.insert(mid, 995), Err(InsertError::DuplicateKey(995)));
            assert_eq!(c.key(), Some(mid + 1));
        }

        assert!(tree.debug_validate_tree());
        assert_eq!(tree.get(&mid), Some(&(mid * 3)));
        assert!(tree.iter().map(|(k, v)| (k, *v)).eq((0..num_keys).map(|i| (i, i * 3))));
        let after = tree.calculate_utilization_slow();
        assert_eq!(after, before);
    }

    /// Duplicate keys are rejected by plain and hinted insertion with the value handed back and the
    /// tree unchanged.
    #[test]
    fn duplicate_key_rejected() {
        check_duplicates_rejected(100);
        check_duplicates_rejected(5);
    }

    // ---------------------------------------------------------------------------------------------
    // Cursors, iteration and layout.
    // ---------------------------------------------------------------------------------------------

    /// The `Cursor`/`CursorMut` seek, peek, modify and `value_mut` calls, `get_mut`, `IterMut`,
    /// `IntoIterator` and `Debug`.
    #[test]
    fn cursor_and_mutable_iteration() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<i64, u64>::new(&alloc);
        for key in -100..100 {
            tree.insert(key, 0).unwrap();
        }
        {
            let mut cursor = tree.first_mut();
            assert_eq!(cursor.key(), Some(-100));
            cursor.move_prev();
            assert!(!cursor.is_valid());
            cursor.move_next();
            assert_eq!(cursor.peek_next().map(|(key, _)| key), Some(-99));
            assert!(cursor.peek_prev().is_none());
            assert!(cursor.seek(&0));
            assert_eq!(cursor.replace(7), 0);
            assert_eq!(
                cursor.modify(|value| {
                    *value += 1;
                    *value
                }),
                8
            );
            *cursor.value_mut().unwrap() = 9;
            cursor.seek_lower_bound(&2);
            assert_eq!(cursor.key(), Some(2));
            cursor.seek_upper_bound(&2);
            assert_eq!(cursor.key(), Some(3));
            cursor.seek_last();
            assert_eq!(cursor.key(), Some(99));
            cursor.seek_end();
            cursor.move_prev();
            assert_eq!(cursor.key(), Some(99));
            assert!(!cursor.seek(&1000));
            cursor.seek_first();
            assert_eq!(cursor.into_cursor().key(), Some(-100));
        }
        assert_eq!(tree.get(&0), Some(&9));
        *tree.get_mut(&0).unwrap() = 10;
        assert_eq!(tree.get(&0), Some(&10));
        assert!(tree.get_mut(&1000).is_none());
        // Hold all yielded references simultaneously; iteration must never borrow entire item
        // slices.
        let mut iter = tree.iter_mut();
        let mut values = Vec::new();
        while let Some(front) = iter.next() {
            values.push(front);
            if let Some(back) = iter.next_back() {
                values.push(back);
            }
        }
        for (key, value) in values {
            *value = (key + 100) as u64;
        }
        assert!(tree.iter().all(|(key, value)| *value == (key + 100) as u64));
        let mut cursor = tree.end();
        cursor.seek_first();
        cursor.seek_last();
        assert_eq!(cursor.key(), Some(99));
        assert!(cursor.seek(&0));
        cursor.seek_lower_bound(&-50);
        assert_eq!(cursor.key(), Some(-50));
        cursor.seek_upper_bound(&-50);
        assert_eq!(cursor.key(), Some(-49));
        cursor.seek_end();
        assert_eq!(cursor, tree.end());
        assert!((&tree).into_iter().eq(tree.iter()));
        assert!(format!("{tree:?}").contains("[0:-100]"));
    }

    #[repr(align(32))]
    #[derive(Clone, Copy, Default, PartialEq)]
    struct AlignedState(u64);
    struct AlignedObserver;
    impl Observer<u64, u128> for AlignedObserver {
        type State = AlignedState;
        fn calculate<'a>(items: impl Iterator<Item = (u64, &'a u128)> + Clone) -> AlignedState {
            AlignedState(items.count() as u64)
        }
        fn fold(left: AlignedState, right: AlignedState) -> AlignedState {
            AlignedState(left.0 + right.0)
        }
    }
    /// Over-aligned augmented state and 16-byte values, which pad the node header.
    #[test]
    fn aligned_layout() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = BTree::<u64, u128, _, AlignedObserver, 512, true>::new(&alloc);
        for key in 0..300 {
            tree.insert(key, u128::from(key)).unwrap();
            assert!(tree.debug_validate_tree());
        }
        for key in (0..300).rev() {
            assert_eq!(tree.remove(&key), Some((key, u128::from(key))));
            assert!(tree.debug_validate_tree());
        }
        assert!(tree.is_empty());
    }

    /// Stepping before the first item more than once stays there, and stepping forward returns to
    /// it.
    #[test]
    fn before_begin_is_sticky() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);
        for key in 0..200 {
            tree.insert(key, key).unwrap();
        }
        let mut cursor = tree.first();
        cursor.move_prev();
        cursor.move_prev();
        assert!(!cursor.is_valid());
        cursor.move_next();
        assert_eq!(cursor.key(), Some(0));
        let mut end = tree.end();
        end.move_next();
        assert!(!end.is_valid());
        end.move_prev();
        assert_eq!(end.key(), Some(199));
    }

    // ---------------------------------------------------------------------------------------------
    // The unchecked configuration (VALIDATE = false): these exercise the paths without
    // `btree_check!` bounds checks, in debug and release builds alike.
    // ---------------------------------------------------------------------------------------------

    /// Validation off: node accessors are unchecked.
    type UncheckedTree<'a, K, V> =
        BTree<K, V, &'a HeapTestingAllocator, NoopObserver, DEFAULT_NODE_SIZE, false>;

    /// `UncheckedTree` with the arena allocator, for tests that leak nodes by design.
    type ArenaUncheckedTree<'a, K, V> =
        BTree<K, V, &'a ArenaTestingAllocator, NoopObserver, DEFAULT_NODE_SIZE, false>;

    thread_local! {
        static QUIET_PANICS: Cell<bool> = const { Cell::new(false) };
    }

    /// `catch_unwind` without printing the (expected) panic message of this thread.
    fn catch_quietly<R>(f: impl FnOnce() -> R) -> Option<R> {
        static HOOK: Once = Once::new();
        HOOK.call_once(|| {
            let default = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                if !QUIET_PANICS.get() {
                    default(info);
                }
            }));
        });
        QUIET_PANICS.set(true);
        let result = panic::catch_unwind(AssertUnwindSafe(f));
        QUIET_PANICS.set(false);
        result.ok()
    }

    /// An exhausted iterator whose range still starts at a valid item (a singleton consumed from
    /// the back, or a non-final walk leaf consumed from the front) reports the tree's end from both
    /// cursor accessors.
    #[test]
    fn exhausted_iterator_cursors_are_end() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = UncheckedTree::<u64, u64>::new(&alloc);
        tree.insert(7, 70).unwrap();
        let mut iter = tree.iter();
        assert_eq!(iter.front_cursor().key(), Some(7));
        assert_eq!(iter.back_cursor().key(), Some(7));
        assert_eq!(iter.next_back().map(|(key, value)| (key, *value)), Some((7, 70)));
        assert!(iter.front_cursor() == tree.end());
        assert!(iter.back_cursor() == tree.end());
        assert!(iter.next().is_none() && iter.next_back().is_none());

        for key in 0..2000 {
            tree.insert(key * 10 + 1, key).unwrap();
        }
        let mut leaves = 0;
        let mut non_final = 0;
        tree.walk(
            |_| Ok::<_, Infallible>(SubtreeAction::Descend),
            |_, mut items| {
                let mut successor = items.back_cursor();
                successor.move_next();
                let count = items.clone().count();
                assert_eq!(items.by_ref().count(), count);
                assert!(items.front_cursor() == tree.end());
                assert!(items.back_cursor() == tree.end());
                leaves += 1;
                non_final += usize::from(successor.is_valid());
                Ok(LeafAction::Continue)
            },
        )
        .unwrap();
        assert!(leaves > 2);
        assert_eq!(non_final, leaves - 1);
    }

    /// Interleaving next and next_back across leaf boundaries yields every item exactly once, in
    /// ascending order from the front and descending order from the back, for shared and mutable
    /// iteration.
    #[test]
    fn mixed_direction_iteration() {
        let alloc = HeapTestingAllocator::new();
        let mut rng = SmallRng::seed_from_u64(0x6d69_7865_6464_6972);
        for size in [0u64, 1, 2, 14, 15, 16, 31, 100, 1000, 3000] {
            let mut tree = UncheckedTree::<u64, u64>::new(&alloc);
            for key in 0..size {
                tree.insert(key, key * 2).unwrap();
            }
            for pattern in 0..4 {
                let pick_front = |rng: &mut SmallRng, step: u64| match pattern {
                    0 => true,
                    1 => false,
                    2 => step % 2 == 0,
                    _ => rng.random::<bool>(),
                };
                let (mut fronts, mut backs) = (Vec::new(), Vec::new());
                let mut iter = tree.iter();
                for step in 0.. {
                    let front = pick_front(&mut rng, step);
                    let Some((key, value)) = (if front { iter.next() } else { iter.next_back() })
                    else {
                        break;
                    };
                    assert_eq!(*value, key * 2);
                    if front { fronts.push(key) } else { backs.push(key) }
                }
                assert!(iter.next().is_none() && iter.next_back().is_none());
                assert!(fronts.is_sorted() && backs.iter().rev().is_sorted());
                fronts.extend(backs.iter().rev());
                assert!(fronts.iter().copied().eq(0..size));

                let (mut fronts, mut backs) = (Vec::new(), Vec::new());
                let mut iter = tree.iter_mut();
                for step in 0.. {
                    let front = pick_front(&mut rng, step);
                    let Some((key, value)) = (if front { iter.next() } else { iter.next_back() })
                    else {
                        break;
                    };
                    assert_eq!(*value, key * 2);
                    if front { fronts.push(key) } else { backs.push(key) }
                }
                assert!(iter.next().is_none() && iter.next_back().is_none());
                fronts.extend(backs.iter().rev());
                assert!(fronts.iter().copied().eq(0..size));
            }
        }
    }

    /// Mutable references yielded from both ends can all be held at once and then written.
    #[test]
    fn iter_mut_retained_references() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = UncheckedTree::<u64, u64>::new(&alloc);
        for key in 0..1500 {
            tree.insert(key, 0).unwrap();
        }
        let mut rng = SmallRng::seed_from_u64(0x7265_7461_696e_6564);
        let mut iter = tree.iter_mut();
        let mut held = Vec::new();
        while let Some(item) = if rng.random::<bool>() { iter.next() } else { iter.next_back() } {
            held.push(item);
        }
        assert_eq!(held.len(), 1500);
        for (key, value) in held {
            *value = key * 3 + 1;
        }
        assert!(tree.iter().all(|(key, value)| *value == key * 3 + 1));
        assert!(tree.iter().map(|(key, _)| key).eq(0..1500));
    }

    /// Appends its key to a shared log when dropped, and optionally panics doing so. The `u32` key
    /// keeps it at 16 bytes, which leaves room for ten items per node.
    struct DropLogger<'a> {
        key: u32,
        log: &'a RefCell<Vec<u32>>,
        panic_on_drop: bool,
    }

    impl Drop for DropLogger<'_> {
        fn drop(&mut self) {
            self.log.borrow_mut().push(self.key);
            if self.panic_on_drop {
                panic!("DropLogger {} panicked", self.key);
            }
        }
    }

    /// Clearing destroys the values from the last to the first: leaves right to left, and each
    /// leaf's values in reverse.
    #[test]
    fn clear_drops_in_reverse_order() {
        let alloc = HeapTestingAllocator::new();
        let mut rng = SmallRng::seed_from_u64(0x7265_7665_7273_6564);
        for size in [1u32, 5, 10, 11, 1000] {
            let log = RefCell::new(Vec::new());
            let mut tree = UncheckedTree::<u32, DropLogger<'_>>::new(&alloc);
            let mut order: Vec<_> = (0..size).collect();
            order.shuffle(&mut rng);
            for key in order {
                let value = DropLogger { key, log: &log, panic_on_drop: false };
                assert!(tree.insert(key, value).is_ok());
            }
            tree.clear();
            assert!(tree.is_empty());
            assert!(log.borrow().iter().copied().eq((0..size).rev()));
            // Tree Drop clears the same way.
            log.borrow_mut().clear();
            for key in 0..size {
                let value = DropLogger { key, log: &log, panic_on_drop: false };
                assert!(tree.insert(key, value).is_ok());
            }
            drop(tree);
            assert!(log.borrow().iter().copied().eq((0..size).rev()));
        }
    }

    /// A destructor that panics during `clear` leaks the rest of the tree instead of dropping any
    /// value twice, and the tree is left empty and usable.
    #[test]
    fn clear_panicking_destructor_leaks() {
        // The unwind leaks the detached nodes by design; the arena frees them when it is dropped.
        let alloc = ArenaTestingAllocator::new();
        let log = RefCell::new(Vec::new());
        let mut tree = ArenaUncheckedTree::<u32, DropLogger<'_>>::new(&alloc);
        for key in 0..1000 {
            let value = DropLogger { key, log: &log, panic_on_drop: key == 500 };
            assert!(tree.insert(key, value).is_ok());
        }
        assert!(catch_quietly(|| tree.clear()).is_none());
        assert!(tree.is_empty());
        assert!(alloc.outstanding_allocs() > 0);
        assert!(log.borrow().iter().copied().eq((500..1000).rev()));
        let value = DropLogger { key: 7, log: &log, panic_on_drop: false };
        assert!(tree.insert(7, value).is_ok());
        drop(tree);
        assert!(log.borrow().iter().copied().eq((500..1000).rev().chain([7])));
    }

    thread_local! {
        static CHAOS: Cell<bool> = const { Cell::new(false) };
        static CHAOS_RNG: RefCell<SmallRng> =
            RefCell::new(SmallRng::seed_from_u64(0x6368_616f_7300_0000));
    }

    /// A key whose ordering, while `CHAOS` is set, is random: inconsistent, asymmetric and
    /// non-transitive, including its equality.
    #[derive(Clone, Copy, Debug)]
    struct ChaoticKey(u64);

    impl Ord for ChaoticKey {
        fn cmp(&self, other: &Self) -> Ordering {
            if !CHAOS.get() {
                return self.0.cmp(&other.0);
            }
            match CHAOS_RNG.with(|r| r.borrow_mut().random_range(0..3u8)) {
                0 => Ordering::Less,
                1 => Ordering::Equal,
                _ => Ordering::Greater,
            }
        }
    }

    impl PartialOrd for ChaoticKey {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    impl PartialEq for ChaoticKey {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other) == Ordering::Equal
        }
    }

    impl Eq for ChaoticKey {}

    impl Key for ChaoticKey {
        const MIN: Self = ChaoticKey(0);
    }

    /// An inconsistent `Ord` may give wrong answers or panic, but must not break memory safety. The
    /// test cannot detect undefined behaviour directly; it drives every key-dependent path of the
    /// unchecked configuration and requires the process to survive (and Miri or a sanitizer to stay
    /// quiet when run under one).
    #[test]
    fn inconsistent_ordering_is_memory_safe() {
        // A panic inside a mutation leaks the detached tree by design; the arena frees its nodes
        // when it is dropped.
        let alloc = ArenaTestingAllocator::new();
        let mut tree = ArenaUncheckedTree::<ChaoticKey, u64>::new(&alloc);
        let mut rng = SmallRng::seed_from_u64(0x696e_636f_6e73_6973);
        // Smaller under Miri, which is what can actually detect undefined behaviour here.
        let (ops, fill) = if cfg!(miri) { (600, 300) } else { (8000, 1500) };
        for _ in 0..ops {
            // Refill whenever a panic has leaked the tree, so that most operations meet a tree
            // several levels deep.
            if tree.is_empty() {
                CHAOS.set(false);
                for _ in 0..fill {
                    let _ = tree.insert(ChaoticKey(rng.random_range(0..(1u64 << 20))), 0);
                }
                CHAOS.set(true);
            }
            let key = ChaoticKey(rng.random_range(0..(1u64 << 20)));
            let op = rng.random_range(0..8usize);
            catch_quietly(|| match op {
                0 => {
                    let _ = tree.insert(key, 1);
                }
                1 => {
                    let mut cursor = tree.upper_bound_mut(&key);
                    cursor.move_prev();
                    let _ = cursor.insert(key, 2);
                }
                2 => {
                    let mut cursor = tree.lower_bound_mut(&key);
                    let _ = cursor.insert(key, 3);
                }
                3 => {
                    let _ = (tree.get(&key), tree.lower_bound(&key).key(), tree.upper_bound(&key));
                }
                4 => {
                    let _ = tree.remove(&key);
                }
                5 => {
                    let _ = tree.lower_bound_mut(&key).remove();
                }
                6 => {
                    let mut cursor = tree.find_mut(&key);
                    if cursor.is_valid() {
                        cursor.modify(|value| *value += 1);
                    }
                }
                _ => {
                    let _ = (tree.iter().count(), tree.iter().rev().count());
                }
            });
        }
        CHAOS.set(false);
        // The structure survives even though the order does not: iteration and teardown still work.
        // Removal may still stop at an ordering check (always the path check in erase, and the
        // node key-ordering `debug_assert!`s when debug assertions are on).
        let count = tree.iter().count();
        assert_eq!(tree.iter().rev().count(), count);
        let mut removed = 0;
        if catch_quietly(|| {
            while tree.first_mut().remove().is_some() {
                removed += 1;
            }
        })
        .is_some()
        {
            assert_eq!(removed, count);
            assert!(tree.is_empty());
        }
    }

    thread_local! {
        static CALCULATE_CALLS: Cell<usize> = const { Cell::new(0) };
        static FOLD_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    /// A stateless observer whose callbacks count their calls. `IS_NOOP` selects whether the tree
    /// may skip them.
    struct CountingObserver<const IS_NOOP: bool>;

    impl<const NOOP: bool> Observer<u64, u64> for CountingObserver<NOOP> {
        type State = ();
        const IS_NOOP: bool = NOOP;
        fn calculate<'a>(_: impl Iterator<Item = (u64, &'a u64)> + Clone) {
            CALCULATE_CALLS.set(CALCULATE_CALLS.get() + 1);
        }
        fn fold(_: (), _: ()) {
            FOLD_CALLS.set(FOLD_CALLS.get() + 1);
        }
    }

    fn observer_calls<const NOOP: bool>() -> [(usize, usize); 3] {
        let alloc = HeapTestingAllocator::new();
        let mut tree =
            BTree::<u64, u64, _, CountingObserver<NOOP>, DEFAULT_NODE_SIZE, false>::new(&alloc);
        let take_calls = || (CALCULATE_CALLS.take(), FOLD_CALLS.take());
        let _ = take_calls();
        for key in 0..2000 {
            tree.insert(key * 7 % 2000, key).unwrap();
        }
        let insert = take_calls();
        assert!(tree.debug_validate_tree());
        let validate = take_calls();
        for key in 0..2000 {
            assert!(tree.remove(&(key * 11 % 2000)).is_some());
        }
        [insert, validate, take_calls()]
    }

    /// A zero-sized augmented state does not make an observer a no-op: its callbacks, and their
    /// side effects, still run on insert, erase and validation unless it opts in with `IS_NOOP`.
    #[test]
    fn zero_sized_state_observer_is_invoked() {
        for (calculate, fold) in observer_calls::<false>() {
            assert!(calculate > 0 && fold > 0, "calculate {calculate}, fold {fold}");
        }
        assert_eq!(observer_calls::<true>(), [(0, 0); 3]);
    }

    /// Removing the only item of a leaf that tail insertion split off unlinks and frees that leaf,
    /// and the root collapses back into the remaining leaf.
    #[test]
    fn erase_emptied_tail_leaf() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);
        // Fifteen items fill the root leaf; the sixteenth splits off a leaf of its own.
        for key in 0..16 {
            tree.insert(key, key).unwrap();
        }
        let util = tree.calculate_utilization_slow();
        assert_eq!((util.root_size_bytes, util.num_non_root_nodes), (64, 2));
        let mut cursor = tree.find_mut(&15);
        assert_eq!(cursor.remove(), Some((15, 15)));
        // The removed item was the last one, so the cursor is left at end(). (Compare through
        // `as_cursor`: `into_cursor` would keep the exclusive borrow of the tree alive.)
        let after = cursor.as_cursor();
        let mut end = after;
        end.seek_end();
        assert!(after == end);
        assert!(tree.find(&15) == tree.end());
        assert!(tree.debug_validate_tree());
        let util = tree.calculate_utilization_slow();
        assert_eq!(
            (util.root_size_bytes, util.num_non_root_nodes, util.stored_values),
            (DEFAULT_NODE_SIZE, 0, 15)
        );
        assert_eq!(alloc.outstanding_allocs(), 1);
        assert!(tree.iter().map(|(key, _)| key).eq(0..15));
    }

    /// A key type whose `MIN` is not its minimum. Keys below it break the tree's lower bound
    /// without affecting insertion, lookup or iteration in a single leaf.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct BadMinKey(u64);
    impl Key for BadMinKey {
        const MIN: Self = BadMinKey(10);
    }

    /// `debug_validate_tree` returns false for an invalid tree, and panics with VALIDATE.
    #[test]
    fn debug_validate_tree_rejects_invalid_tree() {
        let alloc = HeapTestingAllocator::new();
        {
            let mut tree = UncheckedTree::<BadMinKey, u64>::new(&alloc);
            tree.insert(BadMinKey(20), 20).unwrap();
            assert!(tree.debug_validate_tree());
            tree.insert(BadMinKey(5), 5).unwrap();
            assert_eq!(tree.get(&BadMinKey(5)), Some(&5));
            assert!(tree.iter().map(|(key, _)| key.0).eq([5, 20]));
            assert!(!tree.debug_validate_tree());
            assert_eq!(tree.remove(&BadMinKey(5)), Some((BadMinKey(5), 5)));
            assert!(tree.debug_validate_tree());
        }
        {
            let mut tree = TestTree::<BadMinKey, u64>::new(&alloc);
            tree.insert(BadMinKey(5), 5).unwrap();
            assert!(catch_quietly(|| tree.debug_validate_tree()).is_none());
        }
    }

    /// `debug_validate_tree` reports an empty non-leaf root as an invalid tree, without first
    /// reading a key that such a root does not have (which the bounds check rejects here).
    #[test]
    fn debug_validate_tree_rejects_empty_non_leaf_root() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = TestTree::<u64, u64>::new(&alloc);
        // Sixteen ascending keys make a root [MIN, 15] over the leaves [0..=14] and [15].
        for key in 0..16 {
            tree.insert(key, key).unwrap();
        }
        let root = tree.root.unwrap();
        // SAFETY: `tree` is not otherwise borrowed, so no references to its nodes exist. Only the
        // count of the live root changes; validation reads no item of an empty node, and the count
        // is restored below before anything else uses the tree.
        unsafe {
            assert!(!root.is_leaf() && root.count() == 2);
            root.set_count(0);
        }
        let result = panic::catch_unwind(AssertUnwindSafe(|| tree.debug_validate_tree()));
        // SAFETY: As above; this restores the count of the root's two items.
        unsafe { root.set_count(2) };
        assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"invalid tree"));
        assert!(tree.debug_validate_tree());
    }

    /// Checks that `tree` is valid, but not while `new` replaces `old` as the key at `index` of
    /// one of its nodes: the one reached from the root through the child at each index of `path`.
    fn rejects_key(
        tree: &mut UncheckedTree<'_, u64, u64>,
        path: &[u32],
        index: u32,
        old: u64,
        new: u64,
    ) {
        assert!(tree.debug_validate_tree());
        let mut node = tree.root.unwrap();
        // SAFETY: `tree` is exclusively borrowed for this call, so no other references to its
        // nodes exist. Every index is checked against the count of the live node that it is used
        // on, and only intermediate nodes are asked for a child.
        unsafe {
            for &child in path {
                assert!(!node.is_leaf() && child < node.count());
                node = node.child(child);
            }
            assert!(index < node.count() && node.key(index) == old);
            node.update_key(index, new);
            assert!(!tree.debug_validate_tree());
            node.update_key(index, old);
        }
        assert!(tree.debug_validate_tree());
    }

    /// `debug_validate_tree` rejects a key that is not strictly below the separator that follows
    /// its subtree. Lookups route a key equal to a separator to the right of it, so such a key is
    /// unreachable, or duplicates the first key on the other side.
    #[test]
    fn debug_validate_tree_rejects_key_at_separator() {
        let alloc = HeapTestingAllocator::new();
        let mut tree = UncheckedTree::<u64, u64>::new(&alloc);
        // Ascending inserts fill each leaf before starting the next one, so sixteen keys make a
        // root [MIN, 15] over the leaves [0..=14] and [15].
        for key in 0..16 {
            tree.insert(key, key).unwrap();
        }
        // The separator moves down onto the last key of the left leaf.
        rejects_key(&mut tree, &[], 1, 15, 14);
        // The last key of the left leaf moves up onto the separator, the first key on the right.
        rejects_key(&mut tree, &[0], 14, 14, 15);

        // 226 keys make three levels: a root [MIN, 120] over two intermediate nodes with eight
        // leaves each. The last leaf on the left, [105..=119], has no separator after it in its
        // own parent, so its upper bound is the one that the root passes down.
        for key in 16..226 {
            tree.insert(key, key).unwrap();
        }
        rejects_key(&mut tree, &[0, 7], 14, 119, 120);

        // The rightmost path has no upper bound, so it takes the largest key there is.
        tree.insert(u64::MAX, 0).unwrap();
        assert!(tree.debug_validate_tree());
    }

    /// Exercises asymmetric non-default packed data-bit widths (`PB = 4`, `NB = 6`) on a node
    /// layout with more than 31 items per node (`MAX_VALUES = 50`) across `BTree`, `Cursor`,
    /// `CursorMut`, `Iter`, and `IterMut`.
    #[test]
    fn asymmetric_wide_data_bits_tree() {
        type WideTree<'a> =
            BTree<u64, [u64; 4], &'a HeapTestingAllocator, NoopObserver, 2048, true, 4, 6>;
        type WideCursor<'a, 'b> =
            Cursor<'a, u64, [u64; 4], &'b HeapTestingAllocator, NoopObserver, 2048, true, 4, 6>;
        type WideCursorMut<'a, 'b> =
            CursorMut<'a, u64, [u64; 4], &'b HeapTestingAllocator, NoopObserver, 2048, true, 4, 6>;
        type WideIter<'a, 'b> =
            Iter<'a, u64, [u64; 4], &'b HeapTestingAllocator, NoopObserver, 2048, true, 4, 6>;
        type WideIterMut<'a, 'b> =
            IterMut<'a, u64, [u64; 4], &'b HeapTestingAllocator, 2048, true, 4, 6>;

        let alloc = HeapTestingAllocator::new();
        let mut tree = WideTree::new(&alloc);
        const COUNT: u64 = 120;

        // Insert 120 items (exceeding the 50-item leaf capacity so nodes split) in scattered order.
        for i in 0..COUNT {
            let key = (i * 37) % COUNT;
            tree.insert(key, [key, key + 1, key + 2, key + 3]).unwrap();
        }
        assert!(tree.debug_validate_tree());

        // Exercise `find`, `Cursor`, and `Iter` with the explicit asymmetric widths.
        let cursor: WideCursor<'_, '_> = tree.find(&42);
        assert_eq!(cursor.get(), Some((42, &[42, 43, 44, 45])));
        let iter: WideIter<'_, '_> = tree.iter();
        assert_eq!(iter.count(), COUNT as usize);

        // Exercise `IterMut` over all entries.
        let iter_mut: WideIterMut<'_, '_> = tree.iter_mut();
        for (key, value) in iter_mut {
            assert_eq!(value[0], key);
            value[3] += 100;
        }
        assert_eq!(tree.get(&42), Some(&[42, 43, 44, 145]));

        // Exercise `CursorMut` mutation and removal.
        {
            let mut cursor_mut: WideCursorMut<'_, '_> = tree.find_mut(&42);
            assert_eq!(cursor_mut.remove(), Some((42, [42, 43, 44, 145])));
            assert_eq!(cursor_mut.key(), Some(43));
            cursor_mut.insert(42, [42, 43, 44, 145]).unwrap();
        }
        assert!(tree.debug_validate_tree());

        for i in 0..COUNT {
            let key = (i * 53) % COUNT;
            let removed = tree.remove(&key);
            assert_eq!(removed, Some((key, [key, key + 1, key + 2, key + 103])));
        }
        assert!(tree.is_empty());
        assert!(tree.debug_validate_tree());
        assert_eq!(alloc.outstanding_allocs(), 0);
    }
}
