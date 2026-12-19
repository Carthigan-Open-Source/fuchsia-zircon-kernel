// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel glue for the `btree` library.
//!
//! The `btree` library is `no_std` and allocator-agnostic: every tree is parameterised on an
//! [`Allocator`] that hands out power-of-two sized, size-aligned node blocks. This module
//! provides the kernel's default allocator, [`GlobalSlabAllocator`], which serves nodes from a set
//! of global [`PageSlabAllocator`](crate::vm::page_slab_allocator::PageSlabAllocator)s, one per
//! node size class (32, 64, 128, 256 and 512 bytes), shared by every tree in the kernel. Each slab
//! allocator is guarded by its own singleton critical mutex.
//!
//! The slab allocators are constructed in place by an init hook that runs just before
//! `LK_INIT_LEVEL_VM_PREHEAP`, while the kernel is still single threaded. Constructing them does
//! not allocate: slabs are only obtained from the PMM when a tree first asks for a node.
//!
//! `btree.cc` forwards the C++ `btree::GlobalSlabAllocator` to the same slabs through
//! `rust_btree_global_slab_allocator_allocate` and
//! `rust_btree_global_slab_allocator_deallocate`, so C++ and Rust trees share the same pools.

use super::Allocator;
use core::ffi::c_void;
use core::ptr::NonNull;

/// Global slabs that provide btree nodes, one for each size class, shared by all btrees. These
/// back both the Rust [`GlobalSlabAllocator`] and, through the trampolines below, the C++
/// `btree::GlobalSlabAllocator`.
mod global_slabs {
    use crate::arch_rs::{CpuAlignMarker, MAX_CACHE_LINE};
    use crate::ksync_kernel::TrackedCriticalMutex;
    use crate::vm::page_slab_allocator::{BaseSlabProvider, PageSlabAllocator};
    use core::ffi::c_void;
    use core::mem::{align_of, offset_of, size_of};
    use core::pin::Pin;
    use core::ptr::NonNull;
    use ksync::{KCell, KMutex};
    use lazy_init::{LazyInit, NoCheck};
    use pin_init::pin_init;

    /// Singleton container holding the five global btree node slab allocators and their
    /// corresponding per-size-class singleton locks.
    ///
    /// Uses `#[repr(C)]` and per-size-class [`CpuAlignMarker`] fields to place each
    /// `(slab_lock*, node_slab*)` pair on its own cache line, keeping each lock adjacent to the
    /// slab it protects without false sharing across size classes.
    ///
    /// # Invariants
    ///
    /// Only ever instantiated once in the singleton `GLOBAL_SLABS` static; no other `GlobalSlabs`
    /// instance or instance of any of its `GlobalSlabsSlabLock*Class` singleton lock classes may
    /// be created.
    #[ksync::guarded]
    #[repr(C)]
    struct GlobalSlabs {
        _align32: CpuAlignMarker,
        /// Mutex that protects `node_slab32`.
        #[mutex(flags = ksync::LOCK_FLAGS_SINGLETON_LOCK)]
        slab_lock32: KMutex<TrackedCriticalMutex>,

        /// Slab used for allocating 32-byte btree nodes.
        // Safety invariant: Every slab page linked into `node_slab32` is a PMM page in the `SLAB`
        // state allocated and owned exclusively by this singleton allocator. Its
        // `state_union.slab` metadata and free entries are only accessed while holding
        // `slab_lock32`.
        #[pin]
        #[guarded_by(slab_lock32)]
        node_slab32: PageSlabAllocator<32, BaseSlabProvider>,

        _align64: CpuAlignMarker,
        /// Mutex that protects `node_slab64`.
        #[mutex(flags = ksync::LOCK_FLAGS_SINGLETON_LOCK)]
        slab_lock64: KMutex<TrackedCriticalMutex>,

        /// Slab used for allocating 64-byte btree nodes.
        // Safety invariant: As for `node_slab32`, guarded by `slab_lock64`.
        #[pin]
        #[guarded_by(slab_lock64)]
        node_slab64: PageSlabAllocator<64, BaseSlabProvider>,

