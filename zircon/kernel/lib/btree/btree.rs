// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::c_void;
use core::ptr::NonNull;

/// Global slabs that provide btree nodes, one for each size class, shared by all btrees. These
/// back the C++ `btree::GlobalSlabAllocator`.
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
