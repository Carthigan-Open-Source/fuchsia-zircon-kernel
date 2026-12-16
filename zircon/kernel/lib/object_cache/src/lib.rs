// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Page-sized slab object cache allocator backed by the PMM.
//!
//! `ObjectCache` retains freed slabs up to a configurable reserve limit to reduce contention on
//! the PMM. Both single-cache (`Single`) and per-CPU cache (`PerCpu`) modes are supported.
//!
//! # Lifetime Contract
//!
//! Every object allocated from an `ObjectCache` must be destroyed, and the completion of its
//! deallocation (`UniquePtr::drop`, including any triggered slab release) must happen-before the
//! `ObjectCache` (or any enclosing value) begins dropping. In addition, after the first slab is
//! allocated, no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value may be created
//! while any slab allocated from it remains alive (including retained empty slabs, slabs with live
//! objects, or slabs with in-flight allocations or deallocations) until all allocations and
//! deallocations have completed and the cache (or an enclosing value whose remaining teardown does
//! not access it) begins dropping. Orphan slabs are not supported.

use crate::arch_rs::{CpuAlignMarker, MAX_CACHE_LINE, curr_cpu_num};
use crate::counters::define_kcounter;
use crate::kernel::percpu::PerCpu as KernelPerCpu;
use crate::kernel::spin_tracing::SCHEDULER_LOCK_SPIN_TRACING_ENABLED;
use crate::kernel::thread::current_memory_allocation_state_is_enabled;
use crate::kernel::types::VAddr;
use crate::ksync_kernel::{NoIrqSavePolicy, TrackedMutex, TrackedSpinlock};
use crate::vm::page_state::VmPageState;
use crate::vm::page_state::bindings::vm_page_state;
use crate::vm::{physmap, pmm};
use core::convert::Infallible;
use core::mem::{ManuallyDrop, MaybeUninit, align_of, offset_of, size_of};
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::ptr::NonNull;
#[cfg(ktest)]
use core::sync::atomic::{AtomicI32, Ordering};
use fbl::{
    Canary, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount,
    ManagedPtr, MutPtr, PtrTraits, Recyclable, RefCounted, RefPtr, magic,
};
use kalloc::Box;
use ksync::{KCell, KMutex};
use pin_init::{Init, PinInit, pin_data, pin_init, pinned_drop};
use return_abi::Status64;
use zx_status::Status;

const TRACE_LEVEL: i32 = 0;
const BASIC: i32 = 1;
const DETAIL: i32 = 2;

const SLAB_SIZE: usize = page::SIZE;

define_kcounter!(CACHE_OBJECT_ALLOCATED, "cache.object.allocated", Sum);
define_kcounter!(CACHE_SLAB_ALLOCATED, "cache.slab.allocated", Sum);
define_kcounter!(CACHE_OBJECT_FREED, "cache.object.freed", Sum);
define_kcounter!(CACHE_SLAB_FREED, "cache.slab.freed", Sum);

/// Test-only slab allocation/free counters shared across caches within a single test.
///
/// All operations use `Ordering::Relaxed`: these are pure diagnostic counters guarding no
/// non-atomic data, and callers synchronize externally before resetting or reading them (kernel
/// unit tests run sequentially and synchronize with any spawned worker threads before reading
/// counters).
#[cfg(ktest)]
struct SlabCounters {
    allocated: AtomicI32,
    freed: AtomicI32,
}

#[cfg(ktest)]
impl SlabCounters {
    const fn new() -> Self {
        Self { allocated: AtomicI32::new(0), freed: AtomicI32::new(0) }
    }

    fn reset(&self) {
        self.allocated.store(0, Ordering::Relaxed);
        self.freed.store(0, Ordering::Relaxed);
    }

    fn allocated(&self) -> i32 {
        self.allocated.load(Ordering::Relaxed)
    }

    fn freed(&self) -> i32 {
        self.freed.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy)]
struct SlabCounterSlot {
    #[cfg(ktest)]
    counters: Option<&'static SlabCounters>,
}

impl SlabCounterSlot {
    const fn none() -> Self {
        Self {
            #[cfg(ktest)]
            counters: None,
        }
    }

    #[cfg(ktest)]
    const fn some(counters: &'static SlabCounters) -> Self {
        Self { counters: Some(counters) }
    }

    #[inline]
    fn record_alloc(self) {
        #[cfg(ktest)]
        if let Some(counters) = self.counters {
            counters.allocated.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    fn record_free(self) {
        #[cfg(ktest)]
        if let Some(counters) = self.counters {
            counters.freed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Allocates a page-sized slab from the PMM.
///
/// # Safety-usable invariant
///
/// On `Ok(ptr)`, `ptr` is aligned to `SLAB_SIZE`, points to a single non-wrapping `SLAB_SIZE`-byte
/// physmap-mapped page valid for reads and writes, and grants exclusive ownership of that backing
/// allocation (and conceptual ownership of its `VmPage`). The underlying page is allocated,
/// non-loaned, not in any page queue, in `VmPageState::SLAB`, and maps back to its `VmPagePtr` via
/// [`physmap::physmap_to_paddr`] followed by [`pmm::paddr_to_vm_page`].
fn allocate_slab_page() -> Result<NonNull<u8>, Status> {
    let (vm_page, paddr) = pmm::alloc_page(pmm::ALLOC_FLAG_ANY)?;
    // SAFETY: `vm_page` was just allocated from the PMM, granting conceptual ownership of the page
    // (not in any page list or page queue).
    unsafe {
        vm_page.set_state(VmPageState(vm_page_state::SLAB));
    }
    let ptr = physmap::paddr_to_physmap_mut::<u8>(paddr);
    Ok(NonNull::new(ptr).expect("physmap slab address is non-null"))
}

/// Releases a slab previously returned by [`allocate_slab_page`].
///
/// # Safety
///
/// - `slab` must be the base address returned by a previous, unconsumed call to
///   [`allocate_slab_page`] (not already released), and the caller must transfer exclusive
///   ownership of the backing slab allocation (and conceptual ownership of its `VmPage`).
/// - The underlying page must remain a valid, allocated, non-loaned (`!page.is_loaned()`) PMM page
///   in `VmPageState::SLAB` that is not in any page queue.
/// - No live references may remain, and no concurrent or subsequent accesses to the slab memory
///   may occur after this call.
unsafe fn release_slab_page(slab: NonNull<u8>) {
    let paddr = physmap::physmap_to_paddr(VAddr(slab.addr().get()));
    let page = pmm::paddr_to_vm_page(paddr).expect("slab maps to valid vm_page");
    debug_assert_eq!(page.state(), VmPageState(vm_page_state::SLAB));
    // SAFETY: By the `# Safety` contract and `allocate_slab_page`'s safety-usable invariant,
    // `page` is the valid, allocated, non-loaned, unqueued, not-yet-freed PMM page backing `slab`,
    // and this call transfers exclusive ownership with no remaining or subsequent accesses.
    unsafe {
        pmm::free_page(page);
    }
}

/// Mode marker for a single shared `ObjectCache`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Single;

/// Mode marker for a per-CPU `ObjectCache`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PerCpu;

mod sealed {
    pub trait Sealed<T> {}
}

/// Trait mapping cache mode markers (`Single`, `PerCpu`) to their internal representation.
pub trait CacheMode<T>: sealed::Sealed<T> {
    /// Internal cache storage type for this mode.
    type Inner;
}

impl<T> sealed::Sealed<T> for Single {}
impl<T> CacheMode<T> for Single {
    type Inner = SingleCache<T>;
}

impl<T> sealed::Sealed<T> for PerCpu {}
impl<T> CacheMode<T> for PerCpu {
    type Inner = PerCpuCache<T>;
}

/// Owned smart pointer to an object allocated from an `ObjectCache<T, _>`.
///
/// Dropping `UniquePtr<T>` drops `T` in place and returns its slab slot to the slab it was
/// allocated from.
#[repr(transparent)]
pub struct UniquePtr<T> {
    ptr: NonNull<T>,
}

// SAFETY: `UniquePtr` uniquely owns `T`. When `T: Send`, moving `UniquePtr` and dropping `T` on
// another thread is sound, and `SingleCache::<T>::delete_raw` is safe cross-thread because
// `Slab<T>` and `SingleCache<T>` are `Send + Sync` for `T: Send`, `CACHE_*` uses per-CPU counter
// slots with relaxed atomic accesses, `SlabCounters` (under `#[cfg(ktest)]`) is atomic, and
// `pmm::free_page` is thread-safe.
unsafe impl<T: Send> Send for UniquePtr<T> {}
// SAFETY: `UniquePtr` only hands out `&T` from `&self`, so it is `Sync` when `T: Sync`.
unsafe impl<T: Sync> Sync for UniquePtr<T> {}

impl<T> UniquePtr<T> {
    /// Returns a const raw pointer to the managed object.
    #[inline]
    pub fn as_ptr(this: &Self) -> *const T {
        this.ptr.as_ptr()
    }

    /// Returns a mutable raw pointer to the managed object.
    #[inline]
    pub fn as_mut_ptr(this: &mut Self) -> *mut T {
        this.ptr.as_ptr()
    }

    /// Consumes the `UniquePtr`, returning the raw pointer without destroying the object.
    #[inline]
    pub fn into_raw(this: Self) -> *mut T {
        let ptr = this.ptr.as_ptr();
        core::mem::forget(this);
        ptr
    }

    /// Reconstructs a `UniquePtr` from a raw pointer previously returned by `into_raw`.
    ///
    /// # Safety
    ///
    /// - `ptr` must have been returned by a previous, unconsumed call to [`UniquePtr::into_raw`]
    ///   for an object allocated from an `ObjectCache<T, _>`, preserving full `Entry<T>`
    ///   read/write provenance (including when `size_of::<T>() < size_of::<Entry<T>>()`).
    /// - `ptr` must be non-null, properly aligned for `T`, and point to a valid, initialized `T`.
    /// - The caller must transfer unique ownership of the object, with no other live references or
    ///   accesses to `ptr` until the returned `UniquePtr` is consumed or dropped.
    /// - The owning `ObjectCache` (and any enclosing value) must remain alive and must not begin
    ///   dropping (including from within `T::drop`), and no `&mut` or `Pin<&mut>` borrow of the
    ///   cache or an enclosing value may have been created since the backing slab was allocated
    ///   while any slab remains alive (including retained empty slabs) nor be created until
    ///   dropping the returned `UniquePtr` completes (or it is passed back to `into_raw` or
    ///   leaked), with that completion happening-before the cache (or any enclosing value) begins
    ///   dropping.
    /// - If `T` is not `Send`, this must be called on the thread that owns/allocated the object,
    ///   with no concurrent accesses to the backing slab or cache from other threads.
    #[inline]
    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        // SAFETY: Caller guarantees `ptr` is non-null and valid.
        Self { ptr: unsafe { NonNull::new_unchecked(ptr) } }
    }
}

impl<T> Deref for UniquePtr<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `self.ptr` points to a live, initialized `T` owned by `self`.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T> DerefMut for UniquePtr<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `self` has exclusive ownership of `self.ptr`.
        unsafe { self.ptr.as_mut() }
    }
}

impl<T> Drop for UniquePtr<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is non-null, properly aligned for `T`, valid for reads and writes,
        // and points to a uniquely owned, initialized `T` (from `allocate_init` or
        // `UniquePtr::from_raw`), with no other live references or accesses during or after drop.
        unsafe {
            core::ptr::drop_in_place(self.ptr.as_ptr());
        }
        // SAFETY: `self.ptr` is the start of an entry slot with full `Entry<T>` write provenance
        // allocated from a live `Slab<T>` (whose per-object refcount stays held until `delete_raw`
        // reclaims it), `T` was just dropped in place above, `self` holds exclusive ownership of
        // this unlinked slot with no accesses after `drop`, and if `T` is not `Send`,
        // `UniquePtr`'s `T: Send` bound plus `UniquePtr::from_raw`'s owning-thread contract keeps
        // `drop` on the owning thread with no concurrent slab or cache access. By the
        // `ObjectCache` constructor contract (and `UniquePtr::from_raw`), the owning
        // `SingleCache<T>` (private and `!Unpin` inside `ObjectCache`, which exposes no `&mut`
        // methods) and any enclosing value stay alive and do not begin dropping until `delete_raw`
        // returns, with no intervening or concurrent `&mut` or `Pin<&mut>` borrow of the cache or
        // an enclosing value while any slab remained alive since the backing slab was created
        // (including retained empty slabs), so `SlabControl::object_cache`'s shared-read
        // provenance remains valid; and `delete_raw`'s return happens-before the cache (or any
        // enclosing value) begins dropping.
        unsafe {
            SingleCache::<T>::delete_raw(self.ptr);
        }
    }
}

// SAFETY: `UniquePtr<T>` uniquely owns `T` and round-trips losslessly through `into_raw` and
// `from_raw`.
unsafe impl<T> PtrTraits for UniquePtr<T> {
    type Target = T;
    const IS_MANAGED: bool = true;

    #[inline]
    fn into_raw(self) -> *mut T {
        Self::into_raw(self)
    }

    /// # Safety
    ///
    /// `raw` must have been returned by a previous, unconsumed call to [`UniquePtr::into_raw`],
    /// and the caller must satisfy all preconditions of [`UniquePtr::from_raw`] (including full
    /// `Entry<T>` provenance, unique ownership with no aliasing accesses, owning-thread
    /// confinement when `!T: Send`, and ensuring the owning `ObjectCache` and any enclosing value
    /// stay alive and do not begin dropping, with no intervening or concurrent `&mut` or
    /// `Pin<&mut>` borrow while any slab remains alive, including retained empty slabs, until
    /// dropping the returned `UniquePtr` completes or it is passed back to `into_raw` or leaked,
    /// happening-before the cache or any enclosing value begins dropping).
    #[inline]
    unsafe fn from_raw(raw: *mut T) -> Self {
        // SAFETY: Caller guarantees all preconditions of `UniquePtr::from_raw`, including that
        // `raw` came from an unconsumed `UniquePtr::into_raw` call and that the owning
        // `ObjectCache` (and any enclosing value) stays alive with no invalidating `&mut` or
        // `Pin<&mut>` borrow while its slabs remain alive.
        unsafe { Self::from_raw(raw) }
    }

    #[inline]
    fn get_ref(&self) -> &T {
        self
    }
}

// SAFETY: `UniquePtr<T>` manages the lifetime of `T` and drops it when dropped.
unsafe impl<T> ManagedPtr for UniquePtr<T> {}

// SAFETY: `UniquePtr<T>` holds exclusive ownership of `T`.
unsafe impl<T> MutPtr for UniquePtr<T> {}

/// An entry in the [`Slab`] object array. Exists either as a singly-linked node in the
/// slab free list or as an allocated instance of `T`.
#[repr(C)]
union Entry<T> {
    next: Option<NonNull<Entry<T>>>,
    object: ManuallyDrop<MaybeUninit<T>>,
}