        _align128: CpuAlignMarker,
        /// Mutex that protects `node_slab128`.
        #[mutex(flags = ksync::LOCK_FLAGS_SINGLETON_LOCK)]
        slab_lock128: KMutex<TrackedCriticalMutex>,

        /// Slab used for allocating 128-byte btree nodes.
        // Safety invariant: As for `node_slab32`, guarded by `slab_lock128`.
        #[pin]
        #[guarded_by(slab_lock128)]
        node_slab128: PageSlabAllocator<128, BaseSlabProvider>,

        _align256: CpuAlignMarker,
        /// Mutex that protects `node_slab256`.
        #[mutex(flags = ksync::LOCK_FLAGS_SINGLETON_LOCK)]
        slab_lock256: KMutex<TrackedCriticalMutex>,

        /// Slab used for allocating 256-byte btree nodes.
        // Safety invariant: As for `node_slab32`, guarded by `slab_lock256`.
        #[pin]
        #[guarded_by(slab_lock256)]
        node_slab256: PageSlabAllocator<256, BaseSlabProvider>,

        _align512: CpuAlignMarker,
        /// Mutex that protects `node_slab512`.
        #[mutex(flags = ksync::LOCK_FLAGS_SINGLETON_LOCK)]
        slab_lock512: KMutex<TrackedCriticalMutex>,

        /// Slab used for allocating 512-byte btree nodes.
        // Safety invariant: As for `node_slab32`, guarded by `slab_lock512`.
        #[pin]
        #[guarded_by(slab_lock512)]
        node_slab512: PageSlabAllocator<512, BaseSlabProvider>,
    }

    // Verify each `(slab_lock*, node_slab*)` pair fits on its own dedicated cache line and that
    // `GLOBAL_SLABS` is cache-line-aligned with size a multiple of `MAX_CACHE_LINE`.
    const _: () = {
        assert!(align_of::<GlobalSlabs>() == MAX_CACHE_LINE);
        assert!(align_of::<LazyInit<GlobalSlabs, NoCheck>>() == MAX_CACHE_LINE);
        assert!(offset_of!(GlobalSlabs, slab_lock32) == 0);
        assert!(offset_of!(GlobalSlabs, slab_lock64) == MAX_CACHE_LINE);
        assert!(offset_of!(GlobalSlabs, slab_lock128) == 2 * MAX_CACHE_LINE);
        assert!(offset_of!(GlobalSlabs, slab_lock256) == 3 * MAX_CACHE_LINE);
        assert!(offset_of!(GlobalSlabs, slab_lock512) == 4 * MAX_CACHE_LINE);
        assert!(size_of::<GlobalSlabs>() == 5 * MAX_CACHE_LINE);
        assert!(size_of::<LazyInit<GlobalSlabs, NoCheck>>() == 5 * MAX_CACHE_LINE);
    };

    /// Singleton container holding the global btree node slabs.
    ///
    /// # Invariants
    ///
    /// Initialized at `LK_INIT_LEVEL_VM_PREHEAP - 1` by `global_page_slab_init`, during
    /// single-threaded early init before SMP bringup or any btree node allocation.
    static GLOBAL_SLABS: LazyInit<GlobalSlabs, NoCheck> = LazyInit::uninit();

