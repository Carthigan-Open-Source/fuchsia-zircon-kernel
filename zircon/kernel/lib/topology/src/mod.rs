// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Captures the physical layout of the core system (processors, caches, etc..).
//! The data will be laid out as a tree, with processor nodes on the bottom and other types above
//! them. The expected usage is to start from a processor node and walk up/down to discover the
//! relationships you are interested in.

use crate::kernel::types::cpu_num_t;
use core::ptr::NonNull;
use debug::{dprintf, ltracef};
use kalloc::Box;
use kalloc::prelude::*;
use zerocopy::TryFromBytes;
use zx_status::Status;

const LOCAL_TRACE: u32 = 0;

const MAX_TOPOLOGY_DEPTH: usize = 20;

#[inline]
fn validation_error(index: usize, message: &str) {
    kprint::kprintln!("Error validating topology at node {:u} : {:s}", index, message);
}

fn grow_vector<T: Default>(new_size: usize, vector: &mut fbl::Vector<T>) -> Result<(), Status> {
    for _ in vector.len()..new_size {
        vector.push_back(T::default()).map_err(|_| Status::NO_MEMORY)?;
    }
    Ok(())
}

fn entity_discriminant(entity: &zbi::TopologyEntity) -> u64 {
    match entity {
        zbi::TopologyEntity::Processor(_) => 1,
        zbi::TopologyEntity::Cluster(_) => 2,
        zbi::TopologyEntity::Cache(_) => 3,
        zbi::TopologyEntity::Die(_) => 4,
        zbi::TopologyEntity::Socket(_) => 5,
        zbi::TopologyEntity::NumaRegion(_) => 6,
    }
}

fn zbi_topology_type_to_string(entity: &zbi::TopologyEntity) -> &'static str {
    match entity {
        zbi::TopologyEntity::Processor(_) => "processor",
        zbi::TopologyEntity::Cluster(_) => "cluster",
        zbi::TopologyEntity::Cache(_) => "cache",
        zbi::TopologyEntity::Die(_) => "die",
        zbi::TopologyEntity::Socket(_) => "socket",
        zbi::TopologyEntity::NumaRegion(_) => "numa_region",
    }
}