impl<T> Entry<T> {
    /// Converts this entry from a free-list slot to an initialized object of `T` using `init`.
    /// Called outside of internal locks to avoid unnecessary lock dependencies.
    ///
    /// # Safety
    ///
    /// `slot` must point to a valid, properly aligned, exclusively owned uninitialized slab entry
    /// writable for at least `size_of::<T>()` bytes (with no live `T`), with no aliasing
    /// references during initialization.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(ptr)`, `ptr` points to a fully initialized `T` at `slot`. On `Err(_)`, `Init::__init`
    /// guarantees no initialized `T` remains in `slot`, so the caller must not read or drop `T`
    /// and may only reclaim, deallocate, or reinitialize the slot.
    #[inline]
    unsafe fn to_object_init<E>(
        slot: NonNull<Self>,
        init: impl Init<T, E>,
    ) -> Result<NonNull<T>, E> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Entry::ToObject"
        );
        let object_ptr = slot.cast::<T>();
        // SAFETY: `object_ptr` points to valid, aligned, uninitialized storage for `T`.
        unsafe {
            init.__init(object_ptr.as_ptr())?;
        }
        Ok(object_ptr)
    }
}

/// Intrusive singly-linked LIFO free list of slab [`Entry<T>`] slots.
struct FreeList<T> {
    // Safety invariant: Either `None` (when `len == 0`) or `Some(head)` pointing to a properly
    // aligned, exclusively owned `Entry<T>` slot within the owning `Slab` whose active union
    // field is `next`, heading an acyclic chain of `len` such slots that remain valid for reads
    // and writes until the owning `Slab` is destroyed.
    head: Option<NonNull<Entry<T>>>,
    // Safety invariant: Exact number of `Entry<T>` slots linked from `head` (`len == 0` iff
    // `head.is_none()`).
    len: usize,
}

impl<T> FreeList<T> {
    #[inline]
    const fn new() -> Self {
        Self { head: None, len: 0 }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// Pushes `entry` onto the front of this free list.
    ///
    /// # Safety
    ///
    /// - `entry` must point to a properly aligned `Entry<T>` slot within the owning [`Slab`]'s
    ///   entry array that remains valid for reads and writes until the owning slab is destroyed.
    /// - The caller must transfer exclusive ownership of `entry` to this free list; `entry` must
    ///   not already be linked in this or any other list, and its `T` value must not be live.
    #[inline]
    unsafe fn push_front(&mut self, entry: NonNull<Entry<T>>) {
        // SAFETY: By `# Safety`, `entry` is properly aligned, valid for writes, exclusively owned
        // by this free list, and has no live `T`, so initializing `(*entry).next` is valid and
        // preserves the `head`/`len` safety invariants.
        unsafe {
            (&raw mut (*entry.as_ptr()).next).write(self.head);
        }
        self.head = Some(entry);
        self.len += 1;
    }

    /// Pops and returns the front entry from this free list, or `None` if empty.
    ///
    /// On `Some(entry)`, exclusive ownership of `entry` transfers back to the caller; the slot is
    /// properly aligned, valid for reads and writes within the owning slab, unlinked from this
    /// list, and has no live `T`.
    #[inline]
    fn pop_front(&mut self) -> Option<NonNull<Entry<T>>> {
        let entry = self.head?;
        // SAFETY: By `FreeList`'s `head`/`len` safety invariants, `Some(entry)` is properly
        // aligned, valid for reads, exclusively owned by this free list, and has active union
        // field `next`. Advancing `self.head` and decrementing `self.len` restores the invariants
        // and transfers exclusive ownership of `entry` to the caller.
        self.head = unsafe { (&raw const (*entry.as_ptr()).next).read() };
        self.len -= 1;
        Some(entry)
    }
}

type SlabList<T> = DoublyLinkedList<RefPtr<Slab<T>>>;

/// Slab control block. Separate from the [`Entry`] array to simplify computing the size of the
/// entry array and to avoid aliasing `&Slab` with `&mut T` entries.
#[ksync::guarded]
#[pin_data]
#[repr(C)]
struct SlabControl<T> {
    canary: Canary<{ magic(b"slab") }>,
    ref_count: RefCounted,
    #[pin]
    list_node: DoublyLinkedListNode<Slab<T>>,
    // Safety invariant: Immutable after `Slab::try_new`; non-null, properly aligned, pinned
    // pointer to the initialized owning `SingleCache<T>` with shared-read provenance (interior
    // mutability via `UnsafeCell` / `KCell` / `KMutex`). No intervening or concurrent `&mut` or
    // `Pin<&mut>` borrow of that `SingleCache<T>` (or an enclosing value) occurs while this slab
    // remains alive (including while retained empty) until `SingleCache::drop` (or an enclosing
    // value whose remaining teardown does not access the cache) begins dropping, so it remains
    // valid to read as `&SingleCache<T>` until then. (`SingleCache::drop` and `Slab::destroy` do
    // not dereference this pointer.)
    object_cache: NonNull<SingleCache<T>>,
    counters: SlabCounterSlot,
    #[mutex]
    lock: KMutex<TrackedSpinlock>,
    #[guarded_by(lock)]
    free_list: FreeList<T>,
}

/// A slab of objects in the object cache. Constructed at `base + CONTROL_OFFSET` inside a
/// page-aligned memory block of size `SLAB_SIZE`, with `ENTRIES_PER_SLAB` [`Entry<T>`] slots
/// placed at `base + 0 .. base + CONTROL_OFFSET`.
#[pin_data(PinnedDrop)]
#[repr(C)]
struct Slab<T> {
    #[pin]
    control: SlabControl<T>,
}

// SAFETY: All `SlabControl<T>` fields are thread-safe when `T: Send`: `canary`, `object_cache`,
// and `counters` are immutable after init (with `counters` referencing `AtomicI32` under
// `#[cfg(ktest)]` and zero-sized otherwise), `ref_count` is atomic, `list_node` is synchronized by
// `object_cache.lock`, `free_list` is guarded by `control.lock`, and `object_cache` points to
// `SingleCache<T>` (`Sync` for `T: Send`). Dropping the final `RefPtr<Slab<T>>` on any thread frees
// the exclusively owned empty slab via thread-safe `CACHE_SLAB_FREED`, `counters`, and
// `pmm::free_page`.
unsafe impl<T: Send> Send for Slab<T> {}
// SAFETY: Same field-level synchronization as `Send` above; `&Slab<T>` never exposes unguarded
// mutable state or live `T` values, and `object_cache` is `Sync` when `T: Send`.
unsafe impl<T: Send> Sync for Slab<T> {}

impl<T> HasRefCount for Slab<T> {
    #[inline]
    fn ref_count(&self) -> &RefCounted {
        &self.control.ref_count
    }
}

impl<T> DoublyLinkedListContainable<Slab<T>> for Slab<T> {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<Slab<T>> {
        &self.control.list_node
    }
}

// SAFETY: `Recyclable::allocate` is not overridden (returns `Err`). `Slab` instances are allocated
// via `allocate_slab_page` and initialized via `Slab::try_new`, and `recycle` delegates to
// `Slab::destroy`, which drops the `Slab` in place (using full-slab exposed provenance) and frees
// its backing page via `release_slab_page` once without double-free or use-after-free. When
// `Slab<T>: Send` (`T: Send`), `recycle` is sound to call from any thread because `Slab::drop` only
// inspects the exclusively owned `SlabControl` (no `T` is live) and `CACHE_SLAB_FREED`,
// `SlabCounters`, and `release_slab_page` (`pmm::free_page`) are all thread-safe.
unsafe impl<T> Recyclable for Slab<T> {
    /// # Safety
    ///
    /// `ptr` must be the last `RefPtr` reference to this `Slab`.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `ptr` is the last `RefPtr` reference to this `Slab`.
        unsafe { Self::destroy(ptr) };
    }
}

#[pinned_drop]
impl<T> PinnedDrop for Slab<T> {
    fn drop(self: Pin<&mut Self>) {
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_LEVEL >= DETAIL, "kernel:sched", "Slab::~Slab");
        debug_assert!(self.control.lock.raw_mutex().is_unlocked());
        let free_list = self.project().control.project().free_list.get_inner_mut();
        debug_assert!(Self::is_empty(free_list));
    }
}

impl<T> Slab<T> {
    const SLAB_ADDR_MASK: usize = SLAB_SIZE - 1;
    const SLAB_CONTROL_SIZE: usize =
        size_of::<SlabControl<T>>().next_multiple_of(align_of::<SlabControl<T>>());
    const ENTRIES_PER_SLAB: usize = (SLAB_SIZE - Self::SLAB_CONTROL_SIZE) / size_of::<Entry<T>>();
    const CONTROL_OFFSET: usize =
        (Self::ENTRIES_PER_SLAB * size_of::<Entry<T>>()).next_multiple_of(align_of::<Self>());

    const _LAYOUT_ASSERT: () = {
        assert!(SLAB_SIZE.is_power_of_two(), "Slabs must be a power of two!");
        assert!(SLAB_SIZE > Self::SLAB_CONTROL_SIZE);
        assert!(Self::ENTRIES_PER_SLAB > 0);
        assert!(align_of::<Entry<T>>() <= SLAB_SIZE);
        assert!(align_of::<Self>() <= SLAB_SIZE);
        assert!(Self::CONTROL_OFFSET + size_of::<Self>() <= SLAB_SIZE);
    };

    /// Initializes a new slab in `base` for `object_cache`.
    ///
    /// # Safety
    ///
    /// - `base` must be returned by a previous, unconsumed call to [`allocate_slab_page`] (not
    ///   already initialized or freed), aligned to `SLAB_SIZE`, and valid for reads and writes of
    ///   `SLAB_SIZE` bytes, transferring exclusive ownership and the backing page invariants
    ///   required by [`release_slab_page`] to the returned `Slab<T>`.
    /// - `object_cache` must point to a valid, properly aligned, initialized, pinned
    ///   [`SingleCache<T>`] with shared-read provenance that (along with any enclosing value) does
    ///   not begin dropping until every `Slab::allocate` and `Slab::free` (including their
    ///   `allocate_slow_locked` and `free_transition_locked` helpers) on this slab returns in a
    ///   happens-before relation. No `&mut` or `Pin<&mut>` borrow of that `SingleCache<T>` or an
    ///   enclosing value may be created while this slab remains alive (including while retained
    ///   empty with zero live objects) until all such allocations and deallocations complete and
    ///   the cache (or an enclosing value whose remaining teardown does not access it) begins
    ///   dropping, preserving `SlabControl::object_cache`'s safety invariant and provenance.
    unsafe fn try_new(
        object_cache: NonNull<SingleCache<T>>,
        counters: SlabCounterSlot,
        base: NonNull<u8>,
    ) -> RefPtr<Self> {
        let () = Self::_LAYOUT_ASSERT;
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_LEVEL >= DETAIL, "kernel:sched", "Slab::Slab");
        debug_assert!(base.addr().get() & Self::SLAB_ADDR_MASK == 0);

        // Expose the full-slab allocation provenance so `base_ptr`, `destroy`, and
        // `from_allocated_pointer` can recover provenance over the entire `[base, base +
        // SLAB_SIZE)` block from any pointer into the slab.
        let _ = base.as_ptr().expose_provenance();
        let slab_ptr =
            // SAFETY: `CONTROL_OFFSET + size_of::<Self>() <= SLAB_SIZE` is checked at compile
            // time, and `base` is aligned to `SLAB_SIZE >= align_of::<Self>()`.
            unsafe { base.as_ptr().add(Self::CONTROL_OFFSET) }.cast::<Self>();

        let mut free_list = FreeList::new();
        for i in (0..Self::ENTRIES_PER_SLAB).rev() {
            // SAFETY: `i < Self::ENTRIES_PER_SLAB`, so `entry` lies within `[base, base +
            // CONTROL_OFFSET)` and does not overlap `slab_ptr`.
            let entry = unsafe { base.cast::<Entry<T>>().add(i) };
            // SAFETY: `entry` points to a properly aligned `Entry<T>` slot within this slab's
            // entry array that remains valid for reads and writes until the slab is destroyed, and
            // it is exclusively owned, unlinked, and uninitialized.
            unsafe {
                free_list.push_front(entry);
            }
        }

        let init = pin_init!(Self {
            control <- pin_init!(SlabControl {
                canary: Canary::new(),
                ref_count: RefCounted::new(),
                list_node: DoublyLinkedListNode::new(),
                object_cache,
                counters,
                lock <- KMutex::init(),
                free_list: KCell::new(free_list),
            }),
        });
        // SAFETY: `slab_ptr` points to valid, aligned, uninitialized memory that stays pinned in
        // place until `Slab::destroy` drops it.
        unsafe {
            let _ = init.__pinned_init(slab_ptr);
        }