    impl GlobalSlabs {
        /// Returns a shared reference to the initialized global btree slab singleton.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `GLOBAL_SLABS` has been initialized (i.e. this call runs
        /// after `LK_INIT_LEVEL_VM_PREHEAP - 1` completes).
        #[inline]
        unsafe fn get() -> &'static Self {
            // SAFETY: Per `# Safety`, `GLOBAL_SLABS` has already been initialized at
            // `LK_INIT_LEVEL_VM_PREHEAP - 1` by `global_page_slab_init`.
            unsafe { GLOBAL_SLABS.get_unchecked() }
        }
    }

    const _: () = {
        /// Initializes the global btree slab allocators in place.
        ///
        /// This runs during single-threaded early init, before any btree node allocation.
        fn init_slab_allocators(_level: init::LkInitLevel) {
            let init = pin_init!(GlobalSlabs {
                _align32: CpuAlignMarker,
                slab_lock32 <- KMutex::init(),
                node_slab32 <- KCell::pin_init(PageSlabAllocator::new_with(pin_init::init!(
                    BaseSlabProvider {}
                ))),
                _align64: CpuAlignMarker,
                slab_lock64 <- KMutex::init(),
                node_slab64 <- KCell::pin_init(PageSlabAllocator::new_with(pin_init::init!(
                    BaseSlabProvider {}
                ))),
                _align128: CpuAlignMarker,
                slab_lock128 <- KMutex::init(),
                node_slab128 <- KCell::pin_init(PageSlabAllocator::new_with(pin_init::init!(
                    BaseSlabProvider {}
                ))),
                _align256: CpuAlignMarker,
                slab_lock256 <- KMutex::init(),
                node_slab256 <- KCell::pin_init(PageSlabAllocator::new_with(pin_init::init!(
                    BaseSlabProvider {}
                ))),
                _align512: CpuAlignMarker,
                slab_lock512 <- KMutex::init(),
                node_slab512 <- KCell::pin_init(PageSlabAllocator::new_with(pin_init::init!(
                    BaseSlabProvider {}
                ))),
            });
            // SAFETY: `init_slab_allocators` is unreachable outside this anonymous const block and
            // runs once on the boot CPU with interrupts disabled at `LK_INIT_LEVEL_VM_PREHEAP - 1`
            // (after `call_constructors()` registers `rust_lock_classes` and before SMP bringup or
            // any btree node allocation), so initialization is strictly serialized against all
            // other accesses.
            let Ok(()) = unsafe { Pin::static_ref(&GLOBAL_SLABS).init_pin(init) };
        }

        init::lk_init_hook!(
            global_page_slab_init,
            init_slab_allocators,
            init::LkInitLevel(init::LK_INIT_LEVEL_VM_PREHEAP.0 - 1)
        );
    };

    /// Allocates an uninitialized, `size_align`-aligned block of `size_align` bytes from the
    /// global btree slab for that size class (`32`, `64`, `128`, `256`, or `512`), returning
    /// `None` if allocation fails.
    ///
    /// Acquires the size class's `CriticalMutex`, so this must be called in blockable thread
    /// context with no spinlocks held, no active `ChainLockTransaction`, and without already
    /// holding that slab lock.
    ///
    /// # Panics
    ///
    /// Panics if `size_align` is not one of `32`, `64`, `128`, `256`, or `512`.
    ///
    /// # Safety
    ///
    /// `GLOBAL_SLABS` must have been initialized (i.e. this call runs after
    /// `LK_INIT_LEVEL_VM_PREHEAP - 1` completes).
    // Keep out of line so ThinLTO does not inline `ksync::lock!`'s address-taken stack-pinned
    // guard state into callers (which on debug x64 builds injects SafeStack/stack-canary frames
    // and grows caller stack frames), which now include the Rust `BTree` mutation paths.
    #[inline(never)]
    pub(super) unsafe fn allocate(size_align: usize) -> Option<NonNull<c_void>> {
        // SAFETY: Per `# Safety`, `GLOBAL_SLABS` has been initialized (after
        // `LK_INIT_LEVEL_VM_PREHEAP - 1`).
        let slabs = unsafe { GlobalSlabs::get() };
        match size_align {
            32 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock32());
                guard.as_mut().node_slab32_mut().allocate_bytes().ok()
            }
            64 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock64());
                guard.as_mut().node_slab64_mut().allocate_bytes().ok()
            }
            128 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock128());
                guard.as_mut().node_slab128_mut().allocate_bytes().ok()
            }
            256 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock256());
                guard.as_mut().node_slab256_mut().allocate_bytes().ok()
            }
            512 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock512());
                guard.as_mut().node_slab512_mut().allocate_bytes().ok()
            }
            _ => panic!("unsupported btree slab size_align"),
        }
    }

    /// Deallocates the `size_align`-byte btree node storage referenced by `ptr` back to the
    /// global btree slab for that size class (`32`, `64`, `128`, `256`, or `512`). Assumes any
    /// node at `ptr` has already been destroyed.
    ///
    /// Acquires the size class's `CriticalMutex`, so this must be called in blockable thread
    /// context with no spinlocks held, no active `ChainLockTransaction`, and without already
    /// holding that slab lock.
    ///
    /// # Panics
    ///
    /// Panics if `size_align` is not one of `32`, `64`, `128`, `256`, or `512`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `GLOBAL_SLABS` has been initialized (i.e. this call runs after
    ///   `LK_INIT_LEVEL_VM_PREHEAP - 1` completes).
    /// - `ptr` was obtained from a prior call to [`allocate`] with the same `size_align`, has
    ///   already been destroyed (no live references to it remain), and has not already been
    ///   deallocated.
    // Keep out of line for the same reason as `allocate`.
    #[inline(never)]
    pub(super) unsafe fn deallocate(size_align: usize, ptr: NonNull<c_void>) {
        // SAFETY: Per `# Safety`, `GLOBAL_SLABS` has been initialized (after
        // `LK_INIT_LEVEL_VM_PREHEAP - 1`).
        let slabs = unsafe { GlobalSlabs::get() };
        match size_align {
            32 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock32());
                // SAFETY: Per `# Safety`, `ptr` was obtained from `node_slab32` via
                // `allocate(32)`, has not already been deallocated, and no live references to it
                // remain.
                unsafe { guard.as_mut().node_slab32_mut().deallocate_bytes(ptr) };
            }
            64 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock64());
                // SAFETY: Per `# Safety`, `ptr` was obtained from `node_slab64` via
                // `allocate(64)`, has not already been deallocated, and no live references to it
                // remain.
                unsafe { guard.as_mut().node_slab64_mut().deallocate_bytes(ptr) };
            }
            128 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock128());
                // SAFETY: Per `# Safety`, `ptr` was obtained from `node_slab128` via
                // `allocate(128)`, has not already been deallocated, and no live references to it
                // remain.
                unsafe { guard.as_mut().node_slab128_mut().deallocate_bytes(ptr) };
            }
            256 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock256());
                // SAFETY: Per `# Safety`, `ptr` was obtained from `node_slab256` via
                // `allocate(256)`, has not already been deallocated, and no live references to it
                // remain.
                unsafe { guard.as_mut().node_slab256_mut().deallocate_bytes(ptr) };
            }
            512 => {
                ksync::lock!(let mut guard = slabs.lock_slab_lock512());
                // SAFETY: Per `# Safety`, `ptr` was obtained from `node_slab512` via
                // `allocate(512)`, has not already been deallocated, and no live references to it
                // remain.
                unsafe { guard.as_mut().node_slab512_mut().deallocate_bytes(ptr) };
            }
            _ => panic!("unsupported btree slab size_align"),
        }
    }
}