/// Reinterprets a slice of `NonNull<Node>` pointers as a slice of `&'a Node` references.
///
/// # Safety
///
/// Every `NonNull<Node>` element in `ptrs` must be properly aligned and point to an initialized
/// `Node` that remains valid and unmodified for the lifetime `'a`.
unsafe fn as_node_slice<'a>(ptrs: &'a [NonNull<Node>]) -> &'a [&'a Node] {
    // SAFETY: `NonNull<Node>` is `#[repr(transparent)]` with identical layout and ABI to
    // `&'a Node` for `Node: Sized` (size and alignment also verified by static assertions below).
    // Because `ptrs` is a valid `&'a [NonNull<Node>]`, `ptrs.as_ptr()` is non-null and properly
    // aligned for `&'a Node` (even when empty), `ptrs` is valid for reads of `ptrs.len()` elements
    // for `'a`, and `ptrs.len() * size_of::<&Node>() <= isize::MAX`. The caller guarantees every
    // pointer in `ptrs` is properly aligned and points to an initialized, immutable `Node` for
    // `'a`.
    unsafe { core::slice::from_raw_parts(ptrs.as_ptr().cast::<&'a Node>(), ptrs.len()) }
}

/// A single node in the topology graph.
pub struct Node {
    entity: zbi::TopologyEntity,
    parent: Option<NonNull<Node>>,
    children: fbl::Vector<NonNull<Node>>,
}

// SAFETY: A `&Node` either refers to a standalone `Node::default()` (which has `parent: None` and
// an empty `children` vector) or borrows from an owning `&Graph` (whose `parent` and `children`
// pointers remain valid and immutable for the lifetime of the borrow). `zbi::TopologyEntity` is
// `Sync` (verified below), `Node` has no interior mutability, and all `&self` methods are
// read-only.
unsafe impl Sync for Node {}

impl Default for Node {
    fn default() -> Self {
        Self {
            entity: zbi::TopologyEntity::Die(zbi::TopologyDie { reserved: 0 }),
            parent: None,
            children: fbl::Vector::new(),
        }
    }
}

impl Node {
    /// Returns a reference to the ZBI topology entity associated with this node.
    pub fn entity(&self) -> &zbi::TopologyEntity {
        &self.entity
    }

    /// Returns a reference to the processor entity for a processor node.
    ///
    /// # Panics
    ///
    /// Panics if this node is not a [`zbi::TopologyEntity::Processor`].
    pub fn processor(&self) -> &zbi::TopologyProcessor {
        match &self.entity {
            zbi::TopologyEntity::Processor(processor) => processor,
            _ => panic!("Node is not a Processor"),
        }
    }

    /// Returns a reference to the parent node, or `None` if this node has no parent.
    pub fn parent(&self) -> Option<&Node> {
        // SAFETY: If `self.parent` is `Some(ptr)`, it points to a valid, immutable `Node` in the
        // owning `Graph` that remains alive for the lifetime of `&self`.
        self.parent.map(|ptr| unsafe { ptr.as_ref() })
    }

    /// Returns a slice of references to this node's children.
    pub fn children(&self) -> &[&Node] {
        // SAFETY: Every pointer in `self.children` points to a valid, immutable `Node` in the
        // owning `Graph` that remains alive for the lifetime of `&self`.
        unsafe { as_node_slice(&self.children) }
    }
}

/// A view of the system topology that is defined in early boot and static during the run of the
/// system.
pub struct Graph {
    processors: fbl::Vector<NonNull<Node>>,
    logical_processor_count: usize,
    /// This is in essence a map with logical ID being the index in the vector.
    /// It will contain duplicates for SMT processors so we need it in addition to `processors`.
    processors_by_logical_id: fbl::Vector<Option<NonNull<Node>>>,
    /// Backing storage for all nodes in the graph. Declared last so the pointer vectors above
    /// are dropped before the nodes they reference. Internal `NonNull<Node>` pointers into
    /// `nodes` remain valid across moves of `Graph` because `NodeStorage` stores a raw
    /// `NonNull<[Node]>`; an `alloc::boxed::Box` there would be `Unique`/`noalias`.
    nodes: NodeStorage,
}

/// Owns the nodes of a [`Graph`] through a raw pointer, so moving the graph never retags the
/// allocation (as moving an `alloc::boxed::Box`, which is `Unique`, would), and the
/// `NonNull<Node>` pointers into it stay valid.
struct NodeStorage(
    // Safety invariant: Uniquely owns an initialized `Box<[Node]>` from `Box::into_non_null`,
    // never freed elsewhere, with no live references when dropped.
    NonNull<[Node]>,
);

impl NodeStorage {
    fn as_ptr(&self) -> *mut [Node] {
        self.0.as_ptr()
    }
}

impl Drop for NodeStorage {
    fn drop(&mut self) {
        // SAFETY: `self.0` satisfies `NodeStorage`'s safety invariant (`Box::into_non_null` on
        // a `Box<[Node]>` from the default allocator), `NodeStorage` is its sole holder, and
        // `drop` runs once, so the allocation is still live and is freed exactly once. All nodes
        // stay initialized, and no internal `NonNull<Node>` pointer is live when dropping.
        drop(unsafe { Box::from_non_null(self.0) });
    }
}

// SAFETY: `Graph` owns `nodes` and its pointer vectors exclusively, with all internal
// `NonNull<Node>` pointers referring only into `nodes` (whose heap address is stable across moves
// of `Graph`). `zbi::TopologyEntity` is `Send` (verified below), and `NodeStorage`/`fbl::Vector`
// use `kalloc::DefaultAllocator`, which is thread-safe for cross-thread deallocation. Once
// constructed, a `Graph` is read-only unless accessed exclusively via `&mut Graph`.
unsafe impl Send for Graph {}
// SAFETY: `Graph` has no interior mutability and all `&self` methods only read `nodes` and the
// pointer vectors (`zbi::TopologyEntity` is `Sync`, verified below).
unsafe impl Sync for Graph {}

zr::static_assert!(core::mem::size_of::<NonNull<Node>>() == core::mem::size_of::<&Node>());
zr::static_assert!(core::mem::align_of::<NonNull<Node>>() == core::mem::align_of::<&Node>());
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<zbi::TopologyEntity>();
};

/// The graph of the system topology. Initialized once during early boot.
static SYSTEM_TOPOLOGY: lazy_init::LazyInit<Graph> = lazy_init::LazyInit::uninit();

impl Graph {
    /// Initializes the system topology `Graph` instance from the given flat
    /// topology. Performs validation on the flat topology before updating the
    /// system graph with the unflattened data. If validation fails an error is
    /// returned and the system graph is left unmodified in its original state.
    ///
    /// Returns `Err(Status::NO_MEMORY)` if dynamic memory allocation fails.
    /// Returns `Err(Status::INVALID_ARGS)` if validation of the flat topology fails.
    ///
    /// # Panics
    ///
    /// Panics if the system topology has already been initialized.
    ///
    /// # Safety
    ///
    /// Must be called on the boot CPU before any secondary CPU starts and before
    /// anything accesses the system topology (e.g., via [`Self::get_system_topology`]),
    /// serialized with respect to any other call to this function or
    /// [`Self::initialize_system_topology_from_raw`]. A failed call leaves the
    /// system topology uninitialized and may be retried with a fallback.
    pub unsafe fn initialize_system_topology(nodes: &[zbi::TopologyNode]) -> Result<(), Status> {
        if nodes.is_empty() {
            return Err(Status::INVALID_ARGS);
        }

        let graph = Self::initialize(nodes)?;

        // Initialize the global system topology graph instance.
        // SAFETY: The caller guarantees this call runs on the boot CPU before any secondary CPU
        // starts, before any reads of `SYSTEM_TOPOLOGY`, and serialized against any other
        // initialization call.
        unsafe {
            SYSTEM_TOPOLOGY.init(graph);
        }
        Ok(())
    }

    /// [`Self::initialize_system_topology`] for a flat array of `zbi_topology_node_t`s whose
    /// encoding has not been checked, such as the one physboot hands off.
    ///
    /// Returns `Err(Status::INVALID_ARGS)` if `nodes` is null, `count` is 0 or any node is not a
    /// valid `zbi::TopologyNode`.
    ///
    /// # Safety
    ///
    /// - Same initialization-ordering requirements as [`Self::initialize_system_topology`]: must
    ///   be called on the boot CPU before any secondary CPU starts and before anything accesses
    ///   the system topology, serialized with respect to other initialization calls.
    /// - If `count > 0` and `nodes` is non-null, `nodes` must point to
    ///   `count * size_of::<zbi::TopologyNode>()` readable, initialized bytes (including any
    ///   padding) contained within a single allocated object without wrapping around the address
    ///   space, and those bytes must remain valid and unmodified for the duration of this call.
    ///   Their bytes need not encode valid `zbi::TopologyNode` values.
    pub unsafe fn initialize_system_topology_from_raw(
        nodes: *const zbi::TopologyNode,
        count: usize,
    ) -> Result<(), Status> {
        if count == 0 || nodes.is_null() {
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: `nodes` is non-null and the caller guarantees it points to
        // `count * size_of::<zbi::TopologyNode>()` readable, initialized bytes (including any
        // padding) within a single allocated object without wrapping around the address space,
        // valid and unmodified for the duration of this call.
        let slice = unsafe { flat_nodes_from_raw(nodes, count) }?;
        // SAFETY: The caller guarantees the early-boot initialization-ordering requirements of
        // `Self::initialize_system_topology`.
        unsafe { Self::initialize_system_topology(slice) }
    }

    /// Builds a topology `Graph` from the given flat topology. Performs
    /// validation on the flat topology before constructing the graph.
    ///
    /// Returns `Err(Status::NO_MEMORY)` if dynamic memory allocation fails.
    /// Returns `Err(Status::INVALID_ARGS)` if validation of the flat topology fails.
    pub fn initialize(flat_nodes: &[zbi::TopologyNode]) -> Result<Graph, Status> {
        debug_assert!(!flat_nodes.is_empty());

        let count = flat_nodes.len();
        ltracef!("count {}\n", count);

        if count == 0 || !Self::validate(flat_nodes) {
            return Err(Status::INVALID_ARGS);
        }

        let nodes = Box::<[Node]>::try_new_default_slice(count).map_err(|_| Status::NO_MEMORY)?;
        let nodes_raw = Box::into_non_null(nodes);
        let nodes_nn = nodes_raw.cast::<Node>();
        let mut nodes_cleanup = zr::defer(|| {
            // SAFETY: On an early error return or an unwind (such as the parent-index assert),
            // `nodes_raw` is still uniquely owned by this function and was produced by
            // `Box::into_non_null` on a `Box<[Node]>` (default allocator), and nothing else has
            // freed it. All nodes remain initialized and the inner mutable borrows have ended, so
            // reconstructing the box frees its elements and backing storage exactly once without
            // leaking.
            let _ = unsafe { Box::from_non_null(nodes_raw) };
        });

        // Create local instances, if successful we will move them to the Graph's fields.
        let mut processors = fbl::Vector::<NonNull<Node>>::new();
        let mut processors_by_logical_id = fbl::Vector::<Option<NonNull<Node>>>::new();
        let mut logical_processor_count: usize = 0;

        for (flat_node_index, flat_node) in flat_nodes.iter().enumerate() {
            // SAFETY: `flat_node_index < count`, so `nodes_nn.add(flat_node_index)` is in-bounds
            // of the heap-allocated `nodes` array. All accesses to `nodes` go through `nodes_nn`
            // to preserve base-allocation pointer provenance.
            let node_nn = unsafe { nodes_nn.add(flat_node_index) };

            let parent_nn = {
                // SAFETY: `node_nn` is in-bounds and initialized, and no other reference to any
                // element of `nodes` is live during this block.
                let node = unsafe { &mut *node_nn.as_ptr() };

                // Copies the type along with its attached info, for every entity type.
                node.entity = flat_node.entity;
                ltracef!(
                    "index {} type {} ({})\n",
                    flat_node_index,
                    entity_discriminant(&node.entity),
                    zbi_topology_type_to_string(&node.entity)
                );

                // Processors are additionally indexed by position and by logical id.
                if let zbi::TopologyEntity::Processor(processor) = &node.entity {
                    processors.push_back(node_nn).map_err(|_| Status::NO_MEMORY)?;
                    logical_processor_count += processor.logical_id_count as usize;

                    for &logical_id in &processor.logical_ids[..processor.logical_id_count as usize]
                    {
                        let index = logical_id as usize;
                        grow_vector(index + 1, &mut processors_by_logical_id)?;
                        processors_by_logical_id[index] = Some(node_nn);
                    }
                }

                if flat_node.parent_index != zbi::TOPOLOGY_NO_PARENT {
                    // Validation should have prevented this.
                    let parent_idx = flat_node.parent_index as usize;
                    assert!(
                        parent_idx < count,
                        "parent_index out of range: {}",
                        flat_node.parent_index
                    );

                    // SAFETY: The `assert!` above guarantees `parent_idx < count`, so
                    // `nodes_nn.add(parent_idx)` is in-bounds of the `count`-element `nodes`
                    // allocation.
                    let parent_nn = unsafe { nodes_nn.add(parent_idx) };
                    node.parent = Some(parent_nn);
                    Some(parent_nn)
                } else {
                    None
                }
            };

            if let Some(mut parent_nn) = parent_nn {
                // SAFETY: `parent_nn` points to an initialized element of `nodes`, and the
                // exclusive borrow of `node` ended at the end of the block above, so no other
                // reference to any element of `nodes` is live.
                let parent = unsafe { parent_nn.as_mut() };
                parent.children.push_back(node_nn).map_err(|_| Status::NO_MEMORY)?;
            }
        }

        nodes_cleanup.cancel();
        // `nodes_cleanup` has been cancelled, so `nodes_raw` is handed over exactly once.
        let nodes = NodeStorage(nodes_raw);

        let graph = Graph { processors, logical_processor_count, processors_by_logical_id, nodes };

        graph.dump();

        Ok(graph)
    }

    /// Provides iterable slice of references to all processor nodes.
    pub fn processors(&self) -> &[&Node] {
        // SAFETY: Every pointer in `self.processors` points to a valid, immutable `Node` in
        // `self.nodes` that remains alive for the lifetime of `&self`.
        unsafe { as_node_slice(&self.processors) }
    }

    /// Number of processor nodes in the topology, this is equivalent to the
    /// number of physical processor cores.
    pub fn processor_count(&self) -> usize {
        self.processors.len()
    }

    /// Number of logical processors in system, this will be different from
    /// `processor_count()` if the system supports SMT.
    pub fn logical_processor_count(&self) -> usize {
        self.logical_processor_count
    }

    /// Finds the processor node that is assigned the given logical id.
    /// Returns a reference to that node, or `Err(Status::NOT_FOUND)` if it wasn't found.
    pub fn processor_by_logical_id(&self, id: cpu_num_t) -> Result<&Node, Status> {
        let Some(Some(ptr)) = self.processors_by_logical_id.get(id as usize) else {
            return Err(Status::NOT_FOUND);
        };
        // SAFETY: Non-null pointers in `self.processors_by_logical_id` point to valid, immutable
        // `Node` instances in `self.nodes` that remain alive for the lifetime of `&self`.
        Ok(unsafe { ptr.as_ref() })
    }

    /// Returns an immutable reference to the system topology graph. This may be
    /// called after the graph is initialized by `Graph::initialize_system_topology`.
    pub fn get_system_topology() -> &'static Graph {
        SYSTEM_TOPOLOGY.get()
    }

    /// Not a fantastic dump routine, but displays everything in the tree, leaf -> root
    /// for every leaf node.
    pub fn dump(&self) {
        kprint::kprintln!("Topology graph (leaves to root):");

        // synthesize a unique id per node in the graph based on the pointer in
        // the array of nodes.
        let nodes_base = self.nodes.as_ptr().addr();
        let node_to_id = |n: &Node| -> usize {
            core::ptr::from_ref(n).addr().wrapping_sub(nodes_base) / core::mem::size_of::<Node>()
        };

        for &cpu in self.processors() {
            let logical_id_0 = match &cpu.entity {
                zbi::TopologyEntity::Processor(proc) => proc.logical_ids[0],
                _ => {
                    debug_assert!(false, "Expected processor entity in processors slice");
                    0
                }
            };
            kprint::kprint!("processor {:u}", logical_id_0);
            let mut cur = cpu.parent();
            while let Some(node) = cur {
                kprint::kprint!(
                    " -> {:s} (id {:u}) ",
                    zbi_topology_type_to_string(&node.entity),
                    node_to_id(node)
                );
                cur = node.parent();
            }
            kprint::kprintln!("");
        }
    }

    /// Validates that in the provided flat topology:
    ///   - all processors are leaf nodes, and all leaf nodes are processors.
    ///   - there are no cycles.
    ///   - It is stored in a "depth first" ordering, with parents adjacent to
    ///     their children.
    fn validate(nodes: &[zbi::TopologyNode]) -> bool {
        debug_assert!(!nodes.is_empty());

        let mut parents = [zbi::TOPOLOGY_NO_PARENT; MAX_TOPOLOGY_DEPTH];
        let mut current_type: Option<u64> = None;
        let mut current_depth: usize = 0;

        let count = nodes.len();
        for index in 0..count {
            // Traverse the nodes in reverse order.
            let current_index = count - index - 1;
            let node = &nodes[current_index];

            if node.parent_index != zbi::TOPOLOGY_NO_PARENT && (node.parent_index as usize) >= count
            {
                validation_error(current_index, "Parent index out of bounds.");
                return false;
            }

            if let zbi::TopologyEntity::Processor(processor) = &node.entity
                && processor.logical_id_count as usize > processor.logical_ids.len()
            {
                validation_error(current_index, "Processor logical_id_count exceeds capacity.");
                return false;
            }

            let discriminant = entity_discriminant(&node.entity);
            let is_processor = matches!(node.entity, zbi::TopologyEntity::Processor(_));

            if let Some(curr_type) = current_type {
                if curr_type != discriminant {
                    if parents[current_depth] != zbi::TOPOLOGY_NO_PARENT
                        && current_index == parents[current_depth] as usize
                    {
                        // If the type changes then it should be the parent of the
                        // previous level.
                        current_depth += 1;

                        if current_depth == MAX_TOPOLOGY_DEPTH {
                            validation_error(
                                current_index,
                                "Structure is too deep, we only support 20 levels.",
                            );
                            return false;
                        }
                    } else if is_processor {
                        // If it isn't the parent of the previous level, but it is a processor
                        // then we have encountered a new branch and should start walking from
                        // the bottom again.

                        // Clear the parent indices for all levels but the top, we want to ensure
                        // that the top level of the new branch reports to the same parent as we
                        // do.
                        for i in (0..current_depth).rev() {
                            parents[i] = zbi::TOPOLOGY_NO_PARENT;
                        }
                        current_depth = 0;
                    } else {
                        // Otherwise the structure is incorrect.
                        validation_error(
                            current_index,
                            "Graph is not stored in correct order, with children adjacent to \
                             parents",
                        );
                        return false;
                    }
                    current_type = Some(discriminant);
                }
            } else {
                current_type = Some(discriminant);
            }

            if parents[current_depth] == zbi::TOPOLOGY_NO_PARENT {
                parents[current_depth] = node.parent_index;
            } else if parents[current_depth] != node.parent_index {
                validation_error(current_index, "Parents at level do not match.");
                return false;
            }

            // Ensure that all leaf nodes are processors.
            if current_depth == 0 && !is_processor {
                validation_error(current_index, "Encountered a leaf node that isn't a processor.");
                return false;
            }

            // Ensure that all processors are leaf nodes.
            if current_depth != 0 && is_processor {
                validation_error(current_index, "Encountered a processor that isn't a leaf node.");
                return false;
            }

            // By the time we reach the first parent we should be at the maximum depth and have no
            // parents defined.
            if current_index == 0
                && parents[current_depth] != zbi::TOPOLOGY_NO_PARENT
                && (current_depth == MAX_TOPOLOGY_DEPTH - 1
                    || parents[current_depth + 1] == zbi::TOPOLOGY_NO_PARENT)
            {
                validation_error(current_index, "Top level of tree should not have a parent");
                return false;
            }
        }
        true
    }
}

/// Returns an immutable reference to the system topology graph. This may be
/// called after the graph is initialized by `Graph::initialize_system_topology`.
#[inline]
pub fn get_system_topology() -> &'static Graph {
    Graph::get_system_topology()
}