        // SAFETY: `slab_ptr` is freshly initialized and has not been adopted yet.
        unsafe { RefPtr::adopt_raw(slab_ptr) }
    }

    /// Recovers the page-aligned base pointer of the slab from a `Slab` pointer.
    #[inline]
    fn base_ptr(slab: *const Self) -> *mut u8 {
        core::ptr::with_exposed_provenance_mut::<u8>(slab.addr() & !Self::SLAB_ADDR_MASK)
    }

    /// Destructs the slab and returns its page to the PMM.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid `Slab` whose last `RefPtr` reference is being released.
    unsafe fn destroy(ptr: NonNull<Self>) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::Destroy"
        );

        let slab_ptr = core::ptr::with_exposed_provenance_mut::<Self>(ptr.addr().get());
        // SAFETY: `ptr` is non-null, so `slab_ptr` with the same address is non-null.
        let slab_nonnull = unsafe { NonNull::new_unchecked(slab_ptr) };
        // SAFETY: `slab_nonnull` is valid and uniquely owned by `destroy` when the last `RefPtr`
        // drops.
        let counters = unsafe { slab_nonnull.as_ref() }.control.counters;

        let base_raw = Self::base_ptr(slab_ptr);
        // SAFETY: By `# Safety`, `ptr` is the final `RefPtr<Slab<T>>`, whose `Release`/`Acquire`
        // refcount drop guarantees exclusive ownership and that every `control.lock` guard
        // borrowing `&Slab<T>` has ended. `slab_ptr` is properly aligned and initialized in place
        // by `Slab::try_new`, and carries full-slab read/write provenance recovered via
        // `with_exposed_provenance_mut` matching `Slab::try_new`. `*slab_ptr` is not read or
        // dropped again before `release_slab_page(base)`. `PinnedDrop` debug-asserts `is_empty()`
        // and that `control.lock` is unlocked (`TrackedSpinlock` has no `Drop` impl).
        unsafe {
            core::ptr::drop_in_place(slab_ptr);
        }
        // SAFETY: `base_raw` is the non-null aligned base of this slab.
        let base = unsafe { NonNull::new_unchecked(base_raw) };

        CACHE_SLAB_FREED.add(1);
        counters.record_free();
        // SAFETY: `base` came from an unconsumed `allocate_slab_page` call via `Slab::try_new`,
        // has not been released yet, and still backs its allocated, non-loaned, unqueued
        // `VmPageState::SLAB` page (`Slab` never loans, queues, or changes the page state). The
        // last `RefPtr<Slab>` has been released and `drop_in_place(slab_ptr)` has completed,
        // transferring exclusive ownership with no remaining references or subsequent accesses.
        unsafe {
            release_slab_page(base);
        }
    }

    #[inline]
    fn in_container(&self) -> bool {
        self.control.list_node.in_container()
    }

    #[inline]
    fn available_objects(free_list: &FreeList<T>) -> usize {
        free_list.len()
    }

    #[inline]
    fn is_empty(free_list: &FreeList<T>) -> bool {
        Self::available_objects(free_list) == Self::ENTRIES_PER_SLAB
    }

    #[inline]
    fn is_full(free_list: &FreeList<T>) -> bool {
        free_list.is_empty()
    }

    /// Returns a reference to a slab given a pointer to an entry.
    ///
    /// # Safety
    ///
    /// - `pointer` must point to the start of an allocated entry slot inside a live, adopted
    ///   `Slab<T>` with no aliasing `&mut Slab<T>` borrow.
    /// - The caller must transfer ownership of one un-reclaimed strong [`RefPtr<Self>`] reference
    ///   (as transferred out via [`RefPtr::into_raw`] by [`Slab::allocate`]).
    /// - If `T` is not `Send`, this must be called on the thread that owns/allocated the slab, with
    ///   no concurrent accesses from other threads.
    #[inline]
    unsafe fn from_allocated_pointer(pointer: NonNull<T>) -> RefPtr<Self> {
        let slab_addr = (pointer.addr().get() & !Self::SLAB_ADDR_MASK) + Self::CONTROL_OFFSET;
        let slab_ptr = core::ptr::with_exposed_provenance_mut::<Self>(slab_addr);
        // SAFETY: By `# Safety`, `pointer` lies in a live, adopted `Slab<T>` allocated via
        // `allocate_slab_page`, so `slab_ptr` is non-null, properly aligned (`SLAB_SIZE`-aligned
        // plus `CONTROL_OFFSET`), and carries full-slab read/write/deallocate provenance recovered
        // from `Slab::try_new`'s `expose_provenance()`, with no aliasing `&mut Slab<T>`. The caller
        // transfers one un-reclaimed strong reference (from `Slab::allocate`'s `RefPtr::into_raw`)
        // and confines execution to the owning thread with no concurrent accesses when `!T: Send`.
        unsafe {
            (*slab_ptr).control.canary.assert();
            RefPtr::from_raw(slab_ptr)
        }
    }

    /// Cold-path allocation when `self` is full, empty, or has only one free entry left
    /// (`avail == 0`, `avail == 1`, or `avail == ENTRIES_PER_SLAB`). Returns `None` immediately
    /// without touching `object_cache` when `free_list` is empty; otherwise moves `self` between
    /// cache lists under `object_cache.lock`.
    ///
    /// # Safety
    ///
    /// - The caller must hold a live [`RefPtr<Self>`] and `self.control.lock` (so local
    ///   interrupts are disabled), with `free_list` being `self.control.free_list`.
    /// - `was_empty` must equal `Self::is_empty(free_list)`.
    /// - The owning [`SingleCache<T>`] (and any enclosing value) must remain alive and must not
    ///   begin dropping until the call completes, with this call's return happening-before
    ///   `SingleCache::drop` (or any enclosing drop).
    /// - No `&mut` or `Pin<&mut>` borrow of the owning [`SingleCache<T>`] or an enclosing value
    ///   may have been created since this slab was constructed in [`Slab::try_new`] while this
    ///   slab remained alive (including while retained empty with zero live objects), nor be
    ///   created concurrently during this call, so `self.control.object_cache`'s provenance
    ///   remains valid.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Some(entry)`, satisfies the same entry postconditions as [`Slab::allocate`], leaving
    /// `self`'s reference count unchanged (the caller retains or transfers its [`RefPtr<Self>`]).
    #[cold]
    #[inline(never)]
    unsafe fn allocate_slow_locked(
        &self,
        free_list: &mut FreeList<T>,
        was_empty: bool,
    ) -> Option<NonNull<Entry<T>>> {
        // Retry on another slab if another thread allocated the last object between releasing
        // `object_cache.lock` in `get_slab` and acquiring `self.control.lock` in `Slab::allocate`.
        // Handling this here (before touching `object_cache`) keeps `Slab::allocate`'s locked
        // block to a single unlock path without splitting `GuardSlot` drop glue in debug builds.
        if Self::available_objects(free_list) == 0 {
            return None;
        }
        // SAFETY: By `SlabControl::object_cache`'s safety invariant and `# Safety`,
        // `self.control.object_cache` is non-null, properly aligned, initialized, and pinned with
        // shared-read provenance. All mutable fields use interior mutability (`KCell`'s
        // `UnsafeCell` and the `UnsafeCell`/atomics inside `TrackedSpinlock`/`TrackedMutex`,
        // wrapped transparently by `KMutex`), while the remaining fields (`reserve_slabs`,
        // `canary`, `counters`, and lockdep class metadata) stay immutable until
        // `SingleCache::drop`. No intervening (since `Slab::try_new`) or concurrent `&mut` or
        // `Pin<&mut>` borrow of the cache or an enclosing value, nor concurrent
        // `SingleCache::drop`, occurs before this call returns.
        let object_cache = unsafe { self.control.object_cache.as_ref() };
        object_cache.canary.assert();
        let entry = {
            // `self.control.lock` (`TrackedSpinlock`) already disabled local interrupts.
            ksync::lock!(let mut cache_guard = object_cache.lock_lock_policy::<NoIrqSavePolicy>());

            // Retry on another slab if another thread removed this slab from the object cache
            // between releasing `object_cache.lock` in `get_slab` and acquiring
            // `self.control.lock` in `Slab::allocate`. Technically, this slab could be re-added to
            // the cache, however, there is a good chance that another partial slab exists that
            // would reduce fragmentation.
            if !self.in_container() {
                core::hint::cold_path();
                None
            } else {
                let entry = free_list.pop_front().expect("free_list not empty");
                let is_full = Self::is_full(free_list);
                debug_assert!(was_empty || is_full);

                let mut cache_fields = cache_guard.as_mut().fields_mut();
                let erased = if was_empty {
                    // SAFETY: `object_cache` is `self`'s owning `SingleCache<T>`, holding both
                    // `self.control.lock` and `object_cache.lock` prevents concurrent removal or
                    // list transitions, `self.in_container()` is true, and `was_empty` (by
                    // `# Safety`) means `self` was empty before `pop_front`, so it is linked in
                    // `cache_fields.empty_list`.
                    unsafe { cache_fields.empty_list.as_mut().erase(self) }
                } else {
                    // SAFETY: `object_cache` is `self`'s owning `SingleCache<T>`, holding both
                    // `self.control.lock` and `object_cache.lock` prevents concurrent removal or
                    // list transitions, `self.in_container()` is true, `pop_front` succeeded above
                    // (so `self` was not full), and `!was_empty` (by `# Safety`) means `self` was
                    // not empty, so it is linked in `cache_fields.partial_list`.
                    unsafe { cache_fields.partial_list.as_mut().erase(self) }
                }
                .expect("slab in source list");

                if is_full {
                    cache_fields.full_list.as_mut().push_front(erased);
                } else {
                    cache_fields.partial_list.as_mut().push_front(erased);
                }

                Some(entry)
            }
        }?;

        CACHE_OBJECT_ALLOCATED.add(1);
        Some(entry)
    }

    /// Allocates an entry from `slab` and moves it to the appropriate list in the cache when
    /// transitioning out of empty or into full.
    ///
    /// # Safety
    ///
    /// - The owning [`SingleCache<T>`] (and any enclosing value) must remain alive and must not
    ///   begin dropping until the call completes, with this call's return happening-before
    ///   `SingleCache::drop` (or any enclosing drop).
    /// - No `&mut` or `Pin<&mut>` borrow of the owning [`SingleCache<T>`] or an enclosing value
    ///   may have been created since `slab` was constructed in [`Slab::try_new`] while `slab`
    ///   remained alive (including while retained empty with zero live objects), nor be created
    ///   concurrently during this call, so `SlabControl::object_cache`'s provenance remains valid.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Some(entry)`, `entry` is properly aligned for `Entry<T>` (and thus `T`), valid for reads
    /// and writes over `Entry<T>` with provenance derived from the slab allocation base addressing
    /// a slot in `[base, base + CONTROL_OFFSET)` (disjoint from `SlabControl`), exclusively owned,
    /// unlinked from the free list, and uninitialized (no live `T`). Additionally, this call
    /// transfers `slab`'s strong reference via [`RefPtr::into_raw`], keeping the slab and `entry`
    /// alive until that reference is reclaimed via [`Slab::from_allocated_pointer`]. On `None`,
    /// `slab` is dropped outside internal locks.
    unsafe fn allocate(slab: RefPtr<Self>) -> Option<NonNull<Entry<T>>> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::Allocate"
        );

        let entry = {
            ksync::lock!(let mut slab_guard = slab.control.lock_lock());

            let free_list = slab_guard.as_mut().fields_mut().free_list;
            let avail = Self::available_objects(free_list);
            // Fast path: strictly partial before and after popping (`1 < avail < ENTRIES_PER_SLAB`
            // holds). Only empty slabs (`avail == ENTRIES_PER_SLAB`) are removed from the cache,
            // so `slab` is guaranteed to remain in `partial_list` without touching
            // `object_cache.lock`.
            if avail > 1 && avail < Self::ENTRIES_PER_SLAB {
                let entry = free_list.pop_front();
                debug_assert!(entry.is_some());
                // SAFETY: `avail > 1`, so by `FreeList`'s `head`/`len` safety invariant
                // (`len == 0` iff `head.is_none()`), `pop_front` returned `Some`.
                let entry = unsafe { entry.unwrap_unchecked() };
                CACHE_OBJECT_ALLOCATED.add(1);
                Some(entry)
            } else {
                core::hint::cold_path();
                // Passing `was_empty` keeps `allocate_slow_locked` independent of
                // `ENTRIES_PER_SLAB` so instantiations fold via ICF.
                let was_empty = avail == Self::ENTRIES_PER_SLAB;
                // SAFETY: `slab` is a live `RefPtr<Self>` keeping the slab alive across the call;
                // `slab_guard` holds `slab.control.lock` (local interrupts disabled); `free_list`
                // was projected from `slab_guard` (`slab.control.free_list`); `was_empty` equals
                // `Self::is_empty(free_list)`; and by `# Safety` the owning `SingleCache<T>` (and
                // any enclosing value) remains alive without any intervening (since
                // `Slab::try_new`) or concurrent `&mut` or `Pin<&mut>` borrow until
                // `Slab::allocate` returns, so this call's return happens-before
                // `SingleCache::drop` (or any enclosing drop).
                unsafe { slab.allocate_slow_locked(free_list, was_empty) }
            }
        };

        match entry {
            Some(entry) => {
                // Transfer `slab`'s strong reference to the allocated object (reclaimed by
                // `Slab::from_allocated_pointer`), avoiding an `add_ref` + `drop` atomic RMW pair.
                let _ = RefPtr::into_raw(slab);
                Some(entry)
            }
            None => {
                core::hint::cold_path();
                drop(slab);
                None
            }
        }
    }

    /// Cold-path list transition when a slab leaves `full_list` or becomes empty while
    /// `self.control.lock` is held (local interrupts already disabled).
    ///
    /// Returns a trimmed slab [`RefPtr`] to drop outside internal locks, if any.
    ///
    /// # Safety
    ///
    /// - The caller must hold a separate live [`RefPtr<Self>`] (distinct from the cache list's
    ///   [`RefPtr<Self>`]) keeping `self` alive across the call, and must drop any returned
    ///   [`RefPtr<Self>`] only after releasing `self.control.lock` while that separate handle stays
    ///   live (or after ending all borrows of `self`).
    /// - The caller must hold `self.control.lock` (so local interrupts are disabled and `self`
    ///   cannot race with another thread transitioning its list membership).
    /// - A freed entry must have just been pushed to `self.control.free_list` (so `self` was
    ///   non-empty and linked in `full_list` when `was_full` or `partial_list` when `!was_full`),
    ///   and `was_full`/`is_empty` must reflect `self.control.free_list` immediately before and
    ///   after that push.
    /// - The owning [`SingleCache<T>`] (and any enclosing value) must remain alive and must not
    ///   begin dropping until the call completes, with this call's return happening-before
    ///   `SingleCache::drop` (or any enclosing drop).
    /// - No `&mut` or `Pin<&mut>` borrow of the owning [`SingleCache<T>`] or an enclosing value
    ///   may have been created since this slab was constructed in [`Slab::try_new`] while this
    ///   slab remained alive (including while retained empty with zero live objects), nor be
    ///   created concurrently during this call, so `self.control.object_cache`'s provenance
    ///   remains valid.
    #[cold]
    #[inline(never)]
    unsafe fn free_transition_locked(
        &self,
        was_full: bool,
        is_empty: bool,
    ) -> Option<RefPtr<Self>> {
        debug_assert!(was_full || is_empty);
        // SAFETY: By `SlabControl::object_cache`'s safety invariant and `# Safety`,
        // `self.control.object_cache` is non-null, properly aligned, initialized, and pinned with
        // shared-read provenance. All mutable fields use interior mutability (`KCell`'s
        // `UnsafeCell` and the `UnsafeCell`/atomics inside `TrackedSpinlock`/`TrackedMutex`,
        // wrapped transparently by `KMutex`), while the remaining fields (`reserve_slabs`,
        // `canary`, `counters`, and lockdep class metadata) stay immutable until
        // `SingleCache::drop`. No intervening (since `Slab::try_new`) or concurrent `&mut` or
        // `Pin<&mut>` borrow of the cache or an enclosing value, nor concurrent
        // `SingleCache::drop`, occurs before this call returns.
        let object_cache = unsafe { self.control.object_cache.as_ref() };
        object_cache.canary.assert();
        // `self.control.lock` (`TrackedSpinlock`) already disabled local interrupts.
        ksync::lock!(let mut cache_guard = object_cache.lock_lock_policy::<NoIrqSavePolicy>());
        let mut cache_fields = cache_guard.as_mut().fields_mut();
        let erased = if was_full {
            // SAFETY: `object_cache` is `self`'s owning `SingleCache<T>`, holding both
            // `self.control.lock` and `object_cache.lock` prevents concurrent removal or list
            // transitions, and by `# Safety` `self` was full, so it is linked in
            // `cache_fields.full_list`.
            unsafe { cache_fields.full_list.as_mut().erase(self) }
        } else {
            // SAFETY: `object_cache` is `self`'s owning `SingleCache<T>`, holding both
            // `self.control.lock` and `object_cache.lock` prevents concurrent removal or list
            // transitions, and by `# Safety` `self` was partial, so it is linked in
            // `cache_fields.partial_list`.
            unsafe { cache_fields.partial_list.as_mut().erase(self) }
        }
        .expect("slab in source list");

        if is_empty {
            if object_cache.should_trim_locked(&cache_fields) {
                let _trace = crate::ktrace::begin_scope_cond!(
                    TRACE_LEVEL >= DETAIL,
                    "kernel:sched",
                    "Slab::RemoveSlab"
                );
                *cache_fields.slab_count -= 1;
                Some(erased)
            } else {
                cache_fields.empty_list.as_mut().push_front(erased);
                None
            }
        } else {
            cache_fields.partial_list.as_mut().push_front(erased);
            None
        }
    }

    /// Returns the given entry to the free list.
    ///
    /// # Safety
    ///
    /// - The caller must hold a live [`RefPtr<Self>`] (distinct from the cache list's
    ///   [`RefPtr<Self>`]) keeping this slab alive for the duration of the call.
    /// - The owning [`SingleCache<T>`] (and any enclosing value) must remain alive and must not
    ///   begin dropping until the call completes, with this call's return happening-before
    ///   `SingleCache::drop` (or any enclosing drop).
    /// - No `&mut` or `Pin<&mut>` borrow of the owning [`SingleCache<T>`] or an enclosing value
    ///   may have been created since this slab was constructed in [`Slab::try_new`] while this
    ///   slab remained alive (including while retained empty with zero live objects), nor be
    ///   created concurrently during this call, so `SlabControl::object_cache`'s provenance
    ///   remains valid.
    /// - `entry`'s address must identify a properly aligned, exclusively owned, unlinked entry
    ///   slot within this slab's entry array whose `T` value is not live. `Slab::free` recovers
    ///   full-slab read/write provenance from exposed provenance via `Self::base_ptr(self)` rather
    ///   than from `&self`, so `entry` itself need not carry provenance beyond `T`.
    /// - Exclusive ownership of the slot transfers to this slab; the caller must hold no live
    ///   references to the slot and must not access it concurrently or after this call (including
    ///   via raw pointers).
    unsafe fn free(&self, entry: NonNull<Entry<T>>) {
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_LEVEL >= DETAIL, "kernel:sched", "Slab::Free");
        let entries_start = Self::base_ptr(self).cast::<Entry<T>>();
        // SAFETY: `ENTRIES_PER_SLAB` entries fit within the slab allocation.
        let entries_end = unsafe { entries_start.add(Self::ENTRIES_PER_SLAB) };
        // Re-derive `entry` with the full-slab exposed provenance from `entries_start` so
        // `FreeList::push_front` has write provenance over the full `Entry<T>` even when
        // `size_of::<T>() < size_of::<Entry<T>>()` and the caller's pointer was narrowed to `T`.
        let entry_ptr = entries_start.with_addr(entry.addr().get());
        debug_assert!(entry_ptr >= entries_start && entry_ptr < entries_end);
        // SAFETY: `entry_ptr` has the same non-null address as `entry`.
        let entry = unsafe { NonNull::new_unchecked(entry_ptr) };

        let trimmed_slab = {
            ksync::lock!(let mut control_guard = self.control.lock_lock());
            let free_list = control_guard.as_mut().fields_mut().free_list;
            debug_assert!(Self::available_objects(free_list) < Self::ENTRIES_PER_SLAB);
            // SAFETY: By `# Safety` and the `entries_start.with_addr` re-derivation above, `entry`
            // points to a properly aligned `Entry<T>` slot within this slab's entry array that
            // remains valid for reads and writes until this slab is destroyed; exclusive ownership
            // transfers to `free_list`, `entry` is unlinked, and its `T` value is not live.
            unsafe {
                free_list.push_front(entry);
            }
            let new_avail = Self::available_objects(free_list);
            CACHE_OBJECT_FREED.add(1);

            if new_avail > 1 && new_avail < Self::ENTRIES_PER_SLAB {
                None
            } else {
                core::hint::cold_path();
                let was_full = new_avail == 1;
                let is_empty = new_avail == Self::ENTRIES_PER_SLAB;
                // SAFETY: By `# Safety`, the caller holds a separate live `RefPtr<Self>` (distinct
                // from the cache list's `RefPtr`) that stays live across `drop(trimmed)` below (so
                // `trimmed` cannot be the last reference while `&self` is live), and keeps the
                // owning `SingleCache<T>` (and any enclosing value) alive with no intervening
                // (since `Slab::try_new`) or concurrent `&mut` or `Pin<&mut>` borrow until
                // `Slab::free` returns (so this call's return happens-before `SingleCache::drop`
                // or any enclosing drop).
                // `control_guard` holds `self.control.lock` (local interrupts disabled); `entry`
                // was just pushed to `free_list`, so `new_avail == 1` iff `free_list` was
                // previously full (by `FreeList`'s `len == 0` iff `head.is_none()` invariant) and
                // `new_avail == ENTRIES_PER_SLAB` iff it is now empty. Any returned `RefPtr<Self>`
                // is dropped below only after `control_guard` releases.
                unsafe { self.free_transition_locked(was_full, is_empty) }
            }
        };

        // Drop any trimmed slab outside `self.control.lock` and `object_cache.lock`.
        if let Some(trimmed) = trimmed_slab {
            core::hint::cold_path();
            drop(trimmed);
        }
    }
}