/// The kernel's default btree node allocator: a zero-sized handle onto the global, per-size-class
/// page slab allocators shared by every tree. It must not be used before `global_page_slab_init`
/// has run, at `LK_INIT_LEVEL_VM_PREHEAP - 1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlobalSlabAllocator;

// SAFETY: Each size class is served by a `PageSlabAllocator<size, _>`, whose blocks are exactly
// `size` bytes, aligned to `size`, and exclusively owned by the caller until deallocated. A block
// is always returned to the slab allocator of the size class it came from. `Self` is a zero-sized
// handle, so no block lies inside it, and using, copying, or moving it invalidates none.
unsafe impl Allocator for GlobalSlabAllocator {
    const MAX_NODE_SIZE: usize = 512;

    fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
        // SAFETY: `global_page_slab_init` initializes `GLOBAL_SLABS` at
        // `LK_INIT_LEVEL_VM_PREHEAP - 1`, during single-threaded early boot and before any btree
        // exists to allocate a node, so the slabs are initialized by the time any tree gets here.
        unsafe { global_slabs::allocate(size) }.map(NonNull::cast)
    }

    /// # Safety
    /// `ptr` must be a live block returned by `allocate(size)` on this allocator for exactly
    /// `size` bytes, and must not have been deallocated already.
    unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
        // SAFETY: `ptr` came from `allocate(size)`, so `GLOBAL_SLABS` is initialized. The caller
        // guarantees that `ptr` was returned by `allocate(size)` on this allocator, i.e. by
        // `global_slabs::allocate(size)`, that it has not been freed, and that the node in it has
        // been destroyed.
        unsafe { global_slabs::deallocate(size, ptr.cast()) }
    }
}