/// Looks up the performance class of the given logical CPU. Returns zero if no
/// cpu or cluster node is found.
pub fn get_performance_class(cpu_id: cpu_num_t) -> u8 {
    let Ok(cpu_node) = get_system_topology().processor_by_logical_id(cpu_id) else {
        dprintf!(INFO, "System topology: Failed to get processor node for cpu {}\n", cpu_id);
        return 0;
    };

    let mut current = cpu_node.parent();
    while let Some(node) = current {
        if let zbi::TopologyEntity::Cluster(ref cluster) = *node.entity() {
            return cluster.performance_class;
        }
        current = node.parent();
    }

    0
}

/// Views `count` C `zbi_topology_node_t`s as a `zbi::TopologyNode` slice.
///
/// The memory typically comes from the bootloader, so the encoding of each node is checked:
/// `zbi::TopologyEntity` and `zbi::TopologyArchitectureInfo` are Rust enums, and a reference to
/// one with an unknown discriminant is undefined behavior. Returns `Err(Status::INVALID_ARGS)`
/// if any node is not a valid `zbi::TopologyNode`.
///
/// # Safety
///
/// `nodes` must be non-null and point to `count * size_of::<zbi::TopologyNode>()` readable,
/// initialized bytes (including any padding) contained within a single allocated object without
/// wrapping around the address space, and those bytes must remain valid and unmodified for `'a`.
unsafe fn flat_nodes_from_raw<'a>(
    nodes: *const zbi::TopologyNode,
    count: usize,
) -> Result<&'a [zbi::TopologyNode], Status> {
    let size =
        count.checked_mul(core::mem::size_of::<zbi::TopologyNode>()).ok_or(Status::INVALID_ARGS)?;
    if size > isize::MAX as usize {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `nodes` is non-null (and `u8` has alignment 1), `size <= isize::MAX`, and the caller
    // guarantees the `size` bytes are readable and initialized (including any padding), lie within
    // a single allocated object without wrapping around the address space, and remain valid and
    // unmodified for `'a`.
    let bytes = unsafe { core::slice::from_raw_parts(nodes.cast::<u8>(), size) };
    <[zbi::TopologyNode]>::try_ref_from_bytes(bytes).map_err(|_| {
        kprint::kprintln!("Error validating topology : Invalid node encoding.");
        Status::INVALID_ARGS
    })
}

#[cfg(ktest)]
mod tests;
