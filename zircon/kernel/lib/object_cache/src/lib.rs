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
//! `ObjectCache` begins dropping. Orphan slabs are not supported.

use crate::arch_rs::curr_cpu_num;
use crate::counters::define_kcounter;
use crate::kernel::percpu::PerCpu as KernelPerCpu;
use crate::kernel::thread::{AutoPreemptDisabler, current_memory_allocation_state_is_enabled};
use crate::kernel::types::VAddr;
use crate::ksync_kernel::TrackedMutex;
use crate::vm::page_state::VmPageState;
use crate::vm::page_state::bindings::vm_page_state;
use crate::vm::{physmap, pmm};
use core::convert::Infallible;
use core::mem::{ManuallyDrop, MaybeUninit, align_of, size_of};
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::ptr::NonNull;
#[cfg(ktest)]
use core::sync::atomic::{AtomicI32, Ordering};
use fbl::{
    Array, Canary, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    HasRefCount, ManagedPtr, MutPtr, PtrTraits, Recyclable, RefCounted, RefPtr, magic,
};
use ksync::{KCell, KMutex};
use pin_init::{Init, PinInit, pin_data, pin_init, pinned_drop};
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
/// unit tests execute sequentially on a single thread).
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
    /// - The owning `ObjectCache` must remain alive (must not begin dropping, including from
    ///   within `T::drop`) until dropping the returned `UniquePtr` completes (or it is passed back
    ///   to `into_raw` or leaked), and that completion must happen-before the cache drops.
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
        // `ObjectCache` constructor contract (and `UniquePtr::from_raw`), the owning cache stays
        // alive (does not begin dropping) until `delete_raw` returns, and `delete_raw`'s return
        // happens-before the cache drops.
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
    /// `raw` must have been returned by a previous call to `UniquePtr::into_raw`.
    #[inline]
    unsafe fn from_raw(raw: *mut T) -> Self {
        // SAFETY: Caller guarantees `raw` came from `into_raw`.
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
    /// `slot` must point to a valid, aligned, exclusively owned uninitialized slab entry.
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
    // mutability via `UnsafeCell` / `KCell` / `KMutex`). Remains valid to read as
    // `&SingleCache<T>` until `SingleCache::drop` begins.
    object_cache: NonNull<SingleCache<T>>,
    counters: SlabCounterSlot,
    #[mutex]
    lock: KMutex<TrackedMutex>,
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

// SAFETY: `Slab` is allocated via `allocate_slab_page` and destroyed by `Slab::destroy`.
unsafe impl<T> Recyclable for Slab<T> {
    /// # Safety
    ///
    /// `ptr` must be the last `RefPtr` reference to this `Slab`.
    #[inline]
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
    /// - `object_cache` must point to a valid, initialized, pinned [`SingleCache<T>`] with
    ///   shared-read provenance that does not begin dropping until every `Slab::free` on this slab
    ///   returns in a happens-before relation (satisfying `SlabControl::object_cache`'s safety
    ///   invariant), with no conflicting `&mut SingleCache<T>` borrow while `Slab::free`
    ///   dereferences `object_cache`.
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
        // SAFETY: `slab_ptr` is valid and uniquely owned; `PinnedDrop` checks `is_empty()`, and
        // `TrackedMutex` drop asserts the lock is not held.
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
    /// `pointer` must point to an allocated entry slot inside a live `Slab<T>`.
    unsafe fn from_allocated_pointer(pointer: NonNull<T>) -> RefPtr<Self> {
        let slab_addr = (pointer.addr().get() & !Self::SLAB_ADDR_MASK) + Self::CONTROL_OFFSET;
        let slab_ptr = core::ptr::with_exposed_provenance_mut::<Self>(slab_addr);
        // SAFETY: `pointer` was allocated from this slab, which kept a live reference count on
        // `slab_ptr` via `RefPtr::add_ref` in `Slab::allocate`.
        unsafe {
            (*slab_ptr).control.canary.assert();
            RefPtr::from_raw(slab_ptr)
        }
    }

    /// Allocates an entry from the slab and moves the slab to the appropriate list in
    /// `object_cache`. The caller must hold a reference to this slab.
    fn allocate(&self, object_cache: &SingleCache<T>) -> Result<NonNull<Entry<T>>, Status> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::Allocate"
        );

        ksync::lock!(let mut slab_guard = self.control.lock_lock());

        // Retry on another slab if another thread allocated the last object in this slab between
        // releasing the object cache lock in `get_slab` and acquiring the slab lock here.
        if Self::available_objects(slab_guard.fields().free_list) == 0 {
            return Err(Status::NO_MEMORY);
        }

        debug_assert!(core::ptr::eq(self.control.object_cache.as_ptr(), object_cache));
        ksync::lock!(let mut cache_guard = object_cache.lock_lock());

        // Retry on another slab if another thread removed this slab from the object cache between
        // releasing the object cache lock in `get_slab` and acquiring the slab lock here.
        // Technically, this slab could be re-added to the cache, however, there is a good chance
        // that another partial slab exists that would reduce fragmentation.
        if !self.in_container() {
            return Err(Status::NO_MEMORY);
        }

        let slab_fields = slab_guard.as_mut().fields_mut();
        let was_empty = Self::is_empty(slab_fields.free_list);
        let entry = slab_fields.free_list.pop_front().expect("free_list not empty");
        let is_full = Self::is_full(slab_fields.free_list);

        if was_empty || is_full {
            let mut cache_fields = cache_guard.as_mut().fields_mut();
            let erased = if was_empty {
                // SAFETY: `self` was empty and in a container, so it is in `empty_list`.
                unsafe { cache_fields.empty_list.as_mut().erase(self) }
            } else {
                // SAFETY: `self` was partial and in a container, so it is in `partial_list`.
                unsafe { cache_fields.partial_list.as_mut().erase(self) }
            }
            .expect("slab in source list");

            if is_full {
                cache_fields.full_list.as_mut().push_front(erased);
            } else {
                cache_fields.partial_list.as_mut().push_front(erased);
            }
        }

        // The allocated object maintains a reference so the slab stays alive until
        // `SingleCache::delete_raw` releases it after `Slab::free` (including if
        // `remove_slab_locked` trims the slab once empty).
        RefPtr::add_ref(self);
        CACHE_OBJECT_ALLOCATED.add(1);
        Ok(entry)
    }

    /// Returns the given entry to the free list.
    ///
    /// # Safety
    ///
    /// - The caller must hold a live [`RefPtr<Self>`] keeping this slab alive for the duration of
    ///   the call.
    /// - The owning [`SingleCache<T>`] must remain alive (must not begin dropping) until the call
    ///   completes, and this call's return must happen-before `SingleCache::drop`.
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

        ksync::lock!(let mut control_guard = self.control.lock_lock());
        debug_assert!(
            Self::available_objects(control_guard.fields().free_list) < Self::ENTRIES_PER_SLAB
        );

        // SAFETY: By `# Safety`, `SlabControl::object_cache`'s safety invariant, and the
        // `ObjectCache` constructor contract, `object_cache` is non-null, aligned, initialized,
        // and pinned with shared-read provenance, and this call's return happens-before
        // `SingleCache::drop`, so no drop or conflicting `&mut` borrow is active.
        let object_cache = unsafe { self.control.object_cache.as_ref() };
        object_cache.canary.assert();

        {
            ksync::lock!(let mut cache_guard = object_cache.lock_lock());

            let was_full = Self::is_full(control_guard.fields().free_list);
            // SAFETY: By `# Safety` and the `entries_start.with_addr` re-derivation above, `entry`
            // points to a properly aligned `Entry<T>` slot within this slab's entry array that
            // remains valid for reads and writes until this slab is destroyed; exclusive ownership
            // transfers to `free_list`, `entry` is unlinked, and its `T` value is not live.
            unsafe {
                control_guard.as_mut().fields_mut().free_list.push_front(entry);
            }
            let is_empty = Self::is_empty(control_guard.fields().free_list);

            let mut cache_fields = cache_guard.as_mut().fields_mut();
            if was_full || is_empty {
                let erased = if was_full {
                    // SAFETY: `self` was full, so it is in `full_list`.
                    unsafe { cache_fields.full_list.as_mut().erase(self) }
                } else {
                    // SAFETY: `self` was partial, so it is in `partial_list`.
                    unsafe { cache_fields.partial_list.as_mut().erase(self) }
                }
                .expect("slab in source list");

                if is_empty {
                    cache_fields.empty_list.as_mut().push_front(erased);
                } else {
                    cache_fields.partial_list.as_mut().push_front(erased);
                }
            }

            if is_empty && object_cache.should_trim_locked(&cache_fields) {
                SingleCache::remove_slab_locked(&mut cache_fields, self);
            }
        }

        CACHE_OBJECT_FREED.add(1);
    }
}