/// Allocates uninitialized `size_align`-aligned storage of `size_align` bytes from the global
/// btree slab for that size class, returning null if allocation fails.
///
/// Has the same calling context requirements and panics as [`global_slabs::allocate`].
///
/// # Safety
///
/// The caller must uphold [`global_slabs::allocate`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/lib/btree/btree.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_btree_global_slab_allocator_allocate(size_align: usize) -> *mut c_void {
    // SAFETY: Discharged by this function's `# Safety` precondition.
    unsafe { global_slabs::allocate(size_align) }.map_or(core::ptr::null_mut(), NonNull::as_ptr)
}

/// Deallocates the `size_align`-byte btree node storage referenced by `ptr` back to the global
/// btree slab for that size class.
///
/// Has the same calling context requirements and panics as [`global_slabs::deallocate`].
///
/// # Safety
///
/// `ptr` must be non-null, and the caller must uphold [`global_slabs::deallocate`]'s `# Safety`
/// contract for it (in particular, `ptr` must have been returned by
/// [`rust_btree_global_slab_allocator_allocate`] with the same `size_align`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/lib/btree/btree.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_btree_global_slab_allocator_deallocate(
    size_align: usize,
    ptr: *mut c_void,
) {
    debug_assert!(!ptr.is_null());
    // SAFETY: Per `# Safety`, `ptr` is non-null (satisfying `NonNull::new_unchecked`) and
    // satisfies `global_slabs::deallocate`'s preconditions.
    unsafe { global_slabs::deallocate(size_align, NonNull::new_unchecked(ptr)) };
}

/// Kernel unit tests for the Rust btree on the global slab allocator.
#[cfg(ktest)]
#[unittest::suite(name = "btree_rust")]
mod tests {
    use crate::btree::{
        Allocator, DEFAULT_NODE_SIZE, GlobalSlabAllocator, InsertError, NoopObserver,
    };
    use core::cell::Cell;
    use core::ptr::NonNull;
    use kalloc::prelude::*;
    use unittest::{assert_eq, assert_true, expect_true, unwrap_some};