/// Internal implementation of `ObjectCache<T, Single>`.
// Aligned to `MAX_CACHE_LINE` with hot/warm fields first under `#[repr(C)]` so `lock` (at +0x00)
// through `canary` stay in one 64-byte cache line in release and lockdep builds (52B / 60B; 68B
// when `SCHEDULER_LOCK_SPIN_TRACING_ENABLED` grows `TrackedSpinlock` to 24B, placing `canary` at
// 64..68). A second `CpuAlignMarker` isolates cold `refill_lock` (`TrackedMutex`) and test-only
// `counters` on the following cache line, and cache-line alignment prevents cross-CPU false
// sharing in `PerCpuCache::cpu_caches` (128B stride, or 192B with spin tracing).
#[ksync::guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct SingleCache<T> {
    _align: CpuAlignMarker,
    #[mutex]
    lock: KMutex<TrackedSpinlock>,
    // Lists of slabs in the object cache:
    //
    // - `partial_list`: slabs with some allocated objects and some entries in the free list.
    // - `empty_list`: retained slabs with no allocated objects and all entries in the free list.
    // - `full_list`: slabs with all objects allocated and no entries in the free list.
    //
    // Allocation from `partial_list` is preferred over `empty_list` to reduce fragmentation.
    #[pin]
    #[guarded_by(lock)]
    partial_list: SlabList<T>,
    #[pin]
    #[guarded_by(lock)]
    empty_list: SlabList<T>,
    #[pin]
    #[guarded_by(lock)]
    full_list: SlabList<T>,
    #[guarded_by(lock)]
    slab_count: usize,
    reserve_slabs: usize,
    canary: Canary<{ magic(b"obj$") }>,
    _align_refill: CpuAlignMarker,
    /// Serializes slow-path slab allocations outside `lock` (since PMM allocation may block) so
    /// concurrent misses do not over-allocate slabs.
    #[mutex]
    refill_lock: KMutex<TrackedMutex>,
    counters: SlabCounterSlot,
}

const SINGLE_CACHE_REFILL_OFFSET: usize =
    if SCHEDULER_LOCK_SPIN_TRACING_ENABLED { 2 * MAX_CACHE_LINE } else { MAX_CACHE_LINE };

zr::static_assert!(align_of::<SingleCache<()>>() == MAX_CACHE_LINE);
zr::static_assert!(align_of::<ObjectCache<(), Single>>() == MAX_CACHE_LINE);
zr::static_assert!(offset_of!(SingleCache<()>, lock) == 0);
zr::static_assert!(
    offset_of!(SingleCache<()>, canary) + size_of::<Canary<{ magic(b"obj$") }>>()
        <= SINGLE_CACHE_REFILL_OFFSET
);
zr::static_assert!(offset_of!(SingleCache<()>, refill_lock) == SINGLE_CACHE_REFILL_OFFSET);
zr::static_assert!(size_of::<SingleCache<()>>() == SINGLE_CACHE_REFILL_OFFSET + MAX_CACHE_LINE);
zr::static_assert!(size_of::<ObjectCache<(), Single>>() == size_of::<SingleCache<()>>());

// SAFETY: All `SingleCache<T>` fields are thread-safe when `T: Send`: `_align` and `_align_refill`
// are zero-sized `CpuAlignMarker`s, `canary`, `reserve_slabs`, and `counters` are immutable after
// init (with `counters` referencing `AtomicI32` under `#[cfg(ktest)]` and zero-sized otherwise),
// `refill_lock` (`KMutex<TrackedMutex>`) is internally synchronized, `slab_count`, `partial_list`,
// `empty_list`, and `full_list` are guarded by `lock` (`KMutex<TrackedSpinlock>`), stored
// `RefPtr<Slab<T>>` entries use atomic refcounts with `Slab<T>: Send + Sync` for `T: Send`, and
// cross-thread allocation and drop use thread-safe global PMM helpers and per-CPU `CACHE_*`
// kcounters.
unsafe impl<T: Send> Send for SingleCache<T> {}
// SAFETY: Same field-level synchronization as `Send` above; `&SingleCache<T>` never exposes
// unguarded mutable state or live `T` values across threads.
unsafe impl<T: Send> Sync for SingleCache<T> {}

#[pinned_drop]
impl<T> PinnedDrop for SingleCache<T> {
    fn drop(self: Pin<&mut Self>) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "ObjectCache::~ObjectCache"
        );

        // By the `ObjectCache` constructor safety contract, no allocated objects remain live and
        // all deallocations happened-before this drop. Debug-assert the spinlock is unlocked
        // (since `TrackedSpinlock` has no `Drop` impl), assert the active lists are empty in
        // release builds too, then clear retained empty slabs.
        debug_assert!(self.lock.raw_mutex().is_unlocked());
        let mut projected = self.project();
        let full_list = projected.full_list.as_mut().get_pinned_mut();
        let mut empty_list = projected.empty_list.as_mut().get_pinned_mut();
        let partial_list = projected.partial_list.as_mut().get_pinned_mut();
        assert!(full_list.is_empty(), "ObjectCache dropped with full slabs still allocated");
        assert!(partial_list.is_empty(), "ObjectCache dropped with partial slabs still allocated");
        empty_list.as_mut().clear();
    }
}