/// Internal implementation of `ObjectCache<T, Single>`.
#[ksync::guarded]
#[pin_data(PinnedDrop)]
pub struct SingleCache<T> {
    canary: Canary<{ magic(b"obj$") }>,
    reserve_slabs: usize,
    counters: SlabCounterSlot,
    #[mutex]
    lock: KMutex<TrackedMutex>,
    #[guarded_by(lock)]
    slab_count: usize,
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
}

// SAFETY: All `SingleCache<T>` fields are thread-safe when `T: Send`: `canary`, `reserve_slabs`,
// and `counters` are immutable after init (with `counters` referencing `AtomicI32` under
// `#[cfg(ktest)]` and zero-sized otherwise), `slab_count`, `partial_list`, `empty_list`, and
// `full_list` are guarded by `lock` (`KMutex<TrackedMutex>`), stored `RefPtr<Slab<T>>` entries use
// atomic refcounts with `Slab<T>: Send + Sync` for `T: Send`, and cross-thread allocation and drop
// use thread-safe global PMM helpers and per-CPU `CACHE_*` kcounters.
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
        // all deallocations happened-before this drop. Assert the active lists are empty in
        // release builds too, then clear retained empty slabs.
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
    /// release) happens-before the cache begins dropping.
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
            canary: Canary::new(),
            reserve_slabs,
            counters,
            lock <- KMutex::init(),
            slab_count: KCell::new(0),
            partial_list <- KCell::pin_init(SlabList::new()),
            empty_list <- KCell::pin_init(SlabList::new()),
            full_list <- KCell::pin_init(SlabList::new()),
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
        let _preempt_disable = AutoPreemptDisabler::new();

        loop {
            let slab = self.get_slab().map_err(E::from)?;

            // Allocation can fail if one or more allocating threads race with a thread that is
            // either filling or releasing a slab. Retry on another slab until allocation succeeds
            // or slab allocation fails due to insufficient memory.
            if let Ok(entry) = slab.allocate(self) {
                // SAFETY: `entry` was just allocated from `slab`, and we construct `T` outside
                // internal locks. If `init` fails, we return the uninitialized slot to the slab.
                match unsafe { Entry::to_object_init(entry, init) } {
                    Ok(object_ptr) => {
                        return Ok(UniquePtr { ptr: object_ptr });
                    }
                    Err(err) => {
                        // SAFETY: `slab.allocate(self)` added the object's live slab reference and
                        // returned `entry` as the start of an exclusively owned, unlinked,
                        // unreturned slot with full `Entry<T>` write provenance (not accessed
                        // after this call). `Entry::to_object_init` failed, so `Init::__init`
                        // guarantees no initialized `T` remains in `entry`. `&self` keeps the
                        // owning `SingleCache<T>` alive until `delete_raw` returns
                        // (happening-before any subsequent drop of `self`), and when `T` is not
                        // `Send`, `SingleCache<T>` is `!Send` and `!Sync`, confining execution to
                        // the owning thread with no concurrent slab or cache access.
                        unsafe {
                            Self::delete_raw(entry.cast::<T>());
                        }
                        return Err(err);
                    }
                }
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
    /// - The owning `SingleCache<T>` must remain alive (must not begin dropping) until this call
    ///   returns, and its return must happen-before the cache drops.
    /// - If `T` is not `Send`, this call must execute on the owning thread with no concurrent
    ///   accesses to the backing slab or cache from other threads.
    unsafe fn delete_raw(pointer: NonNull<T>) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= BASIC,
            "kernel:sched",
            "ObjectCache::Release"
        );
        let _preempt_disable = AutoPreemptDisabler::new();
        // SAFETY: `pointer` was allocated from a `Slab<T>`, and `from_allocated_pointer` reclaims
        // the object's reference to the slab.
        let slab = unsafe { Slab::<T>::from_allocated_pointer(pointer) };
        // SAFETY: `slab` is a live `RefPtr<Slab>` keeping the slab alive for the call, and by
        // `# Safety` the owning `SingleCache<T>` remains alive until this call completes (with its
        // return happening-before `SingleCache::drop`) and `pointer`'s address identifies a
        // properly aligned, exclusively owned, unlinked entry slot within `slab` with no live `T`
        // (already dropped or never initialized). Exclusive ownership of the slot transfers to
        // `slab` with no live references or concurrent or subsequent accesses (including via raw
        // pointers), and `Slab::free` recovers full-slab provenance from exposed provenance via
        // `Slab::base_ptr` rather than from `&self`.
        unsafe {
            slab.free(pointer.cast::<Entry<T>>());
        }
        // Release the freed object's reference to the slab.
        drop(slab);
    }

    /// Returns a reference to a slab with at least one available entry, allocating a new slab if
    /// needed.
    fn get_slab(&self) -> Result<RefPtr<Slab<T>>, Status> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::GetSlab"
        );
        ksync::lock!(let mut guard = self.lock_lock());
        let fields = guard.fields();

        if fields.partial_list.is_empty() && fields.empty_list.is_empty() {
            return self.allocate_slab_locked(&mut guard.as_mut().fields_mut());
        }

        let slab_ref = if fields.partial_list.is_empty() {
            fields.empty_list.front().expect("empty_list not empty")
        } else {
            fields.partial_list.front().expect("partial_list not empty")
        };
        Ok(RefPtr::from_ref(slab_ref))
    }

    /// Allocates a new slab and adds it to `empty_list`.
    fn allocate_slab_locked(
        &self,
        fields: &mut SingleCacheLockFieldsMut<'_, T>,
    ) -> Result<RefPtr<Slab<T>>, Status> {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::AllocateSlab"
        );

        let base = allocate_slab_page()?;
        CACHE_SLAB_ALLOCATED.add(1);
        self.counters.record_alloc();

        // SAFETY: `base` was freshly returned by `allocate_slab_page` (satisfying its alignment,
        // size, writability, and backing-page invariants), transferring exclusive ownership to the
        // new `Slab`. `NonNull::from(self)` points to a valid, initialized, pinned `SingleCache<T>`
        // with shared-read provenance, and by the `ObjectCache` constructor safety contract every
        // `Slab::free` returns in a happens-before relation before `SingleCache::drop` begins, with
        // no conflicting `&mut` borrow while `Slab::free` runs.
        let slab = unsafe { Slab::try_new(NonNull::from(self), self.counters, base) };
        fields.empty_list.as_mut().push_front(slab.clone());
        *fields.slab_count += 1;

        Ok(slab)
    }

    /// Removes the given slab from this cache.
    fn remove_slab_locked(fields: &mut SingleCacheLockFieldsMut<'_, T>, slab: &Slab<T>) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_LEVEL >= DETAIL,
            "kernel:sched",
            "Slab::RemoveSlab"
        );
        // SAFETY: `slab` is in `empty_list` when `remove_slab_locked` is called.
        let erased = unsafe { fields.empty_list.as_mut().erase(slab) };
        debug_assert!(erased.is_some());
        *fields.slab_count -= 1;
    }

    /// Predicate indicating whether the number of slabs is greater than the reserve value.
    fn should_trim_locked(&self, fields: &SingleCacheLockFieldsMut<'_, T>) -> bool {
        *fields.slab_count > self.reserve_slabs
    }
}