    /// The global slab allocator, wrapped to count outstanding node blocks for a single test.
    struct CountingAllocator<'a>(&'a Cell<usize>);

    // SAFETY: Every call is forwarded unchanged to `GlobalSlabAllocator`, which upholds the
    // contract; this wrapper only verifies alignment and counts outstanding blocks.
    unsafe impl Allocator for CountingAllocator<'_> {
        const MAX_NODE_SIZE: usize = GlobalSlabAllocator::MAX_NODE_SIZE;

        fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
            let block = GlobalSlabAllocator.allocate(size)?;
            assert!(
                block.addr().get().is_multiple_of(size),
                "slab block {block:p} is not {size}-byte aligned",
            );
            self.0.set(self.0.get() + 1);
            Some(block)
        }

        /// # Safety
        /// `ptr` must be a live block returned by `allocate(size)` on this allocator for exactly
        /// `size` bytes, and must not have been deallocated already.
        unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
            self.0.set(self.0.get().checked_sub(1).expect("more deallocations than allocations"));
            // SAFETY: The caller guarantees `ptr` is a live block allocated by
            // `GlobalSlabAllocator` for `size` bytes and not yet freed.
            unsafe { GlobalSlabAllocator.deallocate(size, ptr) }
        }
    }

    /// The tree under test: `u64` keys on the (counted) global slab allocator. Internal validation
    /// is off, as in production, so an inconsistent tree makes `debug_validate_tree` return false
    /// rather than panic; the host tests cover the validating configuration.
    type TestTree<'a, V = u64, const NODE_SIZE: usize = DEFAULT_NODE_SIZE> =
        crate::btree::BTree<u64, V, NoopObserver, CountingAllocator<'a>, NODE_SIZE, false>;

    /// Enough keys for a tree several levels deep.
    const NUM_KEYS: u64 = 4096;

    /// `debug_validate_tree` walks the whole tree, so the loops below call it once every this many
    /// operations.
    const VALIDATE_INTERVAL: u64 = 256;

    /// Odd, hence coprime with `NUM_KEYS`, so `(i * STRIDE) % NUM_KEYS` visits every key once in a
    /// scattered order that exercises splits and merges away from the tree's ends.
    const STRIDE: u64 = 2731;

    /// The `i`th key of the scattered visiting order.
    fn scattered(i: u64) -> u64 {
        (i * STRIDE) % NUM_KEYS
    }

    /// Inserts keys in ascending order, finds them all, then removes them in scattered order.
    #[test]
    fn insert_find_remove() {
        let outstanding = Cell::new(0);
        let mut tree: TestTree<'_> = TestTree::new(CountingAllocator(&outstanding));
        assert_true!(tree.is_empty());
        assert_true!(tree.debug_validate_tree());

        // Ascending inserts take the tail-insertion fast path.
        for key in 0..NUM_KEYS {
            assert_true!(tree.insert(key, key * 2).is_ok());
        }
        assert_true!(!tree.is_empty());
        assert_true!(tree.debug_validate_tree());

        for key in 0..NUM_KEYS {
            assert_true!(tree.find(&key).is_valid());
            let value = unwrap_some!(tree.get(&key));
            assert_eq!(key * 2, *value);
        }
        assert_true!(!tree.contains_key(&NUM_KEYS));
        assert_true!(!tree.find(&NUM_KEYS).is_valid());

        // Iteration yields every pair in key order.
        let mut expected_key = 0;
        for (key, value) in tree.iter() {
            assert_eq!(expected_key, key);
            assert_eq!(key * 2, *value);
            expected_key += 1;
        }
        assert_eq!(NUM_KEYS, expected_key);

        for i in 0..NUM_KEYS {
            let key = scattered(i);
            let (removed_key, removed_value) = unwrap_some!(tree.remove(&key));
            assert_eq!(key, removed_key);
            assert_eq!(key * 2, removed_value);
            assert_true!(tree.remove(&key).is_none());
            if i % VALIDATE_INTERVAL == 0 {
                expect_true!(tree.debug_validate_tree());
            }
        }
        assert_true!(tree.debug_validate_tree());
        assert_true!(tree.is_empty());
        assert_true!(!tree.find(&0).is_valid());
        drop(tree);
        assert_eq!(0, outstanding.get());
    }

    /// Inserts keys in scattered order, rejects duplicates, then removes keys in ascending order.
    #[test]
    fn scattered_insert_ascending_remove() {
        let outstanding = Cell::new(0);
        let mut tree: TestTree<'_> = TestTree::new(CountingAllocator(&outstanding));

        for i in 0..NUM_KEYS {
            let key = scattered(i);
            assert_true!(tree.insert(key, !key).is_ok());
            if i % VALIDATE_INTERVAL == 0 {
                expect_true!(tree.debug_validate_tree());
            }
        }
        assert_true!(tree.debug_validate_tree());

        // A duplicate key is rejected in place, handing the value back and leaving the tree alone.
        match tree.insert(NUM_KEYS / 2, 0xdead) {
            Err(InsertError::DuplicateKey(value)) => {
                assert_eq!(0xdead, value);
            }
            _ => {
                assert_true!(false, "duplicate key must be rejected");
            }
        }
        assert_true!(tree.debug_validate_tree());
        assert_eq!(!(NUM_KEYS / 2), *unwrap_some!(tree.get(&(NUM_KEYS / 2))));
        assert_eq!(NUM_KEYS as usize, tree.iter().count());

        // Ascending removes take the head-erase fast path.
        for key in 0..NUM_KEYS {
            let (removed_key, removed_value) = unwrap_some!(tree.remove(&key));
            assert_eq!(key, removed_key);
            assert_eq!(!key, removed_value);
            if key % VALIDATE_INTERVAL == 0 {
                expect_true!(tree.debug_validate_tree());
            }
        }
        assert_true!(tree.debug_validate_tree());
        assert_true!(tree.is_empty());
        drop(tree);
        assert_eq!(0, outstanding.get());
    }

    /// Clearing a populated tree releases every node block back to the allocator.
    #[test]
    fn clear_releases_nodes() {
        let outstanding = Cell::new(0);
        let mut tree: TestTree<'_> = TestTree::new(CountingAllocator(&outstanding));
        for key in 0..NUM_KEYS {
            assert_true!(tree.insert(key, key).is_ok());
        }
        assert_true!(tree.debug_validate_tree());

        let utilization = tree.calculate_utilization_slow();
        assert_eq!(NUM_KEYS as usize, utilization.stored_values);
        assert_true!(utilization.root_size_bytes > 0);
        assert_true!(utilization.num_non_root_nodes > 0);
        assert_eq!(1 + utilization.num_non_root_nodes as usize, outstanding.get());

        tree.clear();
        assert_true!(tree.is_empty());
        assert_true!(tree.debug_validate_tree());

        let utilization = tree.calculate_utilization_slow();
        assert_eq!(0, utilization.stored_values);
        assert_eq!(0, utilization.root_size_bytes);
        assert_eq!(0, utilization.num_non_root_nodes);
        assert_eq!(0, utilization.nodes_in_bytes());
        assert_eq!(0, outstanding.get());

        // A cleared tree is fully usable again.
        assert_true!(tree.insert(1, 1).is_ok());
        assert_true!(tree.debug_validate_tree());
        assert_eq!(1, tree.calculate_utilization_slow().stored_values);
        drop(tree);
        assert_eq!(0, outstanding.get());
    }

    /// Grows a 512-byte tree across all five slab size classes and removes every key.
    #[test]
    fn every_size_class() {
        let outstanding = Cell::new(0);
        let mut tree: TestTree<'_, u64, 512> = TestTree::new(CountingAllocator(&outstanding));
        // While the root is the only node, it is a leaf that doubles in size as it fills.
        let mut root_sizes = 0;
        for key in 0..NUM_KEYS {
            assert_true!(tree.insert(key, !key).is_ok());
            if outstanding.get() == 1 {
                root_sizes |= tree.calculate_utilization_slow().root_size_bytes;
            }
        }
        assert_eq!(32 | 64 | 128 | 256 | 512, root_sizes);
        assert_true!(tree.debug_validate_tree());
        let utilization = tree.calculate_utilization_slow();
        assert_eq!(NUM_KEYS as usize, utilization.stored_values);
        assert_eq!(1 + utilization.num_non_root_nodes as usize, outstanding.get());
        for key in 0..NUM_KEYS {
            assert_eq!(!key, *unwrap_some!(tree.get(&key)));
        }
        for i in 0..NUM_KEYS {
            let key = scattered(i);
            let (removed_key, removed_value) = unwrap_some!(tree.remove(&key));
            assert_eq!(key, removed_key);
            assert_eq!(!key, removed_value);
            if i % VALIDATE_INTERVAL == 0 {
                expect_true!(tree.debug_validate_tree());
            }
        }
        assert_true!(tree.is_empty());
        drop(tree);
        assert_eq!(0, outstanding.get());
    }

    /// A value whose drop is counted. Boxed, each tree item owns a heap allocation, so a leaked or
    /// double-dropped value would show up as a miscount (or a heap fault).
    struct Tracked<'a>(u64, &'a Cell<usize>);

    impl Drop for Tracked<'_> {
        fn drop(&mut self) {
            self.1.set(self.1.get() + 1);
        }
    }

    /// Owned heap values are dropped exactly once: on remove, replace, duplicate, clear and drop.
    #[test]
    fn owned_values() {
        let outstanding = Cell::new(0);
        let drops = Cell::new(0);
        let mut tree: TestTree<'_, kalloc::Box<Tracked<'_>>> =
            TestTree::new(CountingAllocator(&outstanding));

        for i in 0..NUM_KEYS {
            let key = scattered(i);
            let value = unwrap_some!(kalloc::Box::try_new(Tracked(key, &drops)).ok());
            assert_true!(tree.insert(key, value).is_ok());
        }
        assert_true!(tree.debug_validate_tree());
        assert_eq!(0, drops.get());

        for key in 0..NUM_KEYS {
            let value = unwrap_some!(tree.get(&key));
            assert_eq!(key, value.0);
        }

        // A rejected duplicate is handed back intact and dropped by us, not by the tree.
        let duplicate = unwrap_some!(kalloc::Box::try_new(Tracked(7, &drops)).ok());
        match tree.insert(7, duplicate) {
            Err(InsertError::DuplicateKey(value)) => {
                assert_eq!(7, value.0);
            }
            _ => {
                assert_true!(false, "duplicate key must be rejected");
            }
        }
        assert_eq!(1, drops.get());

        // Replacing a value hands the old one back.
        let replacement = unwrap_some!(kalloc::Box::try_new(Tracked(500, &drops)).ok());
        {
            let mut cursor = tree.find_mut(&5);
            assert_true!(cursor.is_valid());
            let old = cursor.replace(replacement);
            assert_eq!(5, old.0);
        }
        assert_eq!(2, drops.get());
        assert_eq!(500, unwrap_some!(tree.get(&5)).0);
        assert_true!(tree.debug_validate_tree());

        // Removing returns the value, which is dropped once we let go of it.
        for key in (0..NUM_KEYS).step_by(2) {
            let (_, value) = unwrap_some!(tree.remove(&key));
            assert_eq!(key, value.0);
        }
        let half = (NUM_KEYS / 2) as usize;
        assert_eq!(2 + half, drops.get());
        assert_true!(tree.debug_validate_tree());

        // Clearing drops the remaining values.
        tree.clear();
        assert_true!(tree.is_empty());
        assert_eq!(2 + 2 * half, drops.get());

        // Dropping the tree drops whatever it still holds.
        for key in 0..16 {
            let value = unwrap_some!(kalloc::Box::try_new(Tracked(key, &drops)).ok());
            assert_true!(tree.insert(key, value).is_ok());
        }
        drop(tree);
        assert_eq!(2 + 2 * half + 16, drops.get());
        assert_eq!(0, outstanding.get());
    }

    /// Exercises the kernel's default `crate::btree` type aliases with `GlobalSlabAllocator`.
    #[test]
    fn default_kernel_type_aliases() {
        let mut tree: crate::btree::BTree<u64, u64> = crate::btree::BTree::default();
        assert_true!(tree.is_empty());
        for key in 0..32 {
            assert_true!(tree.insert(key, key * 10).is_ok());
        }
        assert_true!(tree.debug_validate_tree());

        let cursor: crate::btree::Cursor<'_, u64, u64> = tree.find(&10);
        let (key, value) = unwrap_some!(cursor.get());
        assert_eq!(10, key);
        assert_eq!(100, *value);

        {
            let mut cursor_mut: crate::btree::CursorMut<'_, u64, u64> = tree.find_mut(&10);
            assert_eq!(100, cursor_mut.replace(101));
        }

        let iter_mut: crate::btree::IterMut<'_, u64, u64> = tree.iter_mut();
        for (_, value) in iter_mut {
            *value += 1;
        }

        let iter: crate::btree::Iter<'_, u64, u64> = tree.iter();
        assert_eq!(32, iter.count());
        assert_eq!(102, *unwrap_some!(tree.get(&10)));
        assert_true!(tree.debug_validate_tree());

        // Specifying `O` explicitly still defaults `A = GlobalSlabAllocator`.
        let mut explicit_obs: crate::btree::BTree<u64, u64, NoopObserver> =
            crate::btree::BTree::default();
        assert_true!(explicit_obs.insert(1, 2).is_ok());
        assert_eq!(2, *unwrap_some!(explicit_obs.get(&1)));
    }
}