impl<T> SingleCache<T> {
    /// # Safety
    ///
    /// The caller must ensure every object allocated from the resulting cache is destroyed, and
    /// the completion of its deallocation (`UniquePtr::drop`, including any triggered slab
    /// release) happens-before the cache (or any enclosing value) begins dropping (so no
    /// deallocation runs during an enclosing `Drop`, `PinnedDrop`, or `StackInit::drop`). In
    /// addition, after the first slab is allocated (including when `allocate_init` returns `Err`
    /// after retaining a slab), no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value
    /// may be created while any slab allocated from it remains alive (including retained empty
    /// slabs, slabs with live objects, or slabs with in-flight allocations or deallocations) until
    /// all allocations and deallocations have completed and the cache (or an enclosing value whose
    /// remaining teardown does not access it) begins dropping.
    unsafe fn new(
        reserve_slabs: usize,
        counters: SlabCounterSlot,
    ) -> impl PinInit<Self, Infallible> {
        let () = Slab::<T>::_LAYOUT_ASSERT;
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "ObjectCache::ObjectCache"
        );
        pin_init!(Self {
            _align: CpuAlignMarker,
            lock <- KMutex::init(),
            partial_list <- KCell::pin_init(SlabList::new()),
            empty_list <- KCell::pin_init(SlabList::new()),
            full_list <- KCell::pin_init(SlabList::new()),
            slab_count: KCell::new(0),
            reserve_slabs,
            canary: Canary::new(),
            _align_refill: CpuAlignMarker,
            refill_lock <- KMutex::init(),
            counters,
        })
    }

    fn allocate_init<E>(&self, init: impl Init<T, E>) -> Result<UniquePtr<T>, E>
    where
        E: From<Status>,
    {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= BASIC,
            "kernel:sched",
            "ObjectCache::Allocate"
        );
        debug_assert!(current_memory_allocation_state_is_enabled());

        loop {
            let slab = match self.get_slab() {
                Ok(slab) => slab,
                Err(status) => {
                    core::hint::cold_path();
                    return Err(E::from(Status::from(status)));
                }
            };

            // Allocation can fail if one or more allocating threads race with a thread that is
            // either filling or releasing a slab. Retry on another slab until allocation succeeds
            // or slab allocation fails due to insufficient memory.
            // SAFETY: `slab` belongs to `self`. `&self` keeps `self` (and any enclosing value)
            // alive and prevents concurrent drops or `&mut` / `Pin<&mut>` borrows until after
            // `Slab::allocate` returns. In addition, `SingleCache::new`'s safety contract
            // (forwarded from `ObjectCache::new` / `try_new`) guarantees no intervening `&mut` or
            // `Pin<&mut>` borrow of the cache or an enclosing value occurred while `slab` remained
            // alive since `Slab::try_new` (including if retained empty), so
            // `SlabControl::object_cache`'s provenance remains valid.
            if let Some(entry) = unsafe { Slab::allocate(slab) } {
                // SAFETY: By `Slab::allocate`'s safety-usable invariant, `entry` is properly
                // aligned, valid for reads and writes over `Entry<T>` (hence at least
                // `size_of::<T>()` bytes), exclusively owned, unlinked, and uninitialized (no live
                // `T`), addressing a slot disjoint from `SlabControl`, and `Slab::allocate`
                // transferred `slab`'s strong reference via `RefPtr::into_raw`. That reference
                // keeps `entry` alive and valid while we construct `T` outside internal locks,
                // until `UniquePtr::drop` or `Self::delete_raw` reclaims it via
                // `Slab::from_allocated_pointer`.
                match unsafe { Entry::to_object_init(entry, init) } {
                    Ok(object_ptr) => {
                        return Ok(UniquePtr { ptr: object_ptr });
                    }
                    Err(err) => {
                        core::hint::cold_path();
                        // SAFETY: `Slab::allocate` transferred the object's live slab reference
                        // and returned `entry` as the start of an exclusively owned, unlinked,
                        // unreturned slot with full `Entry<T>` write provenance (not accessed
                        // after this call). `Entry::to_object_init` failed, so `Init::__init`
                        // guarantees no initialized `T` remains in `entry`. `&self` keeps `self`
                        // (and any enclosing value) alive with no concurrent drop or `&mut` /
                        // `Pin<&mut>` borrow until `delete_raw` returns (happening-before any
                        // subsequent drop), and `SingleCache::new`'s safety contract guarantees no
                        // intervening `&mut` or `Pin<&mut>` borrow occurred while the backing slab
                        // remained alive since `Slab::try_new` (including if retained empty). When
                        // `T` is not `Send`, `SingleCache<T>` is `!Send` and `!Sync`, confining
                        // execution to the owning thread with no concurrent slab or cache access.
                        unsafe {
                            Self::delete_raw(entry.cast::<T>());
                        }
                        return Err(err);
                    }
                }
            } else {
                core::hint::cold_path();
            }
        }
    }

    #[cfg(ktest)]
    fn slab_count(&self) -> usize {
        ksync::lock!(let guard = self.lock_lock());
        *guard.fields().slab_count
    }

    /// Returns an uninitialized or already-destroyed entry slot to the slab it was allocated from.
    ///
    /// # Safety
    ///
    /// - `pointer` must point to the start of an entry slot allocated from a live `Slab<T>`,
    ///   carrying full `Entry<T>` write provenance, whose `T` value either has already been
    ///   dropped in place or was never initialized (after a failed `Init::__init`).
    /// - The caller must hold exclusive ownership of the slot (`pointer` must not have been
    ///   returned already or be linked in any list) and must not access `pointer` after this call.
    /// - The owning `SingleCache<T>` (and any enclosing value) must remain alive and must not
    ///   begin dropping until this call returns, with its return happening-before
    ///   `SingleCache::drop` (or any enclosing drop).
    /// - No `&mut` or `Pin<&mut>` borrow of the owning `SingleCache<T>` or an enclosing value may
    ///   have been created since the backing slab was constructed in `Slab::try_new` while that
    ///   slab remained alive (including while retained empty with zero live objects), nor be
    ///   created concurrently during this call, so `SlabControl::object_cache`'s provenance
    ///   remains valid.
    /// - If `T` is not `Send`, this call must execute on the owning thread with no concurrent
    ///   accesses to the backing slab or cache from other threads.
    unsafe fn delete_raw(pointer: NonNull<T>) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= BASIC,
            "kernel:sched",
            "ObjectCache::Release"
        );
        // SAFETY: By `# Safety`, `pointer` is the start of an un-returned entry slot inside a live,
        // adopted `Slab<T>` (shared only via `RefPtr<Slab<T>>`, so no aliasing `&mut Slab<T>`
        // exists), transferring the slot's single un-reclaimed strong `RefPtr<Slab<T>>` reference
        // from `Slab::allocate`, and runs on the owning thread with no concurrent accesses when
        // `!T: Send`.
        let slab = unsafe { Slab::<T>::from_allocated_pointer(pointer) };
        // SAFETY: `slab` is the freed object's live `RefPtr<Slab>` (distinct from any cache list's
        // `RefPtr`) keeping the slab alive for the call, and by `# Safety` the owning
        // `SingleCache<T>` (and any enclosing value) remains alive with no intervening (since
        // `Slab::try_new`) or concurrent `&mut` or `Pin<&mut>` borrow until this call completes
        // (with its return happening-before `SingleCache::drop` or any enclosing drop), and
        // `pointer`'s address identifies a properly aligned, exclusively owned, unlinked entry
        // slot within `slab` with no live `T`
        // (already dropped or never initialized). Exclusive ownership of the slot transfers to
        // `slab` with no live references or concurrent or subsequent accesses (including via raw
        // pointers), and `Slab::free` recovers full-slab provenance from exposed provenance via
        // `Slab::base_ptr` rather than from `&self`.
        unsafe {
            slab.free(pointer.cast::<Entry<T>>());
        }
        // Release the freed object's reference to the slab outside internal locks.
        drop(slab);
    }

    /// Returns a reference to the front slab in `partial_list`, falling back to `empty_list`,
    /// without allocating a new slab.
    #[inline]
    fn peek_available_slab(&self) -> Option<RefPtr<Slab<T>>> {
        ksync::lock!(let guard = self.lock_lock());
        let fields = guard.fields();
        fields.partial_list.front().or_else(|| fields.empty_list.front()).map(RefPtr::from_ref)
    }

    /// Returns a reference to a slab with at least one available entry, allocating a new slab if
    /// needed.
    ///
    /// Uses [`Status64`] instead of [`Status`] so the 2-scalar `Result` stays in registers
    /// (`ScalarPair` / `PassMode::Pair`) rather than forcing an `sret` SafeStack/stack frame in
    /// hot `allocate_init` callers.
    fn get_slab(&self) -> Result<RefPtr<Slab<T>>, Status64> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::GetSlab"
        );
        if let Some(slab) = self.peek_available_slab() {
            return Ok(slab);
        }
        core::hint::cold_path();
        self.allocate_slab()
    }

    /// Allocates a new slab outside the spinlock and adds it to `empty_list`, serialized by
    /// `refill_lock` so concurrent misses do not over-allocate slabs.
    ///
    /// Uses [`Status64`] instead of [`Status`] to avoid `sret` SafeStack/stack spills in callers
    /// (see [`Self::get_slab`]).
    #[inline(never)]
    #[cold]
    fn allocate_slab(&self) -> Result<RefPtr<Slab<T>>, Status64> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::AllocateSlab"
        );

        ksync::lock!(let _refill_guard = self.lock_refill_lock());

        // Re-check under `self.lock` in case another thread allocated a slab while we waited for
        // `refill_lock`.
        if let Some(slab) = self.peek_available_slab() {
            return Ok(slab);
        }

        let base = allocate_slab_page().map_err(Status64::from)?;
        self.counters.record_alloc();

        // SAFETY: `base` was freshly returned by `allocate_slab_page` (satisfying its alignment,
        // size, writability, and backing-page invariants), transferring exclusive ownership to the
        // new `Slab`. `NonNull::from(self)` points to a valid, properly aligned, initialized,
        // pinned `SingleCache<T>` with shared-read provenance, and by `SingleCache::new`'s safety
        // contract (forwarded from `ObjectCache::new` / `try_new`, together with `&self` in
        // `allocate_init`) every `Slab::allocate` and `Slab::free` returns in a happens-before
        // relation before `SingleCache::drop` (or any enclosing drop) begins, with no intervening
        // or concurrent `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value while this
        // slab remains alive (including while retained empty) until the cache (or an enclosing
        // value whose remaining teardown does not access it) begins dropping.
        let slab = unsafe { Slab::try_new(NonNull::from(self), self.counters, base) };
        {
            ksync::lock!(let mut guard = self.lock_lock());
            let mut fields = guard.as_mut().fields_mut();
            fields.empty_list.as_mut().push_front(slab.clone());
            *fields.slab_count += 1;
            CACHE_SLAB_ALLOCATED.add(1);
        }

        Ok(slab)
    }

    /// Predicate indicating whether the number of slabs is greater than the reserve value.
    fn should_trim_locked(&self, fields: &SingleCacheLockFieldsMut<'_, T>) -> bool {
        *fields.slab_count > self.reserve_slabs
    }
}

/// The pinned per-CPU caches of a `PerCpuCache<T>`.
type CpuCaches<T> = Pin<Box<[ObjectCache<T, Single>]>>;

/// Internal implementation of `ObjectCache<T, PerCpu>`.
pub struct PerCpuCache<T> {
    processor_count: usize,
    cpu_caches: CpuCaches<T>,
}

// SAFETY: `processor_count` is an immutable `usize`, each element of `cpu_caches` is
// `ObjectCache<T, Single>` (`Send + Sync` when `T: Send`), and dropping `cpu_caches` on another
// thread frees its backing buffer through thread-safe `kalloc::DefaultAllocator`.
unsafe impl<T: Send> Send for PerCpuCache<T> {}
// SAFETY: `processor_count` is immutable and shared access to `PerCpuCache` delegates solely to
// per-CPU `ObjectCache<T, Single>` instances, which are `Sync` when `T: Send`.
unsafe impl<T: Send> Sync for PerCpuCache<T> {}

/// A page-sized slab allocator cache for objects of type `T`.
///
/// Use `Single` (the default) for a single shared cache or `PerCpu` for per-CPU slab caches.
#[pin_data]
pub struct ObjectCache<T, M: CacheMode<T> = Single> {
    #[pin]
    inner: M::Inner,
}

impl<T, M: CacheMode<T>> ObjectCache<T, M> {
    /// Number of objects that fit in a single slab.
    pub const OBJECTS_PER_SLAB: usize = Slab::<T>::ENTRIES_PER_SLAB;
}

impl<T> ObjectCache<T, Single> {
    /// Creates an in-place initializer for a single `ObjectCache`.
    ///
    /// Reserve slabs are not immediately allocated.
    ///
    /// # Safety
    ///
    /// The caller must ensure every object allocated from the resulting cache is destroyed, and
    /// the completion of its deallocation (`UniquePtr::drop`, including any triggered slab
    /// release) happens-before the cache (or any enclosing value) begins dropping (so no
    /// deallocation runs during an enclosing `Drop`, `PinnedDrop`, or `StackInit::drop`). In
    /// addition, after the first slab is allocated (including when `allocate_init` returns `Err`
    /// after retaining a slab), no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value
    /// may be created while any slab allocated from it remains alive (including retained empty
    /// slabs, slabs with live objects, or slabs with in-flight allocations or deallocations) until
    /// all allocations and deallocations have completed and the cache (or an enclosing value whose
    /// remaining teardown does not access it) begins dropping.
    ///
    /// # Panics
    ///
    /// Violating the `# Safety` contract is undefined behavior. As a best-effort defense-in-depth
    /// check (for example, for quiescent leaks), `SingleCache::drop` asserts that `full_list` and
    /// `partial_list` are empty; this is not guaranteed to fire instead of UB if a free runs
    /// concurrently or without synchronization.
    pub unsafe fn new(reserve_slabs: usize) -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            // SAFETY: `inner` is private and stays alive until `Self` drops; forwarded from
            // `Self::new`'s `# Safety` contract.
            inner <- unsafe { SingleCache::new(reserve_slabs, SlabCounterSlot::none()) },
        })
    }

    /// Creates an in-place initializer for a single `ObjectCache` wired to test slab `counters`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::new`]: every object allocated from the resulting cache must be destroyed,
    /// and the completion of its deallocation (`UniquePtr::drop`, including any triggered slab
    /// release) must happen-before the cache (or any enclosing value) begins dropping, with no
    /// `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value after the first slab is
    /// allocated while any slab remains alive (including retained empty slabs) until all
    /// allocations and deallocations complete and the cache (or an enclosing value whose remaining
    /// teardown does not access it) begins dropping.
    #[cfg(ktest)]
    unsafe fn new_with_counters(
        reserve_slabs: usize,
        counters: &'static SlabCounters,
    ) -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            // SAFETY: `inner` is private and stays alive until `Self` drops; forwarded from
            // `Self::new_with_counters`'s `# Safety` contract.
            inner <- unsafe { SingleCache::new(reserve_slabs, SlabCounterSlot::some(counters)) },
        })
    }

    /// Allocates an instance of `T` from the cache and initializes it in place with `init` outside
    /// of internal cache locks.
    pub fn allocate_init<E>(&self, init: impl Init<T, E>) -> Result<UniquePtr<T>, E>
    where
        E: From<Status>,
    {
        self.inner.allocate_init(init)
    }

    /// Returns the total number of slabs currently held by this cache.
    #[cfg(ktest)]
    pub fn slab_count(&self) -> usize {
        self.inner.slab_count()
    }
}

impl<T> ObjectCache<T, PerCpu> {
    /// Creates a per-CPU `ObjectCache`.
    ///
    /// The `reserve_slabs` value applies to each per-CPU cache independently. Reserve slabs are
    /// not immediately allocated.
    ///
    /// # Safety
    ///
    /// The caller must ensure every object allocated from the resulting cache is destroyed, and
    /// the completion of its deallocation (`UniquePtr::drop`, including any triggered slab
    /// release) happens-before the cache (or any enclosing value) begins dropping (so no
    /// deallocation runs during an enclosing `Drop`, `PinnedDrop`, or `StackInit::drop`). In
    /// addition, after the first slab is allocated (including when `allocate_init` returns `Err`
    /// after retaining a slab), no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value
    /// may be created while any slab allocated from it remains alive (including retained empty
    /// slabs, slabs with live objects, or slabs with in-flight allocations or deallocations) until
    /// all allocations and deallocations have completed and the cache (or an enclosing value whose
    /// remaining teardown does not access it) begins dropping.
    ///
    /// # Panics
    ///
    /// Violating the `# Safety` contract is undefined behavior. As a best-effort defense-in-depth
    /// check (for example, for quiescent leaks), `SingleCache::drop` asserts that `full_list` and
    /// `partial_list` are empty; this is not guaranteed to fire instead of UB if a free runs
    /// concurrently or without synchronization.
    pub unsafe fn try_new(reserve_slabs: usize) -> Result<Self, Status> {
        // SAFETY: Forwarded from `Self::try_new`'s `# Safety` contract.
        unsafe { Self::try_new_inner(reserve_slabs, SlabCounterSlot::none()) }
    }

    /// Creates a per-CPU `ObjectCache` wired to test slab `counters`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::try_new`]: every object allocated from the resulting cache must be
    /// destroyed, and the completion of its deallocation (`UniquePtr::drop`, including any
    /// triggered slab release) must happen-before the cache (or any enclosing value) begins
    /// dropping, with no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value after the
    /// first slab is allocated while any slab remains alive (including retained empty slabs) until
    /// all allocations and deallocations complete and the cache (or an enclosing value whose
    /// remaining teardown does not access it) begins dropping.
    #[cfg(ktest)]
    unsafe fn try_new_with_counters(
        reserve_slabs: usize,
        counters: &'static SlabCounters,
    ) -> Result<Self, Status> {
        // SAFETY: Forwarded from `Self::try_new_with_counters`'s `# Safety` contract.
        unsafe { Self::try_new_inner(reserve_slabs, SlabCounterSlot::some(counters)) }
    }

    /// # Safety
    ///
    /// Same as [`Self::try_new`]: every object allocated from the resulting cache must be
    /// destroyed, and the completion of its deallocation (`UniquePtr::drop`, including any
    /// triggered slab release) must happen-before the cache (or any enclosing value) begins
    /// dropping, with no `&mut` or `Pin<&mut>` borrow of the cache or an enclosing value after the
    /// first slab is allocated while any slab remains alive (including retained empty slabs) until
    /// all allocations and deallocations complete and the cache (or an enclosing value whose
    /// remaining teardown does not access it) begins dropping.
    unsafe fn try_new_inner(
        reserve_slabs: usize,
        counters: SlabCounterSlot,
    ) -> Result<Self, Status> {
        let processor_count = KernelPerCpu::processor_count();
        let cpu_caches = Box::try_pin_init_slice(processor_count, || {
            pin_init!(ObjectCache::<T, Single> {
                // SAFETY: Each element of private `cpu_caches` stays alive until `Self` drops, and
                // `Box::try_pin_init_slice` drops partially initialized elements only before
                // `Self` is returned (before any allocation can occur). For returned caches,
                // forwarded from `Self::try_new_inner`'s `# Safety` contract.
                inner <- unsafe { SingleCache::new(reserve_slabs, counters) },
            })
        })
        .map_err(|_| Status::NO_MEMORY)?;

        Ok(Self { inner: PerCpuCache { processor_count, cpu_caches } })
    }

    /// Allocates an instance of `T` from the current CPU's slab cache and initializes it in place
    /// with `init` outside of internal cache locks.
    pub fn allocate_init<E>(&self, init: impl Init<T, E>) -> Result<UniquePtr<T>, E>
    where
        E: From<Status>,
    {
        let current_cpu = curr_cpu_num() as usize;
        debug_assert!(current_cpu < self.inner.processor_count);
        self.inner.cpu_caches[current_cpu].allocate_init(init)
    }

    /// Returns the total number of slabs currently held across all per-CPU caches.
    #[cfg(ktest)]
    fn slab_count(&self) -> usize {
        let mut count = 0;
        for i in 0..self.inner.processor_count {
            count += self.inner.cpu_caches[i].slab_count();
        }
        count
    }
}