/// Internal implementation of `ObjectCache<T, PerCpu>`.
pub struct PerCpuCache<T> {
    processor_count: usize,
    cpu_caches: Pin<Array<ObjectCache<T, Single>>>,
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
    /// release) happens-before the cache begins dropping.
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
    /// release) must happen-before the cache begins dropping.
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
    /// release) happens-before the cache begins dropping.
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
    /// triggered slab release) must happen-before the cache begins dropping.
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
    /// triggered slab release) must happen-before the cache begins dropping.
    unsafe fn try_new_inner(
        reserve_slabs: usize,
        counters: SlabCounterSlot,
    ) -> Result<Self, Status> {
        let processor_count = KernelPerCpu::processor_count();
        let cpu_caches = Array::try_new_pin_init(processor_count, || {
            pin_init!(ObjectCache::<T, Single> {
                // SAFETY: Each element of private `cpu_caches` stays alive until `Self` drops, and
                // `Array::try_new_pin_init` drops partially initialized elements only before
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
        debug_assert!(current_memory_allocation_state_is_enabled());

        let _preempt_disable = AutoPreemptDisabler::new();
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
    use crate::kernel::thread::ThreadPtr;
    use crate::kernel::types::{cpu_mask_t, cpu_num_to_mask};
    use fbl::Vector;
    use unittest::{assert_eq, assert_true, expect_eq, unwrap_ok};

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
        fn allocate(&self, value: TestObject) -> Result<UniquePtr<TestObject>, Status>;
        fn slab_count(&self) -> usize;
    }

    impl TestCache for Pin<Array<ObjectCache<TestObject, Single>>> {
        fn allocate(&self, value: TestObject) -> Result<UniquePtr<TestObject>, Status> {
            self[0].allocate_init(Ok(value))
        }

        fn slab_count(&self) -> usize {
            self[0].slab_count()
        }
    }

    impl TestCache for ObjectCache<TestObject, PerCpu> {
        fn allocate(&self, value: TestObject) -> Result<UniquePtr<TestObject>, Status> {
            self.allocate_init(Ok(value))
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
        /// its deallocation completes in a happens-before relationship before the cache drops.
        unsafe fn create_cache(retain_slabs: usize) -> Option<Self::Cache>;
    }

    impl TestCacheMode for Single {
        type Cache = Pin<Array<ObjectCache<TestObject, Single>>>;

        unsafe fn create_cache(retain_slabs: usize) -> Option<Self::Cache> {
            // Heap-pin in a 1-element `Array` since a pinned `ObjectCache<_, Single>` cannot be
            // returned by value.
            Array::try_new_pin_init(1, || {
                // SAFETY: The sole element stays alive until the returned `Array` drops; forwarded
                // from `TestCacheMode::create_cache`'s `# Safety` contract.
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
                // `object_cache` on both normal and early-return exits (and if `objects.reserve`
                // fails, nothing has been allocated yet).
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
                Array::try_new_pin_init(1, || {
                    // SAFETY: Single-threaded test. `objects` is declared after `cache`, so every
                    // allocated `UniquePtr<u8>` is destroyed and its deallocation completes before
                    // `cache` begins dropping (including on early return).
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
}