/// object_cache tests
#[cfg(ktest)]
#[unittest::suite(name = "object_cache")]
mod tests {
    use crate::kernel::deadline::{Deadline, DurationMono, TimerSlack};
    use crate::kernel::event::Event;
    use crate::kernel::thread::{self, AutoPreemptDisabler, ThreadPtr, create as create_thread};
    use crate::kernel::types::{cpu_mask_t, cpu_num_to_mask};
    use crate::platform_rs::timer::InstantMono;
    use core::ffi::c_void;
    use core::mem::DropGuard;
    use core::sync::atomic::AtomicUsize;
    use fbl::Vector;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_true, expect_eq, expect_err, expect_gt, expect_ok, expect_true,
        unwrap_ok, unwrap_some,
    };

    static TEST_SLAB_COUNTERS: SlabCounters = SlabCounters::new();
    static TEST_OBJECT_CONSTRUCTOR_COUNT: AtomicI32 = AtomicI32::new(0);
    static TEST_OBJECT_DESTRUCTOR_COUNT: AtomicI32 = AtomicI32::new(0);

    #[repr(C)]
    struct TestObject {
        data: i32,
        _extra: [u8; 256 - size_of::<i32>()],
    }

    zr::static_assert!(size_of::<TestObject>() == 256);

    impl TestObject {
        fn new(data: i32) -> Self {
            TEST_OBJECT_CONSTRUCTOR_COUNT.fetch_add(1, Ordering::SeqCst);
            Self { data, _extra: [0; 256 - size_of::<i32>()] }
        }

        fn reset_counts() {
            TEST_OBJECT_CONSTRUCTOR_COUNT.store(0, Ordering::SeqCst);
            TEST_OBJECT_DESTRUCTOR_COUNT.store(0, Ordering::SeqCst);
        }

        fn constructor_count() -> i32 {
            TEST_OBJECT_CONSTRUCTOR_COUNT.load(Ordering::SeqCst)
        }

        fn destructor_count() -> i32 {
            TEST_OBJECT_DESTRUCTOR_COUNT.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestObject {
        fn drop(&mut self) {
            TEST_OBJECT_DESTRUCTOR_COUNT.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct AffinityGuard {
        thread: ThreadPtr,
        original_mask: cpu_mask_t,
    }

    impl AffinityGuard {
        // Stay on one CPU during the tests to verify numeric properties of a single per-CPU
        // cache. Accounting for CPU migration during the tests would make them overly complicated
        // for little value.
        fn pin_to_current_cpu() -> Self {
            // SAFETY: Tests run after threading is initialized on a live kernel thread.
            let thread = unsafe { ThreadPtr::current() };
            // SAFETY: `thread` is the live current thread.
            let original_mask = unsafe { thread.get_cpu_affinity() };
            {
                let _preempt_disable = AutoPreemptDisabler::new();
                let current_cpu = curr_cpu_num();
                // SAFETY: `thread` is the live current thread.
                unsafe {
                    thread.set_cpu_affinity(cpu_num_to_mask(current_cpu));
                }
            }
            Self { thread, original_mask }
        }
    }

    impl Drop for AffinityGuard {
        fn drop(&mut self) {
            // SAFETY: `self.thread` is the live current thread.
            unsafe {
                self.thread.set_cpu_affinity(self.original_mask);
            }
        }
    }

    trait TestCache {
        fn allocate(&self, value: TestObject) -> Result<UniquePtr<TestObject>, Status> {
            self.allocate_init(Ok(value))
        }
        fn allocate_init<E: From<Status>>(
            &self,
            init: impl Init<TestObject, E>,
        ) -> Result<UniquePtr<TestObject>, E>;
        fn slab_count(&self) -> usize;
    }

    impl TestCache for Pin<Box<[ObjectCache<TestObject, Single>]>> {
        fn allocate_init<E: From<Status>>(
            &self,
            init: impl Init<TestObject, E>,
        ) -> Result<UniquePtr<TestObject>, E> {
            self[0].allocate_init(init)
        }

        fn slab_count(&self) -> usize {
            self[0].slab_count()
        }
    }

    impl TestCache for ObjectCache<TestObject, PerCpu> {
        fn allocate_init<E: From<Status>>(
            &self,
            init: impl Init<TestObject, E>,
        ) -> Result<UniquePtr<TestObject>, E> {
            ObjectCache::<TestObject, PerCpu>::allocate_init(self, init)
        }

        fn slab_count(&self) -> usize {
            ObjectCache::<TestObject, PerCpu>::slab_count(self)
        }
    }

    trait TestCacheMode: Sized {
        type Cache: TestCache;

        /// # Safety
        ///
        /// The caller must ensure every object allocated from the returned cache is destroyed, and
        /// its deallocation completes in a happens-before relationship before the cache (or any
        /// enclosing value) begins dropping, with no `&mut` or `Pin<&mut>` borrow of the cache or
        /// an enclosing value after the first slab is allocated while any slab remains alive
        /// (including retained empty slabs) until all allocations and deallocations complete and
        /// the cache begins dropping.
        unsafe fn create_cache(retain_slabs: usize) -> Option<Self::Cache>;
    }

    impl TestCacheMode for Single {
        type Cache = Pin<Box<[ObjectCache<TestObject, Single>]>>;

        unsafe fn create_cache(retain_slabs: usize) -> Option<Self::Cache> {
            // Heap-pin in a 1-element boxed slice since a pinned `ObjectCache<_, Single>` cannot
            // be returned by value.
            Box::try_pin_init_slice(1, || {
                // SAFETY: The sole element stays alive until the returned boxed slice drops;
                // forwarded from `TestCacheMode::create_cache`'s `# Safety` contract.
                unsafe {
                    ObjectCache::<TestObject, Single>::new_with_counters(
                        retain_slabs,
                        &TEST_SLAB_COUNTERS,
                    )
                }
            })
            .ok()
        }
    }

    impl TestCacheMode for PerCpu {
        type Cache = ObjectCache<TestObject, PerCpu>;

        unsafe fn create_cache(retain_slabs: usize) -> Option<Self::Cache> {
            // SAFETY: Forwarded from `TestCacheMode::create_cache`'s `# Safety` contract.
            unsafe {
                ObjectCache::<TestObject, PerCpu>::try_new_with_counters(
                    retain_slabs,
                    &TEST_SLAB_COUNTERS,
                )
            }
            .ok()
        }
    }

    fn object_cache_tests<const RETAIN_SLABS: usize, const SLAB_COUNT: usize, M: TestCacheMode>()
    -> bool {
        (unittest::subtest!(|retain_slabs: usize, slab_count: usize| {
            TestObject::reset_counts();
            assert_eq!(0, TestObject::constructor_count());
            assert_eq!(0, TestObject::destructor_count());

            TEST_SLAB_COUNTERS.reset();
            assert_eq!(0, TEST_SLAB_COUNTERS.allocated());
            assert_eq!(0, TEST_SLAB_COUNTERS.freed());

            let objects_per_slab = ObjectCache::<TestObject>::OBJECTS_PER_SLAB;
            let object_count = objects_per_slab * slab_count;

            {
                // SAFETY: Single-threaded test. `objects` is declared immediately after
                // `object_cache`, so reverse drop order drops every allocated `UniquePtr` before
                // `object_cache` on both normal and early-return exits (if `objects.reserve`
                // fails, nothing has been allocated yet), and no `&mut` or `Pin<&mut>` borrow of
                // `object_cache` is ever taken after creation.
                let object_cache = unsafe { M::create_cache(retain_slabs) };
                assert_true!(object_cache.is_some());
                let object_cache = object_cache.unwrap();
                let mut objects = Vector::<Option<UniquePtr<TestObject>>>::new();
                assert_true!(objects.reserve(object_count).is_ok());

                // Stay on one CPU during the following tests to verify numeric properties of a
                // single per-CPU cache. Accounting for CPU migration during the tests would make
                // them overly complicated for little value.
                let _affinity = AffinityGuard::pin_to_current_cpu();

                expect_eq!(0usize, object_cache.slab_count());
                expect_eq!(0, TestObject::constructor_count());
                expect_eq!(0, TestObject::destructor_count());

                for i in 0..object_count {
                    let result = object_cache.allocate(TestObject::new(i as i32));
                    assert_true!(result.is_ok());
                    let ptr = result.unwrap();
                    expect_eq!((i + 1) as i32, TestObject::constructor_count());
                    expect_eq!(0, TestObject::destructor_count());
                    expect_eq!(i as i32, ptr.data);

                    assert_true!(objects.push_back(Some(ptr)).is_ok());
                }
                expect_eq!(slab_count, object_cache.slab_count());
                expect_eq!(slab_count as i32, TEST_SLAB_COUNTERS.allocated());
                expect_eq!(0, TEST_SLAB_COUNTERS.freed());

                // Release the first slab worth of objects.
                for i in 0..objects_per_slab {
                    objects[i] = None;
                    expect_eq!(object_count as i32, TestObject::constructor_count());
                    expect_eq!((i + 1) as i32, TestObject::destructor_count());
                }
                let expected_freed = if slab_count <= retain_slabs { 0 } else { 1 };
                expect_eq!(slab_count as i32, TEST_SLAB_COUNTERS.allocated());
                expect_eq!(expected_freed, TEST_SLAB_COUNTERS.freed());
                expect_eq!(
                    TEST_SLAB_COUNTERS.allocated() - TEST_SLAB_COUNTERS.freed(),
                    object_cache.slab_count() as i32
                );

                objects.clear();

                expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
                expect_eq!(object_count as i32, TestObject::destructor_count());
            }
            expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
            expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
        }))(RETAIN_SLABS, SLAB_COUNT)
    }

    /// object_cache_tests<0, 2, Single>
    #[test]
    fn object_cache_single_0_2() {
        assert_true!(object_cache_tests::<0, 2, Single>());
    }

    /// object_cache_tests<1, 2, Single>
    #[test]
    fn object_cache_single_1_2() {
        assert_true!(object_cache_tests::<1, 2, Single>());
    }

    /// object_cache_tests<2, 2, Single>
    #[test]
    fn object_cache_single_2_2() {
        assert_true!(object_cache_tests::<2, 2, Single>());
    }

    /// object_cache_tests<0, 2, PerCpu>
    #[test]
    fn object_cache_per_cpu_0_2() {
        assert_true!(object_cache_tests::<0, 2, PerCpu>());
    }

    /// object_cache_tests<1, 2, PerCpu>
    #[test]
    fn object_cache_per_cpu_1_2() {
        assert_true!(object_cache_tests::<1, 2, PerCpu>());
    }

    /// object_cache_tests<2, 2, PerCpu>
    #[test]
    fn object_cache_per_cpu_2_2() {
        assert_true!(object_cache_tests::<2, 2, PerCpu>());
    }

    /// Small-type ascending fresh-slab order, LIFO reuse, and full slab cleanup.
    #[test]
    fn object_cache_small_type_reuse() {
        zr::static_assert!(size_of::<Entry<u8>>() == size_of::<usize>());

        TEST_SLAB_COUNTERS.reset();
        assert_eq!(0, TEST_SLAB_COUNTERS.allocated());
        assert_eq!(0, TEST_SLAB_COUNTERS.freed());

        let objects_per_slab = ObjectCache::<u8>::OBJECTS_PER_SLAB;
        assert_true!(objects_per_slab >= 5);

        {
            // Declare `cache` before `objects` so all `UniquePtr<u8>` allocations drop before
            // `cache`, including on early return from a failed assertion.
            let cache = unwrap_ok!(
                Box::try_pin_init_slice(1, || {
                    // SAFETY: Single-threaded test. `objects` is declared after `cache`, so every
                    // allocated `UniquePtr<u8>` is destroyed and its deallocation completes before
                    // `cache` begins dropping (including on early return), and no `&mut` or
                    // `Pin<&mut>` borrow of `cache` is ever taken after creation.
                    unsafe { ObjectCache::<u8, Single>::new_with_counters(0, &TEST_SLAB_COUNTERS) }
                })
                .map_err(|_| Status::NO_MEMORY)
            );
            let mut objects = Vector::<Option<UniquePtr<u8>>>::new();
            unwrap_ok!(objects.reserve(objects_per_slab).map_err(|_| Status::NO_MEMORY));

            let mut first_addr = 0usize;
            for i in 0..objects_per_slab {
                let ptr = unwrap_ok!(cache[0].allocate_init(Ok::<_, Status>(i as u8)));
                let addr = UniquePtr::as_ptr(&ptr).addr();
                if i == 0 {
                    first_addr = addr;
                } else {
                    expect_eq!(first_addr + i * size_of::<Entry<u8>>(), addr);
                }
                expect_eq!(i as u8, *ptr);
                unwrap_ok!(objects.push_back(Some(ptr)).map_err(|_| Status::NO_MEMORY));
            }
            expect_eq!(1usize, cache[0].slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Free non-monotonic slots across the full slab so `Slab::free` chains multiple
            // `Entry::next` links, then confirm reallocation pops them in LIFO order.
            let freed_indices = [0, 2, 1, objects_per_slab - 1];
            for idx in freed_indices {
                objects[idx] = None;
            }
            expect_eq!(1usize, cache[0].slab_count());

            for (step, idx) in freed_indices.into_iter().rev().enumerate() {
                let value = 0xa0u8.wrapping_add(step as u8);
                let ptr = unwrap_ok!(cache[0].allocate_init(Ok::<_, Status>(value)));
                expect_eq!(
                    first_addr + idx * size_of::<Entry<u8>>(),
                    UniquePtr::as_ptr(&ptr).addr()
                );
                expect_eq!(value, *ptr);
                objects[idx] = Some(ptr);
            }
            expect_eq!(1usize, cache[0].slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Confirm an adjacent live slot survived `Entry::next` writes into freed neighbors.
            assert_true!(objects[3].is_some());
            if let Some(neighbor) = objects[3].as_ref() {
                expect_eq!(3u8, **neighbor);
            }

            objects.clear();
            expect_eq!(0usize, cache[0].slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());
        }
        expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
    }

    fn failing_init_test<M: TestCacheMode>() -> bool {
        (unittest::subtest!(|| {
            TestObject::reset_counts();
            TEST_SLAB_COUNTERS.reset();

            // SAFETY: Single-threaded test. Passing `Err(Status::BAD_STATE)` causes `allocate_init`
            // to reclaim the slot synchronously via `delete_raw` before returning `Err`,
            // `.map(|_| ())` drops any unexpected `UniquePtr` on the spot, and `live` is declared
            // after `object_cache` and dropped via explicit `drop(live)` (or reverse declaration
            // order on early return). Every deallocation completes before `object_cache` drops at
            // scope exit, and no `&mut` or `Pin<&mut>` borrow of `object_cache` is ever taken
            // after creation.
            let object_cache = unsafe { M::create_cache(0) };
            let object_cache = unwrap_some!(object_cache);
            let _affinity = AffinityGuard::pin_to_current_cpu();

            expect_err!(
                object_cache
                    .allocate_init(Err::<TestObject, Status>(Status::BAD_STATE))
                    .map(|_| ()),
                Status::BAD_STATE
            );
            expect_eq!(0usize, object_cache.slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());
            expect_eq!(0, TestObject::constructor_count());
            expect_eq!(0, TestObject::destructor_count());

            // Also cover failing `Init` on the lock-skipping fast path
            // (`1 < avail < ENTRIES_PER_SLAB`).
            zr::static_assert!(ObjectCache::<TestObject>::OBJECTS_PER_SLAB >= 4);
            let live = unwrap_ok!(object_cache.allocate(TestObject::new(7)));
            expect_eq!(1usize, object_cache.slab_count());
            expect_err!(
                object_cache
                    .allocate_init(Err::<TestObject, Status>(Status::BAD_STATE))
                    .map(|_| ()),
                Status::BAD_STATE
            );
            expect_eq!(1usize, object_cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());
            expect_eq!(1, TestObject::constructor_count());
            expect_eq!(0, TestObject::destructor_count());
            drop(live);
            expect_eq!(0usize, object_cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.freed());
            expect_eq!(1, TestObject::destructor_count());
        }))()
    }

    /// Verifies failing `Init` reclaims a new slab when `reserve_slabs == 0` (`Single`).
    #[test]
    fn object_cache_failing_init_single() {
        assert_true!(failing_init_test::<Single>());
    }

    /// Verifies failing `Init` reclaims a new slab when `reserve_slabs == 0` (`PerCpu`).
    #[test]
    fn object_cache_failing_init_per_cpu() {
        assert_true!(failing_init_test::<PerCpu>());
    }

    const WORKER_WAIT_TIMEOUT_SECS: i64 = 30;

    fn worker_wait_deadline() -> Deadline {
        Deadline::after_mono(
            DurationMono::from_seconds(WORKER_WAIT_TIMEOUT_SECS),
            TimerSlack::none(),
        )
    }

    /// # Safety
    ///
    /// `thread` must be exclusively owned, not the calling thread, resumed, never detached or
    /// forgotten, joined only once, have no live `&Thread` reference across `join`, and be joined
    /// in normal blockable thread context with neither its thread lock, `Thread::get_list_lock()`,
    /// nor any `ChainLockTransaction` held.
    unsafe fn join_worker(thread: ThreadPtr) -> i32 {
        // Wait indefinitely (and panic on join error) because each resumed worker borrows
        // stack-local shared test state.
        // SAFETY: Preconditions are forwarded from `join_worker`.
        unsafe { thread.join(InstantMono::INFINITE) }.expect("failed to join object_cache_worker")
    }

    /// Verifies concurrent threads on an empty `Single` cache share one slab on refill.
    #[test]
    fn object_cache_concurrent_refill() {
        // Releases `WORKER_COUNT <= OBJECTS_PER_SLAB` threads together against an empty `Single`
        // cache to verify they share one slab, then runs a short zero-reserve alloc/free pass.
        // Note: `slab_count() == 1` and `allocated() == 1` are deterministic; hitting the
        // contended post-`refill_lock` re-check depends on scheduler interleaving after
        // `start.signal()`.
        const WORKER_COUNT: usize = 4;
        const CHURN_ITERS: i32 = 64;
        zr::static_assert!(WORKER_COUNT <= ObjectCache::<TestObject>::OBJECTS_PER_SLAB);

        struct RefillShared<'a> {
            cache: &'a ObjectCache<TestObject, Single>,
            ready: AtomicUsize,
            all_ready: &'a Event,
            start: &'a Event,
            allocated: AtomicUsize,
            all_allocated: &'a Event,
            release: &'a Event,
        }

        extern "C" fn worker_fn(arg: *mut c_void) -> i32 {
            let ok = (unittest::subtest!(|| {
                // SAFETY: `arg` came from `core::ptr::from_ref(&shared)` on the parent thread's
                // stack, so it is non-null, aligned, points to an initialized `RefillShared`
                // (`Sync`, mutated only through interior mutability), and stays live until
                // `join_worker` returns (or panics) on the parent thread.
                let shared = unsafe { &*arg.cast::<RefillShared<'_>>() };
                // Ordering: `AcqRel` establishes a release sequence across workers so all worker
                // arrivals happen-before the final worker signals `all_ready` (no extra non-atomic
                // data is published by this barrier).
                if shared.ready.fetch_add(1, Ordering::AcqRel) + 1 == WORKER_COUNT {
                    shared.all_ready.signal();
                }
                let started = shared.start.wait(&worker_wait_deadline());
                expect_ok!(started);
                let held = if started.is_ok() {
                    let res = shared.cache.allocate_init(Ok::<_, Status>(TestObject::new(1)));
                    expect_true!(res.is_ok());
                    res.ok()
                } else {
                    None
                };
                // Ordering: `AcqRel` synchronizes every worker's relaxed `TEST_SLAB_COUNTERS`
                // updates with the final worker signaling `all_allocated`, so the test thread
                // observes them after `all_allocated.wait()`.
                if shared.allocated.fetch_add(1, Ordering::AcqRel) + 1 == WORKER_COUNT {
                    shared.all_allocated.signal();
                }
                expect_ok!(shared.release.wait(&worker_wait_deadline()));
                drop(held);
                if started.is_ok() {
                    for i in 0..CHURN_ITERS {
                        let obj = shared.cache.allocate_init(Ok::<_, Status>(TestObject::new(i)));
                        assert_true!(obj.is_ok());
                    }
                }
            }))();
            i32::from(!ok)
        }

        TestObject::reset_counts();
        TEST_SLAB_COUNTERS.reset();

        // SAFETY: Every worker drops all allocated `UniquePtr`s before returning from
        // `worker_fn`. `workers`' `DropGuard` (declared after `cache`) and the explicit join loop
        // join every resumed worker via `join_worker` (`InstantMono::INFINITE`, panicking on join
        // error), establishing happens-before with all worker deallocations before `cache` drops,
        // and no `&mut` or `Pin<&mut>` borrow of `cache` is ever taken after creation.
        let cache = unsafe { Single::create_cache(0) };
        let cache = unwrap_some!(cache);
        stack_pin_init!(let all_ready = Event::init_unsignaled());
        stack_pin_init!(let start = Event::init_unsignaled());
        stack_pin_init!(let all_allocated = Event::init_unsignaled());
        stack_pin_init!(let release = Event::init_unsignaled());
        let shared = RefillShared {
            cache: &cache[0],
            ready: AtomicUsize::new(0),
            all_ready: all_ready.as_ref().get_ref(),
            start: start.as_ref().get_ref(),
            allocated: AtomicUsize::new(0),
            all_allocated: all_allocated.as_ref().get_ref(),
            release: release.as_ref().get_ref(),
        };

        // Register cleanup before spawning so any early return unblocks and joins every resumed
        // worker before stack-local `shared`, the events, and `cache` drop.
        let mut workers = DropGuard::new([None::<ThreadPtr>; WORKER_COUNT], |workers| {
            shared.start.signal();
            shared.release.signal();
            for thread in workers.into_iter().flatten() {
                // SAFETY: Every thread stored in `workers` was resumed immediately before
                // insertion and is taken once here in normal blockable test-thread context with no
                // locks or `ChainLockTransaction` held.
                let _ = unsafe { join_worker(thread) };
            }
        });

        let mut spawned = 0;
        for i in 0..WORKER_COUNT {
            // SAFETY: `c"object_cache_worker"` is NUL-terminated, `worker_fn` borrows `arg` as
            // `&RefillShared` which outlives every resumed worker joined below (or by `workers`'
            // `DropGuard`), and the test runs in normal blockable thread context with no active
            // `ChainLockTransaction`.
            let thread = match unsafe {
                create_thread(
                    c"object_cache_worker".as_ptr(),
                    worker_fn,
                    core::ptr::from_ref(&shared).cast_mut().cast::<c_void>(),
                )
            } {
                Ok(t) => t,
                Err(err) => {
                    expect_ok!(err);
                    break;
                }
            };
            // SAFETY: `thread` was just created, has not been resumed or joined yet, and the test
            // runs with no spinlocks or `ChainLockTransaction` held.
            unsafe { thread.resume() };
            workers[i] = Some(thread);
            spawned += 1;
        }

        if spawned == WORKER_COUNT {
            let ready_res = shared.all_ready.wait(&worker_wait_deadline());
            expect_ok!(ready_res);
            shared.start.signal();
            if ready_res.is_ok() {
                let alloc_res = shared.all_allocated.wait(&worker_wait_deadline());
                expect_ok!(alloc_res);
                if alloc_res.is_ok() {
                    expect_eq!(1usize, shared.cache.slab_count());
                    expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
                    expect_eq!(0, TEST_SLAB_COUNTERS.freed());
                }
            }
        }
        shared.start.signal();
        shared.release.signal();

        for slot in workers.iter_mut() {
            if let Some(thread) = slot.take() {
                // SAFETY: `thread` was resumed immediately before insertion into `workers` and
                // taken once here in normal blockable test-thread context with no locks or
                // `ChainLockTransaction` held.
                expect_eq!(0, unsafe { join_worker(thread) });
            }
        }
        let _ = DropGuard::dismiss(workers);

        expect_eq!(0usize, shared.cache.slab_count());
        expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
        expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
    }

    /// Post-free slot and slab reuse across partial, fast-path, trim, and empty lists.
    #[test]
    fn post_free_reuse_tests() {
        TestObject::reset_counts();
        TEST_SLAB_COUNTERS.reset();

        let objects_per_slab = ObjectCache::<TestObject>::OBJECTS_PER_SLAB;
        assert_true!(objects_per_slab >= 4);
        let total_objects = objects_per_slab * 2;

        {
            stack_pin_init!(
                // SAFETY: `objects` and all temporary `UniquePtr`s are declared after `cache`, so
                // reverse drop order completes every deallocation on this thread before `cache`
                // begins dropping on both normal exit and early return via `unwrap_ok!`, and
                // `cache` is accessed only via shared references (no `&mut` or `Pin<&mut>`
                // reborrow) after `stack_pin_init!`.
                let cache = unsafe {
                    ObjectCache::<TestObject>::new_with_counters(1, &TEST_SLAB_COUNTERS)
                }
            );
            let mut objects = Vector::<Option<UniquePtr<TestObject>>>::new();
            unwrap_ok!(objects.reserve(total_objects));

            for i in 0..total_objects {
                let ptr =
                    unwrap_ok!(cache.allocate_init(Ok::<_, Status>(TestObject::new(i as i32))));
                unwrap_ok!(objects.push_back(Some(ptr)));
            }
            expect_eq!(2usize, cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Free 1 slot (`full -> partial`) and reallocate it (`partial -> full`) without
            // allocating a third slab.
            objects[0] = None;
            expect_eq!(2usize, cache.slab_count());
            let reused = unwrap_ok!(cache.allocate_init(Ok::<_, Status>(TestObject::new(1000))));
            expect_eq!(1000, reused.data);
            objects[0] = Some(reused);
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Free 3 slots (`full -> partial -> partial -> partial`) and reallocate them
            // (`partial -> partial -> partial -> full`), covering the lock-skipping fast path.
            for idx in 0..3 {
                objects[idx] = None;
            }
            for idx in 0..3 {
                let ptr = unwrap_ok!(
                    cache.allocate_init(Ok::<_, Status>(TestObject::new(2000 + idx as i32)))
                );
                expect_eq!(2000 + idx as i32, ptr.data);
                objects[idx] = Some(ptr);
            }
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Free all objects in slab 0; since `slab_count (2) > reserve_slabs (1)`, it trims.
            for idx in 0..objects_per_slab {
                objects[idx] = None;
            }
            expect_eq!(1usize, cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());

            // Free all objects in slab 1; since `slab_count (1) <= reserve_slabs (1)`, it is
            // retained in `empty_list`.
            for idx in objects_per_slab..total_objects {
                objects[idx] = None;
            }
            expect_eq!(1usize, cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());

            // Allocating again must reuse the retained slab from `empty_list` (`empty -> partial`).
            let from_empty =
                unwrap_ok!(cache.allocate_init(Ok::<_, Status>(TestObject::new(3000))));
            expect_eq!(3000, from_empty.data);
            expect_eq!(1usize, cache.slab_count());
            expect_eq!(2, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());
            drop(from_empty);
        }

        expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
        expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
    }

    #[repr(C)]
    struct OneEntryObject {
        tag: u64,
        _pad: [u8; page::SIZE / 2 - size_of::<u64>()],
    }

    zr::static_assert!(ObjectCache::<OneEntryObject>::OBJECTS_PER_SLAB == 1);

    #[repr(C)]
    struct TwoEntryObject {
        tag: u64,
        _pad: [u8; page::SIZE / 3 - size_of::<u64>()],
    }

    zr::static_assert!(ObjectCache::<TwoEntryObject>::OBJECTS_PER_SLAB == 2);

    fn init_one_entry(tag: u64) -> impl Init<OneEntryObject, Status> {
        pin_init::init!(OneEntryObject {
            tag,
            _pad <- pin_init::init_zeroed(),
        }? Status)
    }

    fn init_two_entry(tag: u64) -> impl Init<TwoEntryObject, Status> {
        pin_init::init!(TwoEntryObject {
            tag,
            _pad <- pin_init::init_zeroed(),
        }? Status)
    }

    /// 1-entry and 2-entry slab boundary transitions.
    #[test]
    fn small_slab_geometry_tests() {
        for reserve in [0usize, 1usize] {
            // 1-entry slab: every alloc transitions `empty -> full`, every free `full -> empty`.
            TEST_SLAB_COUNTERS.reset();
            {
                stack_pin_init!(
                    // SAFETY: All `UniquePtr`s are declared after `cache`, so reverse drop order
                    // completes every deallocation on this thread before `cache` begins dropping
                    // on both normal exit and early return via `unwrap_ok!`, and `cache` is
                    // accessed only via shared references (no `&mut` or `Pin<&mut>` reborrow)
                    // after `stack_pin_init!`.
                    let cache = unsafe {
                        ObjectCache::<OneEntryObject>::new_with_counters(
                            reserve,
                            &TEST_SLAB_COUNTERS,
                        )
                    }
                );
                expect_eq!(0usize, cache.slab_count());

                let a = unwrap_ok!(cache.allocate_init(init_one_entry(11)));
                let b = unwrap_ok!(cache.allocate_init(init_one_entry(22)));
                expect_eq!(11u64, a.tag);
                expect_eq!(22u64, b.tag);
                expect_eq!(2usize, cache.slab_count());
                expect_eq!(2, TEST_SLAB_COUNTERS.allocated());

                // Dropping `a` trims because `2 > reserve` for both `reserve == 0` and `1`.
                drop(a);
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(1, TEST_SLAB_COUNTERS.freed());

                // Dropping `b` retains the slab iff `reserve == 1`.
                drop(b);
                expect_eq!(reserve, cache.slab_count());
                expect_eq!(if reserve == 0 { 2 } else { 1 }, TEST_SLAB_COUNTERS.freed());

                let c = unwrap_ok!(cache.allocate_init(init_one_entry(33)));
                expect_eq!(33u64, c.tag);
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(if reserve == 0 { 3 } else { 2 }, TEST_SLAB_COUNTERS.allocated());
                drop(c);
            }
            expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());

            // 2-entry slab: exercises `empty -> partial -> full -> partial -> full -> empty`.
            TEST_SLAB_COUNTERS.reset();
            {
                stack_pin_init!(
                    // SAFETY: All `UniquePtr`s are declared after `cache`, so reverse drop order
                    // completes every deallocation on this thread before `cache` begins dropping
                    // on both normal exit and early return via `unwrap_ok!`, and `cache` is
                    // accessed only via shared references (no `&mut` or `Pin<&mut>` reborrow)
                    // after `stack_pin_init!`.
                    let cache = unsafe {
                        ObjectCache::<TwoEntryObject>::new_with_counters(
                            reserve,
                            &TEST_SLAB_COUNTERS,
                        )
                    }
                );
                let a = unwrap_ok!(cache.allocate_init(init_two_entry(1)));
                let b = unwrap_ok!(cache.allocate_init(init_two_entry(2)));
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(1, TEST_SLAB_COUNTERS.allocated());

                // `full -> partial`, then `partial -> full` on the same slab.
                drop(a);
                expect_eq!(1usize, cache.slab_count());
                let a2 = unwrap_ok!(cache.allocate_init(init_two_entry(3)));
                expect_eq!(2u64, b.tag);
                expect_eq!(3u64, a2.tag);
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(1, TEST_SLAB_COUNTERS.allocated());

                // Force a second slab, then empty it to verify trimming.
                let c = unwrap_ok!(cache.allocate_init(init_two_entry(4)));
                expect_eq!(4u64, c.tag);
                expect_eq!(2usize, cache.slab_count());
                drop(c);
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(1, TEST_SLAB_COUNTERS.freed());

                drop(b);
                drop(a2);
                expect_eq!(reserve, cache.slab_count());
                expect_eq!(if reserve == 0 { 2 } else { 1 }, TEST_SLAB_COUNTERS.freed());

                let d = unwrap_ok!(cache.allocate_init(init_two_entry(5)));
                expect_eq!(5u64, d.tag);
                expect_eq!(1usize, cache.slab_count());
                expect_eq!(if reserve == 0 { 3 } else { 2 }, TEST_SLAB_COUNTERS.allocated());
                drop(d);
            }
            expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
        }
    }

    /// Deterministic `Slab::allocate` `None` returns on full and trimmed slabs.
    #[test]
    fn slab_allocate_retry_paths() {
        TestObject::reset_counts();
        TEST_SLAB_COUNTERS.reset();

        let objects_per_slab = ObjectCache::<TestObject>::OBJECTS_PER_SLAB;
        zr::static_assert!(ObjectCache::<TestObject>::OBJECTS_PER_SLAB >= 4);

        {
            stack_pin_init!(
                // SAFETY: `slab` and `held` are declared after `cache`, and any unexpected
                // `Some(entry)` returned by `Slab::allocate` below is reclaimed synchronously via
                // `SingleCache::delete_raw`, so reverse drop order completes all deallocations and
                // drops every `RefPtr<Slab>` on this thread before `cache` begins dropping on
                // normal or early return. `cache` is accessed only via shared references (no
                // `&mut` or `Pin<&mut>` reborrow) after `stack_pin_init!`.
                let cache = unsafe {
                    ObjectCache::<TestObject>::new_with_counters(0, &TEST_SLAB_COUNTERS)
                }
            );
            let slab = unwrap_ok!(cache.inner.get_slab().map_err(Status::from));
            expect_eq!(1usize, cache.slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());

            let mut held = Vector::<UniquePtr<TestObject>>::new();
            unwrap_ok!(held.reserve(objects_per_slab));
            for i in 0..objects_per_slab {
                let obj =
                    unwrap_ok!(cache.allocate_init(Ok::<_, Status>(TestObject::new(i as i32))));
                unwrap_ok!(held.push_back(obj));
            }
            assert_eq!(1usize, cache.slab_count());

            // Full slab (`avail == 0`) must return `None` without incrementing counters or freeing
            // the slab.
            // SAFETY: `slab` belongs to `cache.inner`, which stays alive on this thread until
            // after `Slab::allocate` returns (happening-before `cache` drops), and `cache` is
            // never mutably borrowed (`&mut` or `Pin<&mut>`) after `stack_pin_init!`.
            let unexpected = unsafe { Slab::allocate(slab.clone()) };
            expect_true!(unexpected.is_none());
            if let Some(entry) = unexpected {
                // SAFETY: `entry` is an uninitialized, exclusively owned, unreturned slot with
                // full `Entry<TestObject>` write provenance just returned by `Slab::allocate` (not
                // accessed afterwards), carrying its transferred strong `RefPtr<Slab>`.
                // `cache.inner` stays alive on this thread with no intervening or concurrent
                // `&mut` or `Pin<&mut>` borrow until `delete_raw` returns, happening-before
                // `cache` drops.
                unsafe { SingleCache::delete_raw(entry.cast::<TestObject>()) };
            }
            expect_eq!(1usize, cache.slab_count());
            expect_eq!(1, TEST_SLAB_COUNTERS.allocated());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            // Freeing all entries trims `slab` (`reserve_slabs == 0`) while our local `RefPtr`
            // keeps it alive. Even though `avail == ENTRIES_PER_SLAB >= 4`, `Slab::allocate` must
            // enter `allocate_slow_locked`, observe `!in_container()`, and return `None`.
            held.clear();
            assert_eq!(0usize, cache.slab_count());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());
            // SAFETY: Same as above; `slab` is still alive and owned by `cache.inner`, which stays
            // live on this thread with no intervening or concurrent `&mut` or `Pin<&mut>` borrow
            // until after `Slab::allocate` returns (happening-before `cache` drops).
            let unexpected = unsafe { Slab::allocate(slab.clone()) };
            expect_true!(unexpected.is_none());
            if let Some(entry) = unexpected {
                // SAFETY: Same as the reclamation above for any unexpected `Some(entry)` returned
                // by `Slab::allocate`.
                unsafe { SingleCache::delete_raw(entry.cast::<TestObject>()) };
            }
            expect_eq!(0usize, cache.slab_count());
            expect_eq!(0, TEST_SLAB_COUNTERS.freed());

            drop(slab);
            expect_eq!(1, TEST_SLAB_COUNTERS.freed());
        }

        expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
        expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
    }

    trait RaceTestObject: Send + Sized {
        fn init_tagged(tag: i32) -> impl Init<Self, Status>;
        fn tag(&self) -> i32;
    }

    impl RaceTestObject for TestObject {
        fn init_tagged(tag: i32) -> impl Init<Self, Status> {
            Ok(TestObject::new(tag))
        }

        fn tag(&self) -> i32 {
            self.data
        }
    }

    impl RaceTestObject for OneEntryObject {
        fn init_tagged(tag: i32) -> impl Init<Self, Status> {
            init_one_entry(tag as u64)
        }

        fn tag(&self) -> i32 {
            self.tag as i32
        }
    }

    fn run_alloc_free_race<T: RaceTestObject>(reserve_slabs: usize, iterations: usize) -> bool {
        // Releases `THREAD_COUNT` workers together behind `start` so their alloc/free/trim loops
        // overlap. Note: the final slab-count and tag invariants are deterministic; hitting any
        // specific contended transition race depends on scheduler interleaving.
        const THREAD_COUNT: usize = 4;

        #[pin_data]
        struct AllocFreeRaceControl<T> {
            #[pin]
            cache: ObjectCache<T>,
            iterations: usize,
            next_worker_id: AtomicUsize,
            ready: AtomicUsize,
            #[pin]
            all_ready: Event,
            #[pin]
            start: Event,
        }

        extern "C" fn alloc_free_race_worker<T: RaceTestObject>(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` came from `core::ptr::from_ref(control.as_ref().get_ref())` on the
            // parent thread's stack, so it is non-null, properly aligned, points to an initialized
            // `AllocFreeRaceControl<T>` (`Sync`, mutated only through interior mutability with no
            // conflicting `&mut`), and stays live until `join_worker` returns (or panics) on the
            // parent thread.
            let control = unsafe { &*arg.cast::<AllocFreeRaceControl<T>>() };
            let ok = (unittest::subtest!(|control: &AllocFreeRaceControl<T>| {
                // Ordering: `Relaxed` suffices; only assigns unique worker IDs and guards no data.
                let worker_id = control.next_worker_id.fetch_add(1, Ordering::Relaxed);
                let worker_base = worker_id * 1_000_000;
                let batch_cap = ObjectCache::<T>::OBJECTS_PER_SLAB + 2;
                let mut held = Vector::<Option<UniquePtr<T>>>::new();
                let reserved = held.reserve(batch_cap).map_err(Status::from);
                expect_ok!(reserved);

                // Ordering: `AcqRel` establishes a release sequence across workers so all arrivals
                // happen-before the final worker signals `all_ready` (no extra non-atomic data is
                // published by this barrier).
                if control.ready.fetch_add(1, Ordering::AcqRel) + 1 == THREAD_COUNT {
                    control.all_ready.signal();
                }
                let started = control.start.wait(&worker_wait_deadline());
                expect_ok!(started);
                if started.is_ok() && reserved.is_ok() {
                    for iter in 0..control.iterations {
                        let count = (iter % batch_cap) + 1;
                        for i in 0..count {
                            let tag = (worker_base + iter * batch_cap + i) as i32;
                            let obj = unwrap_ok!(control.cache.allocate_init(T::init_tagged(tag)));
                            unwrap_ok!(held.push_back(Some(obj)));
                        }
                        thread::r#yield();

                        // Free half the batch while sibling threads allocate and trim concurrently.
                        let half = count / 2;
                        for i in 0..half {
                            let obj = unwrap_some!(held[i].take());
                            expect_eq!((worker_base + iter * batch_cap + i) as i32, obj.tag());
                        }
                        thread::r#yield();

                        // Reallocate into the freed slots to contend on `partial_list` and trimmed
                        // slabs.
                        for i in 0..half {
                            let tag = (worker_base + 500_000 + iter * batch_cap + i) as i32;
                            let obj = unwrap_ok!(control.cache.allocate_init(T::init_tagged(tag)));
                            held[i] = Some(obj);
                        }
                        thread::r#yield();

                        // Verify both reallocated (`0..half`) and surviving (`half..count`) objects
                        // before releasing the batch.
                        for i in 0..count {
                            let expected = if i < half {
                                (worker_base + 500_000 + iter * batch_cap + i) as i32
                            } else {
                                (worker_base + iter * batch_cap + i) as i32
                            };
                            let obj = unwrap_some!(held[i].take());
                            expect_eq!(expected, obj.tag());
                        }
                        held.clear();
                    }
                }
            }))(control);
            i32::from(!ok)
        }

        (unittest::subtest!(|| {
            assert_true!(reserve_slabs <= 1 && iterations > 0);
            TEST_SLAB_COUNTERS.reset();

            stack_pin_init!(let control = pin_init!(AllocFreeRaceControl::<T> {
                // SAFETY: Every resumed worker frees its local `held` objects before exiting and is
                // joined below (or by `workers`' `DropGuard`, declared after `control`, panicking
                // on join error) before `control` begins dropping, establishing happens-before
                // with all worker deallocations. `control` is accessed only via shared references
                // (no `&mut` or `Pin<&mut>` reborrow) after `stack_pin_init!`, and its remaining
                // fields do not access `cache` during drop.
                cache <- unsafe {
                    ObjectCache::<T>::new_with_counters(reserve_slabs, &TEST_SLAB_COUNTERS)
                },
                iterations,
                next_worker_id: AtomicUsize::new(0),
                ready: AtomicUsize::new(0),
                all_ready <- Event::init_unsignaled(),
                start <- Event::init_unsignaled(),
            }));

            // Register cleanup before spawning so any early return unblocks and joins every resumed
            // worker before stack-local `control` drops.
            let mut workers = DropGuard::new([None::<ThreadPtr>; THREAD_COUNT], |workers| {
                control.start.signal();
                for thread in workers.into_iter().flatten() {
                    // SAFETY: Every thread stored in `workers` was resumed immediately before
                    // insertion, never detached or forgotten, and is taken once here in normal
                    // blockable test-thread context with no locks or `ChainLockTransaction` held.
                    let _ = unsafe { join_worker(thread) };
                }
            });

            let control_ptr =
                core::ptr::from_ref(control.as_ref().get_ref()).cast_mut().cast::<c_void>();
            let mut spawned = 0;
            for idx in 0..THREAD_COUNT {
                // SAFETY: `c"ObjectCacheAllocFree"` is NUL-terminated, `alloc_free_race_worker`
                // borrows `control_ptr` as `&AllocFreeRaceControl<T>` (`Sync`) which outlives every
                // resumed worker joined below (or by `workers`' `DropGuard`), and the test runs in
                // normal blockable thread context with no active `ChainLockTransaction`.
                let thread = match unsafe {
                    create_thread(
                        c"ObjectCacheAllocFree".as_ptr(),
                        alloc_free_race_worker::<T>,
                        control_ptr,
                    )
                } {
                    Ok(t) => t,
                    Err(err) => {
                        expect_ok!(err);
                        break;
                    }
                };
                // SAFETY: `thread` is a non-idle thread created above, has not been resumed,
                // joined, destroyed, or forgotten, is not detached, and the test runs with no
                // spinlocks or `ChainLockTransaction` held.
                unsafe { thread.resume() };
                workers[idx] = Some(thread);
                spawned += 1;
            }

            if spawned == THREAD_COUNT {
                expect_ok!(control.all_ready.wait(&worker_wait_deadline()));
            }
            control.start.signal();

            let mut all_ok = spawned == THREAD_COUNT;
            for slot in workers.iter_mut() {
                if let Some(thread) = slot.take() {
                    // SAFETY: `thread` is exclusively owned, not the calling thread, resumed
                    // immediately before insertion into `workers`, never detached or forgotten,
                    // taken once here with no live `&Thread` reference across `join`, and joined
                    // in normal blockable thread context with neither its thread lock,
                    // `Thread::get_list_lock()`, nor any `ChainLockTransaction` held.
                    let code = unsafe { join_worker(thread) };
                    expect_eq!(0, code);
                    all_ok &= code == 0;
                }
            }
            let _ = DropGuard::dismiss(workers);

            if all_ok {
                let allocated = TEST_SLAB_COUNTERS.allocated();
                expect_eq!(reserve_slabs, control.cache.slab_count());
                expect_gt!(allocated, 0);
                expect_eq!(allocated - reserve_slabs as i32, TEST_SLAB_COUNTERS.freed());
            }
        }))()
    }

    /// Concurrent allocate/free/trim/retention races across `TestObject` and `OneEntryObject`.
    #[test]
    fn concurrent_alloc_free_race_tests() {
        for (reserve, iterations) in [(0usize, 48usize), (1usize, 24usize)] {
            TestObject::reset_counts();
            assert_true!(run_alloc_free_race::<TestObject>(reserve, iterations));
            expect_eq!(TestObject::constructor_count(), TestObject::destructor_count());
            expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
        }

        for (reserve, iterations) in [(0usize, 32usize), (1usize, 24usize)] {
            assert_true!(run_alloc_free_race::<OneEntryObject>(reserve, iterations));
            expect_eq!(TEST_SLAB_COUNTERS.allocated(), TEST_SLAB_COUNTERS.freed());
        }
    }
}
