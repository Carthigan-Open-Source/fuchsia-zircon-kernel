// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::{CpuAlignMarker, MAX_CACHE_LINE, curr_cpu_num};
use crate::counters::define_kcounter;
use crate::crypto::global_prng;
use crate::kernel::percpu::PerCpu;
use crate::kernel::thread::{
    current_memory_allocation_state_is_enabled, preempt_disable, preempt_reenable,
};
use crate::ksync_kernel::TrackedMutex;
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::pmm::{self, ALLOC_FLAG_CAN_WAIT};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::NonZeroUsize;
use core::ops::Deref;
use core::pin::Pin;
use core::slice;
use core::sync::atomic::{Ordering, compiler_fence};
use kalloc::Box;
use kalloc::prelude::*;
use ksync::KMutex;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop, stack_pin_init};
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use return_abi::Status64;
use zx_status::Status;

const TRACE_ENABLED: bool = false;

define_kcounter!(PAGE_CACHE_HIT_PAGES, "cache.page.hit", Sum);
define_kcounter!(PAGE_CACHE_MISS_PAGES, "cache.page.missed", Sum);
define_kcounter!(PAGE_CACHE_REFILL_PAGES, "cache.page.refilled", Sum);
define_kcounter!(PAGE_CACHE_RETURN_PAGES, "cache.page.returned", Sum);
define_kcounter!(PAGE_CACHE_FREE_PAGES, "cache.page.freed", Sum);

fn count_hit_pages(page_count: usize) {
    PAGE_CACHE_HIT_PAGES.add(page_count as i64);
}

fn count_miss_pages(page_count: usize) {
    PAGE_CACHE_MISS_PAGES.add(page_count as i64);
}

fn count_refill_pages(page_count: usize) {
    PAGE_CACHE_REFILL_PAGES.add(page_count as i64);
}

fn count_return_pages(page_count: usize) {
    PAGE_CACHE_RETURN_PAGES.add(page_count as i64);
}

fn count_free_pages(page_count: usize) {
    PAGE_CACHE_FREE_PAGES.add(page_count as i64);
}

/// An RAII wrapper around `VmPageDoublyLinkedList` that automatically frees remaining pages
/// back to the PMM upon destruction.
#[pin_data(PinnedDrop)]
pub struct PageList {
    #[pin]
    pages: VmPageDoublyLinkedList,
}

// SAFETY: `PageList` owns the `VmPage` nodes linked within it and can be safely
// transferred across threads.
unsafe impl Send for PageList {}

impl PageList {
    /// Creates an in-place initializer for a new, empty `PageList`.
    pub fn new() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            pages <- VmPageDoublyLinkedList::new(),
        })
    }

    /// Returns a pinned mutable reference to the underlying `VmPageDoublyLinkedList`.
    pub fn list_mut(self: Pin<&mut Self>) -> Pin<&mut VmPageDoublyLinkedList> {
        self.project().pages
    }
}

impl Deref for PageList {
    type Target = VmPageDoublyLinkedList;

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

#[pinned_drop]
impl PinnedDrop for PageList {
    fn drop(self: Pin<&mut Self>) {
        if !self.pages.is_empty() {
            core::hint::cold_path();
            // SAFETY: Pages in `self.pages` are valid allocated PMM pages that have not
            // already been freed.
            unsafe {
                pmm::free_list(self.project().pages);
            }
        }
    }
}

/// Per-CPU mutable cache state accessed exclusively on the owning CPU while preemption is
/// disabled (via [`CpuCacheGuard`]) or under unique `&mut PageCache` ownership.
#[repr(C)]
struct CpuCacheState {
    // Safety invariant: `available_pages <= PageCache::reserve_pages`, and
    // `slots[0..available_pages]` hold initialized, distinct, unlinked, exclusively owned
    // non-loaned `VmPagePtr`s in `VmPageState::CACHE`.
    available_pages: usize,
    // Safety invariant: `slots.len() == PageCache::reserve_pages` once `PageCache::new` returns.
    // Owned by this CPU's entry; only accessed under the same rules as the rest of this state.
    slots: Box<[MaybeUninit<VmPagePtr>]>,
    random_should_wait_rng: Option<SmallRng>,
}

impl CpuCacheState {
    fn new() -> Self {
        Self { available_pages: 0, slots: Box::empty_slice(), random_should_wait_rng: None }
    }

    /// Reads an initialized `VmPagePtr` from `self.slots[index]` on the single-page allocation
    /// fast path.
    ///
    /// # Safety
    ///
    /// `index` must refer to an initialized slot (`index < PageCache::reserve_pages ==
    /// self.slots.len()`), and the caller must account for moving ownership out (e.g., lowering
    /// `self.available_pages`) so the same slot is not read twice without an intervening write.
    ///
    /// # Safety-usable invariant
    ///
    /// Reads only `self.slots[index]`; never acquires a lock, blocks, yields, re-enables
    /// preemption, or calls external code.
    #[inline(always)]
    unsafe fn pop_slot(&mut self, index: usize) -> VmPagePtr {
        debug_assert!(index < self.slots.len());
        // SAFETY: `index < PageCache::reserve_pages == self.slots.len()` keeps the access in
        // bounds, and the caller guarantees slot `index` holds an initialized `VmPagePtr` whose
        // ownership moves out once. Copying avoids `assume_init_read()`'s debug alignment check.
        unsafe { (*self.slots.get_unchecked(index)).assume_init() }
    }

    /// Writes `page` into `self.slots[index]` on the single-page free fast path.
    ///
    /// # Safety
    ///
    /// `index < PageCache::reserve_pages == self.slots.len()` must refer to a vacant slot
    /// (`>= available_pages` prior to updating `available_pages`).
    ///
    /// # Safety-usable invariant
    ///
    /// Writes only `self.slots[index]`; never acquires a lock, blocks, yields, re-enables
    /// preemption, or calls external code.
    #[inline(always)]
    unsafe fn write_slot(&mut self, index: usize, page: VmPagePtr) {
        debug_assert!(index < self.slots.len());
        // SAFETY: `index < PageCache::reserve_pages == self.slots.len()` keeps the access in
        // bounds and uniquely writable here.
        unsafe { self.slots.get_unchecked_mut(index).write(page) };
    }

    /// Forms a mutable slice over `self.slots[start..start + len]` using caller-validated batch
    /// bounds so bulk loops avoid per-iteration bounds checks.
    ///
    /// # Safety
    ///
    /// `len > 0` and `start.checked_add(len).is_some_and(|end| end <= PageCache::reserve_pages)`.
    ///
    /// # Safety-usable invariant
    ///
    /// Performs slice construction on `self.slots` only; never acquires a lock, blocks, yields,
    /// re-enables preemption, or calls external code.
    #[inline(always)]
    unsafe fn slots_slice_mut(
        &mut self,
        start: usize,
        len: usize,
    ) -> &mut [MaybeUninit<VmPagePtr>] {
        debug_assert!(len > 0);
        debug_assert!(start + len <= self.slots.len());
        // SAFETY: `start + len <= PageCache::reserve_pages == self.slots.len()` (without
        // overflow) keeps the range in bounds.
        unsafe { self.slots.get_unchecked_mut(start..start + len) }
    }
}

/// Per-CPU slot pairing preemption-guarded cache state with its refill mutex.
///
/// `#[repr(C)]` keeps the fast-path `state` (`available_pages`, `slots`, and
/// `random_should_wait_rng`) together in the first cache line, while `_align_fill`
/// places the slow-path `fill_lock` on the next cache line so releasing it from another CPU after
/// migration during refill does not bounce the hot cache line.
#[ksync::guarded]
#[repr(C)]
struct CpuCache {
    _align: CpuAlignMarker,
    // Safety invariant: While `PageCache` is shared (`&PageCache`), only accessed on the CPU whose
    // index matches this entry in `PageCache::per_cpu_caches` while preemption is continuously
    // disabled without blocking or yielding, outside interrupt context, and with at most one live
    // `CpuCacheGuard` per `PageCache` on that CPU. Under unique `&mut PageCache` ownership (or
    // drop), all entries may be accessed exclusively from the owning thread.
    state: UnsafeCell<CpuCacheState>,
    _align_fill: CpuAlignMarker,
    #[mutex]
    fill_lock: KMutex<TrackedMutex>,
}

zr::static_assert!(core::mem::align_of::<CpuCache>() == MAX_CACHE_LINE);
zr::static_assert!(core::mem::size_of::<CpuCacheState>() <= MAX_CACHE_LINE);
zr::static_assert!(core::mem::offset_of!(CpuCache, fill_lock) == MAX_CACHE_LINE);

impl CpuCache {
    fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            _align: CpuAlignMarker,
            state: UnsafeCell::new(CpuCacheState::new()),
            _align_fill: CpuAlignMarker,
            fill_lock <- KMutex::init(),
        })
    }
}

/// RAII guard providing exclusive mutable access to the current CPU's [`CpuCacheState`] by
/// disabling preemption for its lifetime.
///
/// This guard is `!Send` and `!Sync` via its raw-pointer phantom marker.
struct CpuCacheGuard<'a> {
    // Safety invariant: References the pinned, initialized `CpuCache` element in
    // `PageCache::per_cpu_caches` for the CPU on which `enter` disabled preemption; stays valid
    // and stationary for `'a`, and this guard owns one unmatched `preempt_disable()` increment on
    // that thread until `exit` or `Drop::drop`.
    entry: &'a CpuCache,
    // Covariant exclusive-access marker tying `entry.state` to `'a`; `*mut ()` enforces
    // `!Send + !Sync`.
    _marker: PhantomData<(&'a mut CpuCacheState, *mut ())>,
}

impl<'a> CpuCacheGuard<'a> {
    /// Disables preemption and binds exclusive access to the calling CPU's cache entry.
    ///
    /// Preemption remains disabled (by at least the increment held in the returned guard) until
    /// the returned `CpuCacheGuard` is dropped or consumed by [`Self::exit`].
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - This is called after per-CPU state and the current thread are initialized, and not from
    ///   interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`), with blocking allowed and no spinlocks held.
    /// - When the returned guard is dropped or exited via [`Self::exit`], either the current
    ///   thread is in `ThreadState::Running` with blocking allowed and holds no spinlock, thread
    ///   lock, local scheduler `queue_lock_`, or conflicting Rust reference to the current
    ///   `Thread` or `SchedulerState`, or an outer preemption- or eager-rescheduling-disable count
    ///   remains non-zero (so releasing this guard cannot flush a pending local preemption via
    ///   `scheduler::preempt`).
    /// - No other `CpuCacheGuard` for `cache` is live on the calling CPU.
    /// - While the returned guard is alive, execution does not block, yield, acquire a blocking
    ///   lock, or drop the preemption-disable increment held by this guard.
    #[inline]
    unsafe fn enter(cache: &'a PageCache) -> Self {
        debug_assert!(!crate::arch_rs::blocking_disallowed());
        debug_assert!(crate::arch_rs::ops::num_spinlocks_held() == 0);
        preempt_disable();
        // `PreemptionState::preempt_disable` increments the counter with a relaxed atomic RMW.
        // Emit a zero-instruction `SeqCst` compiler fence for formal StoreLoad ordering so
        // `curr_cpu_num()` and subsequent `CpuCacheState` loads cannot hoist ahead of the
        // disable-count update.
        compiler_fence(Ordering::SeqCst);
        let cpu = curr_cpu_num() as usize;
        let entry = &cache.per_cpu_caches[cpu];
        Self { entry, _marker: PhantomData }
    }

    #[inline]
    fn entry(&self) -> &'a CpuCache {
        self.entry
    }

    #[cfg(ktest)]
    #[inline]
    fn available_pages(&self) -> usize {
        let ptr = self.entry.state.get();
        // SAFETY: `ptr` comes from `UnsafeCell::get()` on `self.entry.state`, which was
        // initialized in place by `CpuCache::init`, so `ptr` is non-null, aligned for
        // `CpuCacheState` (and offset-0 `usize`), and points to an initialized `usize` field valid
        // for a `size_of::<usize>()` read for the `&self` borrow (bounded by `'a`). Borrowing
        // `&self` statically precludes any live `&mut CpuCacheState` from `state_mut(&mut self)`,
        // and because `CpuCacheGuard` is `!Send + !Sync`, preemption stays disabled on the
        // entering CPU, and `enter`'s caller guarantees non-interrupt context, no overlapping
        // `CpuCacheGuard` for the same `PageCache` on this CPU, and no blocking, yielding, or
        // preemption re-enablement, no concurrent write can race with this copy.
        unsafe { (*ptr).available_pages }
    }

    #[inline]
    fn state_mut(&mut self) -> &mut CpuCacheState {
        let ptr = self.entry.state.get();
        // SAFETY: `ptr` is obtained via `UnsafeCell::get()` from the initialized
        // `self.entry.state` and remains valid, aligned, and dereferenceable for the `&mut self`
        // borrow (bounded by `'a`). Because `CpuCacheGuard` is `!Send + !Sync`, preemption stays
        // disabled on the entering CPU since `self.entry` was chosen, and `enter`'s caller
        // guarantees non-interrupt context, no overlapping guard for the same `PageCache` on this
        // CPU, and no blocking, yielding, or preemption re-enablement, no aliasing reference can
        // exist.
        unsafe { &mut *ptr }
    }

    /// Releases the guard by value without taking `&mut self` (avoiding cold-edge `drop_glue`
    /// calls that reserve a SafeStack slot and inhibit tail calls on x64).
    #[inline(always)]
    fn exit(self) {
        compiler_fence(Ordering::Release);
        core::mem::forget(self);
        // SAFETY: Balances `enter`'s `preempt_disable()` on the same thread; `forget` suppresses
        // `Drop`, and `enter`'s drop/exit flush-context precondition discharges
        // `scheduler::preempt`'s obligation if decrementing triggers a local preemption flush.
        unsafe { preempt_reenable() };
    }
}

impl Drop for CpuCacheGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // `PreemptionState::preempt_reenable` uses a relaxed atomic decrement before checking
        // pending preemptions; ensure all `CpuCacheState` accesses complete before preemption can
        // be re-enabled.
        compiler_fence(Ordering::Release);
        // SAFETY: Balances `enter`'s `preempt_disable()` on the same thread, and `enter`'s
        // drop/exit flush-context precondition discharges `scheduler::preempt`'s obligation if
        // decrementing triggers a local preemption flush.
        unsafe { preempt_reenable() };
    }
}

/// `PageCache` provides a front end to the PMM that reserves a given number of pages in per-CPU
/// LIFO pointer arrays to reduce contention on the PMM and avoid intrusive list pointer chasing.
///
/// Per-CPU cache entries are synchronized by disabling preemption rather than taking a per-CPU
/// cache mutex; a per-CPU `fill_lock` is only acquired on the refill slow path to cap concurrent
/// PMM refills to the number of CPUs. Because hardware interrupts remain enabled while touching a
/// cache entry, `PageCache` must only be used from thread context where blocking is allowed (never
/// from interrupt context, including early/late interrupt entry/exit outside
/// `int_handler_start`/`int_handler_finish`).
///
/// TODO(https://fxbug.dev/42147478): Add support for KASAN.
/// TODO(https://fxbug.dev/42147480): Flush page caches when CPUs go offline.
pub struct PageCache {
    per_cpu_caches: Pin<Box<[CpuCache]>>,
    reserve_pages: usize,
}

// SAFETY: Transferring a `PageCache` by value requires exclusive ownership, so no `CpuCacheGuard`
// or `fill_lock` guard borrowing it can be live (including for fresh instances). Every scalar and
// marker field (`reserve_pages: usize`, `available_pages: usize`, `CpuAlignMarker`) is `Send`,
// each `Option<SmallRng>` is `Send`, each `fill_lock: KMutex<TrackedMutex>` is unlocked, and each
// cached `VmPagePtr` (held in its CPU's owned `slots` array) is owned and thread-agnostic.
// `Drop::drop` frees cached pages via `pmm::free_list`, and the `slots` arrays and
// `per_cpu_caches` are released via `kalloc::DefaultAllocator`, both safe from any thread.
unsafe impl Send for PageCache {}

// SAFETY: Across shared `&PageCache` references, `reserve_pages` and the `per_cpu_caches` slice
// metadata are immutable after `PageCache::new`; each `CpuCache::fill_lock` (`KMutex`) provides its
// own cross-thread synchronization; and each CPU's `CpuCache::state` (including its owned `slots`
// array) is accessed only via `CpuCacheGuard` under the non-interrupt thread-context contract of
// `alloc_page`, `allocate_page`, `alloc`, `allocate`, `free_page`, `free_pages`, `free`,
// `#[cfg(ktest)] available_pages`, and intra-module `#[cfg(ktest)]` `CpuCacheGuard::enter` calls
// (plus post-join reads of `available_pages` on a stack-local `PageCache` in `mod tests` after
// every resumed worker thread has been joined), ensuring no unsynchronized concurrent access.
unsafe impl Sync for PageCache {}

impl Drop for PageCache {
    fn drop(&mut self) {
        if self.reserve_pages > 0 {
            stack_pin_init!(let to_free = PageList::new());
            let mut list = to_free.list_mut();
            // SAFETY: We only access each element's `Unpin` `state` field via `&mut self` during
            // drop and never move any `CpuCache` out of the pinned array.
            let caches = unsafe { self.per_cpu_caches.as_mut().get_unchecked_mut() };
            for entry in caches.iter_mut() {
                let state = entry.state.get_mut();
                let available = state.available_pages;
                state.available_pages = 0;
                if available == 0 {
                    continue;
                }
                debug_assert!(available <= self.reserve_pages);
                // SAFETY: `0 < available <= self.reserve_pages == state.slots.len()`.
                let cached = unsafe { state.slots_slice_mut(0, available) };
                for slot in cached {
                    // SAFETY: Each slot in `0..available` holds an initialized, distinct,
                    // unlinked, exclusively owned `CACHE`-state `VmPagePtr`, and `available_pages`
                    // was zeroed above so it is read once.
                    let page = unsafe { (*slot).assume_init() };
                    // SAFETY: `page` is a valid, unlinked, exclusively owned `CACHE`-state
                    // `VmPagePtr` whose ownership transfers into `list` (`pmm::free_list` accepts
                    // `CACHE`-state pages).
                    unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
                }
            }
        }
    }
}

impl PageCache {
    /// Creates a new page cache with the given number of reserve pages per CPU.
    /// Filling the per-CPU page caches is deferred until the first allocation request.
    pub fn new(reserve_pages: usize) -> Result<Self, Status> {
        let cpu_count = PerCpu::processor_count();
        debug_assert!(cpu_count != 0);

        let entries = Box::<[CpuCache]>::try_pin_init_slice(cpu_count, CpuCache::init)
            .map_err(|_| Status::NO_MEMORY)?;
        let mut cache = Self { per_cpu_caches: entries, reserve_pages };
        if reserve_pages > 0 {
            // SAFETY: We only replace each element's `Unpin` `state.slots` field via unique
            // ownership and never move any `CpuCache` out of the pinned array.
            let caches = unsafe { cache.per_cpu_caches.as_mut().get_unchecked_mut() };
            for entry in caches.iter_mut() {
                // On failure, `cache` is dropped with every CPU's `available_pages == 0`, so no
                // slot is read.
                entry.state.get_mut().slots =
                    Box::<[VmPagePtr]>::try_new_uninit_slice(reserve_pages)
                        .map_err(|_| Status::NO_MEMORY)?;
            }
        }
        Ok(cache)
    }

    /// Returns the number of reserve pages per CPU configured for this cache.
    #[cfg(ktest)]
    pub fn reserve_pages(&self) -> usize {
        self.reserve_pages
    }

    /// Seeds the per-CPU PRNG state used to randomly return `Status::SHOULD_WAIT`
    /// on waitable allocations.
    pub fn seed_random_should_wait(&mut self) {
        assert!(!self.per_cpu_caches.is_empty());
        // SAFETY: We only update each element's `Unpin` `state.random_should_wait_rng` field via
        // `&mut self` and never move any `CpuCache` out of the pinned array.
        let caches = unsafe { self.per_cpu_caches.as_mut().get_unchecked_mut() };
        for entry in caches.iter_mut() {
            let mut seed = [0u8; 32];
            global_prng::draw(&mut seed);
            let rng = SmallRng::from_seed(seed);
            entry.state.get_mut().random_should_wait_rng = Some(rng);
        }
    }

    /// Returns the number of pages currently cached on the calling CPU.
    ///
    /// Callers expecting a stable reading across adjacent operations must stay pinned to one CPU
    /// (and disable preemption if other threads may access that CPU's cache).
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - Per-CPU state and the current thread are initialized, and the call is not made from
    ///   interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`), with blocking allowed and no spinlocks held.
    /// - Either the current thread is in `ThreadState::Running` with blocking allowed and holds no
    ///   spinlock, thread lock, local scheduler `queue_lock_`, or conflicting Rust reference to
    ///   the current `Thread` or `SchedulerState`, or preemption or eager rescheduling is already
    ///   disabled (so releasing the internal preemption guard cannot flush a pending local
    ///   preemption via `scheduler::preempt`).
    /// - No live `CpuCacheGuard` for `self` exists on the calling CPU (only relevant within the
    ///   `page_cache` module, as `CpuCacheGuard` is private).
    ///
    /// # Panics
    ///
    /// Panics if releasing the internal preemption guard flushes a pending local preemption while
    /// a `ChainLockTransaction` is active, or if the calling CPU index is out of bounds for
    /// `self.per_cpu_caches`.
    #[cfg(ktest)]
    pub unsafe fn available_pages(&self) -> usize {
        debug_assert!(!self.per_cpu_caches.is_empty());
        // SAFETY: Initialization, non-interrupt, and preemption-reenable flush-context
        // preconditions are forwarded from `PageCache::available_pages`. Exclusivity holds because
        // `CpuCacheGuard` is private to this module, no `PageCache` method invokes external code
        // while holding one, and intra-module callers discharge the `# Safety` clause above.
        // Reading `available_pages` does not lock, block, yield, or re-enable preemption.
        let guard = unsafe { CpuCacheGuard::enter(self) };
        let available = guard.available_pages();
        guard.exit();
        available
    }

    /// Allocates a single unlinked, non-loaned `ALLOC`-state page with `alloc_flags = 0`.
    ///
    /// # Safety
    ///
    /// - Same context and exclusivity requirements as [`Self::allocate`].
    /// - **Postcondition:** On `Ok(page)`, `page` is a valid, exclusively owned, unlinked,
    ///   non-loaned `VmPagePtr` in `VmPageState::ALLOC`.
    #[inline]
    pub unsafe fn alloc_page(&self) -> Result<VmPagePtr, Status> {
        // SAFETY: Preconditions are forwarded directly from `PageCache::alloc_page`.
        unsafe { self.allocate_page(0) }
    }

    /// Allocates a single unlinked, non-loaned `ALLOC`-state page, falling back to the PMM if the
    /// current CPU's cache is empty.
    ///
    /// Delegates to a `Result<VmPagePtr, Status64>` helper so the out-of-line fast path returns in
    /// two registers (`ScalarPair`) with zero caller SafeStack spill.
    ///
    /// # Safety
    ///
    /// - Same context and exclusivity requirements as [`Self::allocate`].
    /// - **Postcondition:** On `Ok(page)`, `page` is a valid, exclusively owned, unlinked,
    ///   non-loaned `VmPagePtr` in `VmPageState::ALLOC`.
    #[inline]
    pub unsafe fn allocate_page(&self, alloc_flags: u32) -> Result<VmPagePtr, Status> {
        // SAFETY: Preconditions are forwarded directly from `PageCache::allocate_page`.
        unsafe { self.allocate_page_raw(alloc_flags) }.map_err(Status::from)
    }

    /// Out-of-line register-return single-page allocation fast path backing
    /// [`Self::allocate_page`].
    ///
    /// # Safety
    ///
    /// - Same context and exclusivity requirements as [`Self::allocate`].
    /// - **Postcondition:** On `Ok(page)`, `page` is a valid, exclusively owned, unlinked,
    ///   non-loaned `VmPagePtr` in `VmPageState::ALLOC`.
    unsafe fn allocate_page_raw(&self, alloc_flags: u32) -> Result<VmPagePtr, Status64> {
        enum FastPageOutcome<'a> {
            Done(Result<VmPagePtr, Status64>),
            Miss(&'a CpuCache),
        }

        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::AllocatePage",
            "alloc_flags" => alloc_flags
        );
        debug_assert!(current_memory_allocation_state_is_enabled());
        debug_assert!(!self.per_cpu_caches.is_empty());

        let outcome = {
            // SAFETY: Context and exclusivity preconditions are forwarded from
            // `PageCache::allocate_page_raw`; only `should_inject_wait`, `pop_slot`,
            // `set_state_from`, and kcounter updates run here (no locking, blocking, yielding, or
            // preemption re-enablement).
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            let entry = guard.entry();
            let state = guard.state_mut();
            let outcome = 'fast: {
                if let Some(rng) = state.random_should_wait_rng.as_mut()
                    && (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                    && Self::should_inject_wait(rng)
                {
                    break 'fast FastPageOutcome::Done(Err(Status::SHOULD_WAIT.into()));
                }
                let available = state.available_pages;
                if available > 0 {
                    let new_available = available - 1;
                    state.available_pages = new_available;
                    // SAFETY: `new_available < available <= self.reserve_pages ==
                    // state.slots.len()`, and lowering `available_pages` above transfers unique
                    // ownership out of this slot.
                    let page = unsafe { state.pop_slot(new_available) };
                    // SAFETY: `page` came from a valid initialized cache slot, is exclusively
                    // owned here, and holds `VmPageState::CACHE` by `CpuCacheState`'s invariant.
                    unsafe { page.as_ref().set_state_from(VmPageState::CACHE, VmPageState::ALLOC) };
                    count_hit_pages(1);
                    FastPageOutcome::Done(Ok(page))
                } else {
                    core::hint::cold_path();
                    FastPageOutcome::Miss(entry)
                }
            };
            guard.exit();
            outcome
        };

        match outcome {
            FastPageOutcome::Done(result) => result,
            FastPageOutcome::Miss(initial_entry) => {
                core::hint::cold_path();
                // SAFETY: Context preconditions are forwarded from `PageCache::allocate_page_raw`,
                // `guard` has exited, and `initial_entry` is an entry in `self.per_cpu_caches`
                // whose private `fill_lock` is not held by this thread.
                unsafe { self.allocate_page_and_fill_cache(initial_entry, alloc_flags) }
            }
        }
    }

    /// Outlined slow path for [`Self::allocate_page_raw`] so the 1-slot `MaybeUninit<VmPagePtr>`
    /// buffer does not allocate a SafeStack frame on cache hits.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::allocate_pages_and_fill_cache`] (without `out`).
    #[cold]
    #[inline(never)]
    unsafe fn allocate_page_and_fill_cache(
        &self,
        initial_entry: &CpuCache,
        alloc_flags: u32,
    ) -> Result<VmPagePtr, Status64> {
        let mut slot = MaybeUninit::<VmPagePtr>::uninit();
        // SAFETY: Preconditions are forwarded from `allocate_page_and_fill_cache`, and
        // `slice::from_mut(&mut slot)` has length 1 (non-empty).
        unsafe {
            self.allocate_pages_and_fill_cache(
                initial_entry,
                slice::from_mut(&mut slot),
                alloc_flags,
            )
        }
        .map_err(Status64::from)?;
        // SAFETY: By `allocate_pages_and_fill_cache`'s postcondition, `slot` is initialized with a
        // valid, exclusively owned, unlinked, non-loaned `ALLOC`-state `VmPagePtr`.
        Ok(unsafe { slot.assume_init() })
    }

    /// Allocates `out.len()` unlinked, non-loaned `ALLOC`-state pages into `out` with
    /// `alloc_flags = 0`. Returns `Ok(())` immediately if `out` is empty.
    ///
    /// Keeping `Result<(), Status>` (instead of returning `Result<&mut [VmPagePtr], Status>`)
    /// returns a single 32-bit niche scalar in a register rather than a 24-byte hidden `sret`.
    ///
    /// # Safety
    ///
    /// - Same context and exclusivity requirements as [`Self::allocate`].
    /// - **Postcondition:** On `Ok(())`, every element of `out` is initialized with a distinct,
    ///   valid, exclusively owned, unlinked, non-loaned `VmPagePtr` in `VmPageState::ALLOC`. On
    ///   `Err`, no page ownership is transferred into `out`.
    #[inline]
    pub unsafe fn alloc(&self, out: &mut [MaybeUninit<VmPagePtr>]) -> Result<(), Status> {
        // SAFETY: Preconditions are forwarded directly from `PageCache::alloc`.
        unsafe { self.allocate(out, 0) }
    }

    /// Allocates `out.len()` unlinked, non-loaned `ALLOC`-state pages into `out`, falling back to
    /// the PMM if the current CPU's cache is insufficient. Returns `Ok(())` immediately if `out`
    /// is empty without entering `CpuCacheGuard` or injecting `Status::SHOULD_WAIT`.
    ///
    /// # Safety
    ///
    /// - Per-CPU state and the current thread must be initialized, and the call must not be made
    ///   from interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`).
    /// - Thread context must allow blocking (the refill/overflow slow paths may acquire
    ///   `fill_lock` and call into the PMM), with no spinlocks held.
    /// - Either the current thread is in `ThreadState::Running` with blocking allowed and holds no
    ///   thread lock, local scheduler `queue_lock_`, or conflicting Rust reference to the current
    ///   `Thread` or `SchedulerState`, or an outer preemption- or eager-rescheduling-disable count
    ///   remains non-zero for the duration of the call (so releasing internal preemption guards
    ///   cannot flush a pending local preemption via `scheduler::preempt`).
    /// - No live `CpuCacheGuard` for `self` exists on the calling CPU (only relevant within the
    ///   `page_cache` module, as `CpuCacheGuard` is private).
    /// - **Postcondition:** On `Ok(())`, every element of `out` is initialized with a distinct,
    ///   valid, exclusively owned, unlinked, non-loaned `VmPagePtr` in `VmPageState::ALLOC`. On
    ///   `Err`, no page ownership is transferred into `out`.
    pub unsafe fn allocate(
        &self,
        out: &mut [MaybeUninit<VmPagePtr>],
        alloc_flags: u32,
    ) -> Result<(), Status> {
        enum FastAllocOutcome<'a> {
            Done(Result<(), Status>),
            Miss(&'a CpuCache),
        }

        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::Allocate",
            "page_count" => out.len() as u64,
            "alloc_flags" => alloc_flags
        );
        debug_assert!(current_memory_allocation_state_is_enabled());
        debug_assert!(!self.per_cpu_caches.is_empty());
        if out.is_empty() {
            core::hint::cold_path();
            return Ok(());
        }

        // Use a single-exit block and by-value `exit(self)` so `CpuCacheGuard` releases preemption
        // without taking `&mut self` (avoiding SafeStack spills and enabling a tail call to the
        // slow path).
        let outcome = {
            // SAFETY: Context and exclusivity preconditions are forwarded from
            // `PageCache::allocate`. `should_inject_wait` and `allocate_cache_pages` uphold their
            // safety-usable invariants (no locking, blocking, yielding, or preemption
            // re-enablement).
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            let entry = guard.entry();
            let state = guard.state_mut();
            let outcome = 'fast: {
                // Use a let-chain without an extra `core::hint::cold_path()` (`should_inject_wait`
                // is already `#[cold] #[inline(never)]`) so LLVM emits a straight-line test
                // sequence rather than a boolean phi diamond when `ALLOC_FLAG_CAN_WAIT` is set.
                if let Some(rng) = state.random_should_wait_rng.as_mut()
                    && (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                    && Self::should_inject_wait(rng)
                {
                    break 'fast FastAllocOutcome::Done(Err(Status::SHOULD_WAIT));
                }
                if out.len() <= state.available_pages {
                    // SAFETY: Checked `0 < out.len() <= state.available_pages` above.
                    unsafe { Self::allocate_cache_pages(state, out) };
                    FastAllocOutcome::Done(Ok(()))
                } else {
                    core::hint::cold_path();
                    FastAllocOutcome::Miss(entry)
                }
            };
            guard.exit();
            outcome
        };

        match outcome {
            FastAllocOutcome::Done(result) => result,
            FastAllocOutcome::Miss(initial_entry) => {
                core::hint::cold_path();
                // SAFETY: Context preconditions are forwarded from `PageCache::allocate`, `guard`
                // has exited, `initial_entry` is an entry in `self.per_cpu_caches` whose private
                // `fill_lock` is not held by this thread (never held across external calls or
                // re-entered inside `page_cache`), and `out` is non-empty (returned early above
                // otherwise).
                unsafe { self.allocate_pages_and_fill_cache(initial_entry, out, alloc_flags) }
            }
        }
    }

    /// Frees a single page back to the calling CPU's cache, returning it directly to the PMM if
    /// the cache is already at `reserve_pages`.
    ///
    /// Taking `page` by value avoids caller SafeStack slice spills and preserves tail calls from
    /// single-page wrappers (such as `VmCowPages::free_page` and `BufferChain::free`).
    ///
    /// # Safety
    ///
    /// - The caller must transfer exclusive ownership of `page` (and must not use it afterwards);
    ///   it must be a valid allocated, non-loaned PMM page that is not in any page queue or
    ///   intrusive list.
    /// - The caller must satisfy the thread-context and exclusivity preconditions of
    ///   [`Self::allocate`].
    pub unsafe fn free_page(&self, page: VmPagePtr) {
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_ENABLED, "kernel:sched", "PageCache::FreePage");
        debug_assert!(!self.per_cpu_caches.is_empty());
        // SAFETY: Caller guarantees `page` is a valid, exclusively owned PMM page.
        debug_assert!(unsafe { !page.as_ref().is_loaned() });
        // SAFETY: Caller guarantees `page` is exclusively owned and not in any container, so no
        // concurrent list writer races with inspecting `queue_node`.
        debug_assert!(unsafe { !(*page.as_ref().queue_node.get()).in_container() });

        let cached = {
            // SAFETY: Context and exclusivity preconditions are forwarded from
            // `PageCache::free_page`, and only page-state, slot, and kcounter updates run here.
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            let state = guard.state_mut();
            let start = state.available_pages;
            debug_assert!(start <= self.reserve_pages);
            let cached = if start < self.reserve_pages {
                // SAFETY: Caller transfers exclusive ownership of a valid allocated PMM page
                // (which may be in any allocated state such as `ALLOC`, `OBJECT`, `MMU`, or
                // `IPC`); it is unlinked and non-loaned, so it may be cached in `CACHE`.
                unsafe { page.as_ref().set_state(VmPageState::CACHE) };
                // SAFETY: `start < self.reserve_pages == state.slots.len()`.
                unsafe { state.write_slot(start, page) };
                state.available_pages = start + 1;
                count_return_pages(1);
                true
            } else {
                core::hint::cold_path();
                false
            };
            guard.exit();
            cached
        };

        if !cached {
            core::hint::cold_path();
            count_free_pages(1);
            // SAFETY: Caller transferred exclusive ownership of a valid allocated, non-loaned,
            // unlinked PMM page that did not fit in the per-CPU cache.
            unsafe { pmm::free_page(page) };
        }
    }

    /// Frees every page in `pages` back to the calling CPU's cache, returning any pages that do
    /// not fit within `reserve_pages` directly to the PMM. Returns immediately if `pages` is empty.
    ///
    /// # Safety
    ///
    /// - The caller must transfer exclusive ownership of every page in `pages` (and must not use
    ///   them afterwards); each must be a distinct, valid allocated, non-loaned PMM page that is
    ///   not in any page queue or intrusive list.
    /// - The caller must satisfy the thread-context and exclusivity preconditions of
    ///   [`Self::allocate`].
    pub unsafe fn free_pages(&self, pages: &[VmPagePtr]) {
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::FreePages",
            "page_count" => pages.len() as u64
        );
        debug_assert!(!self.per_cpu_caches.is_empty());
        if pages.is_empty() {
            core::hint::cold_path();
            return;
        }
        for page in pages {
            // SAFETY: Caller guarantees `page` is a valid, exclusively owned PMM page.
            debug_assert!(unsafe { !page.as_ref().is_loaned() });
            // SAFETY: Caller guarantees `page` is exclusively owned and not in any container, so
            // no concurrent list writer races with inspecting `queue_node`.
            debug_assert!(unsafe { !(*page.as_ref().queue_node.get()).in_container() });
        }

        let cached = {
            // SAFETY: Context and exclusivity preconditions are forwarded from
            // `PageCache::free_pages`, and only page-state, slot, and kcounter updates run here.
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            let state = guard.state_mut();
            let start = state.available_pages;
            debug_assert!(start <= self.reserve_pages);
            let headroom = self.reserve_pages - start;
            let count = if headroom > 0 {
                let count = pages.len().min(headroom);
                // Pages may arrive in any allocated state, typically homogeneous or grouped in a
                // few runs (e.g., `IPC` then `ALLOC` from `BufferChain::free`). `batch_set_state`
                // uses a register-only run batcher so `free_pages` stays 0B SafeStack and can
                // tail-call `free_excess_pages`.
                let mut batch = VmPage::batch_set_state(VmPageState::CACHE);
                // SAFETY: `0 < count <= headroom`, so
                // `start + count <= self.reserve_pages == state.slots.len()` without overflow.
                let vacant = unsafe { state.slots_slice_mut(start, count) };
                for (slot, &page) in vacant.iter_mut().zip(pages) {
                    // SAFETY: Caller transfers exclusive ownership of a valid allocated PMM page
                    // (which may be in any allocated state such as `ALLOC`, `OBJECT`, `MMU`, or
                    // `IPC`); it is unlinked and non-loaned, so it may be cached in `CACHE`.
                    unsafe { batch.set_state(page.as_ref()) };
                    slot.write(page);
                }
                // Flush while preemption is still disabled so the counts land on this CPU.
                batch.finish();
                state.available_pages = start + count;
                count_return_pages(count);
                count
            } else {
                core::hint::cold_path();
                0
            };
            guard.exit();
            count
        };

        let excess = &pages[cached..];
        if !excess.is_empty() {
            core::hint::cold_path();
            count_free_pages(excess.len());
            // SAFETY: Caller transferred exclusive ownership of these distinct, valid allocated,
            // non-loaned, unlinked PMM pages, which did not fit in the per-CPU cache.
            unsafe { Self::free_excess_pages(excess) };
        }
    }

    /// Returns `pages` directly to the PMM in a single batch.
    ///
    /// # Safety
    ///
    /// The caller must transfer exclusive ownership of every page in `pages`; each must be a
    /// distinct, valid allocated, non-loaned PMM page that is not in any page queue or list.
    #[cold]
    #[inline(never)]
    unsafe fn free_excess_pages(pages: &[VmPagePtr]) {
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        for page in pages {
            // SAFETY: Caller guarantees each distinct `page` is not in any list.
            unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
        }
        // SAFETY: `list` holds exclusively owned, valid allocated, non-loaned PMM pages.
        unsafe { pmm::free_list(list) };
    }

    /// Frees every page in `pages` back to the calling CPU's cache, returning excess pages to the
    /// PMM and leaving `pages` empty.
    ///
    /// # Safety
    ///
    /// - The caller must transfer exclusive ownership of every page in `pages`, and each must be a
    ///   valid allocated, non-loaned PMM page that is not in any page queue.
    /// - The caller must satisfy the thread-context and exclusivity preconditions of
    ///   [`Self::allocate`].
    /// - **Postcondition:** `pages` is empty upon return.
    pub unsafe fn free(&self, mut pages: Pin<&mut VmPageDoublyLinkedList>) {
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_ENABLED, "kernel:sched", "PageCache::Free");
        debug_assert!(!self.per_cpu_caches.is_empty());

        if pages.is_empty() {
            core::hint::cold_path();
            return;
        }
        let has_excess = {
            // SAFETY: Context and exclusivity preconditions are forwarded from
            // `PageCache::free`, and `free_entry` upholds its safety-usable invariant (no
            // locking, blocking, yielding, or preemption re-enablement).
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            // SAFETY: `guard.state_mut()` belongs to `self.per_cpu_caches`, and caller
            // transfers exclusive ownership of valid, non-loaned allocated PMM pages that are
            // not in any page queue.
            let has_excess = unsafe { self.free_entry(guard.state_mut(), pages.as_mut()) };
            guard.exit();
            has_excess
        };
        if has_excess {
            core::hint::cold_path();
            // Count excess outside `CpuCacheGuard` so preemption disable stays bounded by
            // `O(reserve_pages)`. `count_free_pages` is a best-effort per-CPU counter.
            let mut free_count = 0;
            for page in pages.iter() {
                debug_assert!(!page.is_loaned());
                free_count += 1;
            }
            count_free_pages(free_count);
            // SAFETY: Remaining pages in `pages` are valid, exclusively owned, non-loaned
            // allocated PMM pages that did not fit in the per-CPU cache.
            unsafe { pmm::free_list(pages) };
        }
    }

    /// Returns `true` for 10% of waitable allocations when debug random-wait injection is enabled.
    ///
    /// Outlined to keep the PRNG step and rejection loop off the fast allocation paths.
    ///
    /// # Safety-usable invariant
    ///
    /// Executes only in-memory arithmetic on `rng`; never acquires a lock, blocks, yields,
    /// re-enables preemption, or re-enters `PageCache`.
    #[cold]
    #[inline(never)]
    fn should_inject_wait(rng: &mut SmallRng) -> bool {
        rng.random_range(0u32..10) == 0
    }

    /// Pops the top `out.len()` cached pages from `state` into `out` and transitions their state
    /// from `CACHE` to `ALLOC` with a single batched `vm_page_counts` update.
    ///
    /// # Safety
    ///
    /// - `0 < out.len() <= state.available_pages`.
    /// - **Postcondition:** Every element of `out` is initialized with a distinct, valid,
    ///   exclusively owned, unlinked, non-loaned `VmPagePtr` in `VmPageState::ALLOC`.
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, `out`, `VmPage::state_priv`, per-CPU `vm_page_counts`, and
    /// per-CPU kcounters; never acquires a lock, blocks, yields, re-enables preemption, or
    /// re-enters `PageCache`.
    #[inline(always)]
    unsafe fn allocate_cache_pages(state: &mut CpuCacheState, out: &mut [MaybeUninit<VmPagePtr>]) {
        let requested = out.len();
        let available = state.available_pages;
        debug_assert!(requested > 0);
        debug_assert!(requested <= available);

        let new_available = available - requested;
        state.available_pages = new_available;
        let mut batch = VmPage::batch_set_state(VmPageState::ALLOC);
        // SAFETY: `requested > 0` and `new_available + requested == available <=
        // PageCache::reserve_pages == state.slots.len()`.
        let src = unsafe { state.slots_slice_mut(new_available, requested) };
        for (slot, dst) in src.iter().zip(out.iter_mut()) {
            // SAFETY: `slot` lies in `new_available..available`, so it holds an initialized
            // `CACHE`-state `VmPagePtr`, and storing `new_available` above transfers unique
            // ownership out of the cache so it is read once. Copying `*slot` avoids
            // `assume_init_read()`'s per-iteration debug alignment check.
            let page = unsafe { (*slot).assume_init() };
            // SAFETY: `page` came from a valid initialized cache slot.
            let page_ref = unsafe { page.as_ref() };
            debug_assert!(page_ref.state() == VmPageState::CACHE);
            // SAFETY: `page_ref` is exclusively owned (no concurrent writer).
            unsafe { batch.set_state(page_ref) };
            dst.write(page);
        }

        batch.finish();
        count_hit_pages(requested);
    }

    /// Moves pages from `page_list` into `state.slots` up to `self.reserve_pages`, leaving any
    /// excess in `page_list` and returning whether `page_list` remains non-empty.
    ///
    /// # Safety
    ///
    /// - `state` must belong to an entry in `self.per_cpu_caches`.
    /// - Caller must transfer exclusive ownership of every page in `page_list`; each must be a
    ///   valid allocated, non-loaned PMM page that is not in any page queue.
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, `page_list`, `VmPage::state_priv`, per-CPU `vm_page_counts`, and
    /// per-CPU kcounters; never acquires a lock, blocks, yields, re-enables preemption, or
    /// re-enters `PageCache`.
    unsafe fn free_entry(
        &self,
        state: &mut CpuCacheState,
        mut page_list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> bool {
        let start = state.available_pages;
        debug_assert!(start <= self.reserve_pages);
        let headroom = self.reserve_pages - start;
        if headroom > 0 {
            let mut return_count = 0;
            let mut batch = VmPage::batch_set_state(VmPageState::CACHE);
            // SAFETY: `headroom > 0` and `start + headroom == self.reserve_pages ==
            // state.slots.len()`.
            let vacant = unsafe { state.slots_slice_mut(start, headroom) };
            for slot in vacant {
                let Some(page) = page_list.as_mut().pop_front() else {
                    break;
                };
                // SAFETY: `page` was just unlinked from `page_list` and caller transfers exclusive
                // ownership of valid, non-loaned allocated PMM pages.
                let page_ref = unsafe { page.as_ref() };
                debug_assert!(!page_ref.is_loaned());
                // SAFETY: Caller transfers exclusive ownership of a valid allocated PMM page;
                // transitions its state to `VmPageState::CACHE` while owned between lists.
                unsafe { batch.set_state(page_ref) };
                slot.write(VmPagePtr::new(page));
                return_count += 1;
            }
            batch.finish();
            if return_count > 0 {
                state.available_pages = start + return_count;
                count_return_pages(return_count);
            }
        } else {
            core::hint::cold_path();
        }

        !page_list.is_empty()
    }

    /// Moves freshly allocated `ALLOC`-state pages from `alloc_list` into `state.slots` up to
    /// `self.reserve_pages`, batching their `ALLOC -> CACHE` counter update and returning the
    /// number of cached pages.
    ///
    /// # Safety
    ///
    /// - `state` must belong to an entry in `self.per_cpu_caches`.
    /// - Caller must transfer exclusive ownership of every page in `alloc_list`; each must be a
    ///   valid, non-loaned `ALLOC`-state PMM page that is not in any page queue.
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, `alloc_list`, `VmPage::state_priv`, and per-CPU `vm_page_counts`;
    /// never acquires a lock, blocks, yields, re-enables preemption, or re-enters `PageCache`.
    #[inline]
    unsafe fn cache_alloc_pages(
        &self,
        state: &mut CpuCacheState,
        mut alloc_list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> usize {
        let start = state.available_pages;
        debug_assert!(start <= self.reserve_pages);
        let headroom = self.reserve_pages - start;
        let mut added = 0;
        if headroom > 0 {
            let mut batch = VmPage::batch_set_state(VmPageState::CACHE);
            // SAFETY: `headroom > 0` and `start + headroom == self.reserve_pages ==
            // state.slots.len()`.
            let vacant = unsafe { state.slots_slice_mut(start, headroom) };
            for slot in vacant {
                let Some(page) = alloc_list.as_mut().pop_front() else {
                    break;
                };
                // SAFETY: `page` was just unlinked from `alloc_list` and caller transfers
                // exclusive ownership of valid, non-loaned `ALLOC`-state PMM pages.
                let page_ref = unsafe { page.as_ref() };
                debug_assert!(page_ref.state() == VmPageState::ALLOC);
                // SAFETY: `page_ref` is serialized by exclusive ownership.
                unsafe { batch.set_state(page_ref) };
                slot.write(VmPagePtr::new(page));
                added += 1;
            }
            batch.finish();
            if added > 0 {
                state.available_pages = start + added;
            }
        }
        added
    }

    #[cold]
    #[inline(never)]
    fn alloc_pages_one_by_one(
        pages: NonZeroUsize,
        alloc_flags: u32,
        mut page_list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> Result<(), Status> {
        let mut pages = pages.get();
        while pages > 0 {
            match pmm::alloc_page(alloc_flags) {
                Ok((page, _pa)) => {
                    // SAFETY: `page` was just allocated from the PMM and is not in any list.
                    unsafe { page_list.as_mut().push_back_raw(page.as_non_null()) };
                    pages -= 1;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// # Safety
    ///
    /// - The caller must satisfy [`Self::allocate`]'s context and exclusivity preconditions
    ///   (with no `CpuCacheGuard` for `self` live on the calling CPU).
    /// - `initial_entry` must refer to an entry in `self.per_cpu_caches`, and the calling thread
    ///   must not already hold `initial_entry.fill_lock`.
    /// - `out` must be non-empty (`!out.is_empty()`).
    /// - **Postcondition:** On `Ok(())`, every element of `out` is initialized with a distinct,
    ///   valid, exclusively owned, unlinked, non-loaned `VmPagePtr` in `VmPageState::ALLOC`. On
    ///   `Err`, no page ownership is transferred into `out`.
    #[cold]
    #[inline(never)]
    unsafe fn allocate_pages_and_fill_cache(
        &self,
        initial_entry: &CpuCache,
        out: &mut [MaybeUninit<VmPagePtr>],
        alloc_flags: u32,
    ) -> Result<(), Status> {
        enum PreFillOutcome {
            Satisfied,
            Overflow,
            NeedAlloc(NonZeroUsize),
        }

        let requested = out.len();
        debug_assert!(requested > 0);
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::AllocatePagesAndFillCache",
            "requested_pages" => requested as u64,
            "alloc_flags" => alloc_flags
        );

        // Keep `page_list` outside the `fill_lock` block so any surplus PMM pages are structurally
        // guaranteed to be freed after both `CpuCacheGuard` and `fill_lock` have exited scope.
        stack_pin_init!(let page_list = PageList::new());

        {
            // Cap the number of threads concurrently refilling from the PMM to the number of CPUs
            // so mass contention cannot trigger unbounded simultaneous refill allocations and OOM.
            // If this thread migrates to another CPU before or during the PMM allocation it keeps
            // holding `initial_entry`'s `fill_lock` while refilling its new CPU's cache; that is
            // safe because mutual exclusion on each `CpuCacheState` comes from `CpuCacheGuard`,
            // not `fill_lock`.
            ksync::lock!(initial_entry.lock_fill_lock());

            // Re-check whichever CPU's cache we are now running on after acquiring `fill_lock`,
            // then drop `guard` before returning or calling into the PMM.
            let pre_fill = {
                // SAFETY: Context preconditions are forwarded from the caller (`initial_entry`'s
                // `fill_lock` is a blocking `KMutex`, not a spinlock, thread lock, or local
                // scheduler `queue_lock_`, and borrows neither `Thread` nor `SchedulerState`), no
                // other `CpuCacheGuard` for `self` is live on this CPU, and `allocate_cache_pages`
                // upholds its safety-usable invariant.
                let mut guard = unsafe { CpuCacheGuard::enter(self) };
                let state = guard.state_mut();
                let available = state.available_pages;
                let outcome = if requested <= available {
                    // SAFETY: Caller guarantees `requested > 0`, and `requested <= available`.
                    unsafe { Self::allocate_cache_pages(state, out) };
                    PreFillOutcome::Satisfied
                } else {
                    let requested_nz = NonZeroUsize::new(requested).expect("requested > available");
                    let refill_pages = self.reserve_pages.saturating_sub(available);
                    match requested_nz.checked_add(refill_pages) {
                        Some(total_pages) => {
                            count_miss_pages(requested);
                            PreFillOutcome::NeedAlloc(total_pages)
                        }
                        None => PreFillOutcome::Overflow,
                    }
                };
                guard.exit();
                outcome
            };

            match pre_fill {
                PreFillOutcome::Satisfied => Ok(()),
                PreFillOutcome::Overflow => Err(Status::NO_MEMORY),
                PreFillOutcome::NeedAlloc(total_pages) => {
                    let mut alloc_list = page_list.list_mut();
                    let mut status =
                        pmm::alloc_pages(total_pages.get(), alloc_flags, alloc_list.as_mut());
                    // If `alloc_flags` contains `ALLOC_FLAG_CAN_WAIT`, `pmm::alloc_pages` may
                    // return `Status::SHOULD_WAIT`, requiring single-page fallback allocations.
                    if status == Err(Status::SHOULD_WAIT) {
                        status = Self::alloc_pages_one_by_one(
                            total_pages,
                            alloc_flags,
                            alloc_list.as_mut(),
                        );
                    }

                    let partial_err = match status {
                        Ok(()) => None,
                        Err(err) => {
                            // Count thread-local `alloc_list` before re-disabling preemption; if
                            // the partial allocation already satisfies `requested`, fall through
                            // to the pre-guard drain arm below so preemption disable stays bounded
                            // by `O(reserve_pages)` (and is skipped if no refill pages remain).
                            let alloc_len = alloc_list.iter().count();
                            if alloc_len >= requested { None } else { Some((err, alloc_len)) }
                        }
                    };

                    if let Some((err, alloc_len)) = partial_err {
                        // Even if allocating all pages failed, combining the partial `alloc_list`
                        // (`alloc_len < requested`) with `state.slots` may still satisfy `out`.
                        // Drain `alloc_list` directly into `out` first (avoiding `CACHE`
                        // round-trips), top up from `state.slots`, and cache any leftover
                        // `alloc_list` pages up to `self.reserve_pages`; surplus pages stay in
                        // `page_list` to be freed after `guard` and `fill_lock` drop.
                        // SAFETY: Context and exclusivity preconditions are forwarded from the
                        // caller (`initial_entry.fill_lock` is a blocking `KMutex`, not a
                        // spinlock, thread lock, or local scheduler `queue_lock_`, and borrows
                        // neither `Thread` nor `SchedulerState`); `allocate_cache_pages` and
                        // `cache_alloc_pages` both uphold their safety-usable invariants.
                        let mut guard = unsafe { CpuCacheGuard::enter(self) };
                        let state = guard.state_mut();
                        let before = state.available_pages;
                        debug_assert!(before <= self.reserve_pages);
                        let result = if before.saturating_add(alloc_len) >= requested {
                            let mut filled = 0;
                            while filled < requested
                                && let Some(page) = alloc_list.as_mut().pop_front()
                            {
                                out[filled].write(VmPagePtr::new(page));
                                filled += 1;
                            }
                            if filled < requested {
                                // `alloc_list` yielded `filled == alloc_len < requested` pages, so
                                // `0 < requested - filled <= before == state.available_pages`.
                                // SAFETY: `0 < out[filled..].len() <= state.available_pages`.
                                unsafe { Self::allocate_cache_pages(state, &mut out[filled..]) };
                            }
                            Ok(())
                        } else {
                            Err(err)
                        };
                        // SAFETY: `state` belongs to `self.per_cpu_caches`, and every remaining
                        // page in `alloc_list` is an exclusively owned, non-loaned `ALLOC`-state
                        // PMM page not in any queue.
                        let added = unsafe { self.cache_alloc_pages(state, alloc_list) };
                        if added > 0 {
                            count_refill_pages(added);
                        }
                        guard.exit();
                        result
                    } else {
                        // Drain the caller's pages out of thread-local `alloc_list` before
                        // re-disabling preemption so the `CpuCacheGuard` critical section stays
                        // bounded by `O(reserve_pages)` (and is skipped when no refill pages
                        // remain, such as `reserve_pages == 0`).
                        for dst in out.iter_mut() {
                            let page =
                                alloc_list.as_mut().pop_front().expect("out.len() > alloc_list");
                            dst.write(VmPagePtr::new(page));
                        }
                        if !alloc_list.is_empty() {
                            // Re-disable preemption while still holding `initial_entry`'s
                            // `fill_lock` and cap cached refill pages to the current CPU's
                            // remaining headroom in case we migrated during the PMM call.
                            // SAFETY: Context and exclusivity preconditions are forwarded from the
                            // caller (`initial_entry.fill_lock` is a blocking `KMutex`, not a
                            // spinlock, thread lock, or local scheduler `queue_lock_`, and borrows
                            // neither `Thread` nor `SchedulerState`), and `cache_alloc_pages`
                            // upholds its safety-usable invariant.
                            let mut guard = unsafe { CpuCacheGuard::enter(self) };
                            // SAFETY: `guard.state_mut()` belongs to `self.per_cpu_caches`, and
                            // remaining pages in `alloc_list` are distinct, exclusively owned,
                            // non-loaned `ALLOC`-state PMM pages not in any queue.
                            let added =
                                unsafe { self.cache_alloc_pages(guard.state_mut(), alloc_list) };
                            if added > 0 {
                                count_refill_pages(added);
                            }
                            guard.exit();
                        }
                        Ok(())
                    }
                }
            }
        }
    }
}

/// In-tree kernel unit tests for `page_cache`.
#[cfg(ktest)]
#[unittest::suite(name = "page_cache_rust")]
mod tests {
    use super::{CpuCacheGuard, PageCache, PageList};
    use crate::arch_rs::curr_cpu_num;
    use crate::kernel::thread::{AutoPreemptDisabler, ThreadPtr, create as create_thread};
    use crate::kernel::types::cpu_num_to_mask;
    use crate::platform_rs::timer::InstantMono;
    use crate::vm::page::VmPagePtr;
    use crate::vm::page_state::VmPageState;
    use crate::vm::pmm::{self, ALLOC_FLAG_CAN_WAIT};
    use core::cell::RefCell;
    use core::ffi::{c_int, c_void};
    use core::mem::MaybeUninit;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_le, expect_ok, expect_true, unwrap_ok,
    };
    use zx_status::Status;

    /// Stack-backed slice owner that returns any unconsumed allocated pages to the PMM on drop so
    /// early test assertion failures cannot leak physical pages.
    struct OwnedPages<const N: usize> {
        // Safety invariant: `slots[0..len]` hold initialized, distinct, valid, unlinked,
        // exclusively owned, non-loaned allocated `VmPagePtr`s.
        slots: [MaybeUninit<VmPagePtr>; N],
        // Safety invariant: `len <= N`.
        len: usize,
    }

    impl<const N: usize> OwnedPages<N> {
        fn new() -> Self {
            Self { slots: [MaybeUninit::uninit(); N], len: 0 }
        }

        /// # Safety
        ///
        /// The caller must satisfy `PageCache::allocate`'s thread-context and exclusivity
        /// preconditions (with no live `CpuCacheGuard` for `cache` on the calling CPU).
        unsafe fn alloc_from(&mut self, cache: &PageCache, count: usize) -> Result<(), Status> {
            if count > N || self.len != 0 {
                return Err(Status::INVALID_ARGS);
            }
            // SAFETY: Thread-context and `CpuCacheGuard` exclusivity preconditions are forwarded
            // from the caller.
            unsafe { cache.alloc(&mut self.slots[..count]) }?;
            self.len = count;
            Ok(())
        }

        fn as_slice(&self) -> &[VmPagePtr] {
            // SAFETY: By `OwnedPages`'s safety invariant, `self.slots[..self.len]` are initialized
            // `VmPagePtr`s owned by `self`.
            unsafe { self.slots[..self.len].assume_init_ref() }
        }

        /// # Safety
        ///
        /// The caller must satisfy `PageCache::allocate`'s thread-context and exclusivity
        /// preconditions (with no live `CpuCacheGuard` for `cache` on the calling CPU).
        #[must_use]
        unsafe fn free_via_list(&mut self, cache: &PageCache) -> bool {
            let len = core::mem::replace(&mut self.len, 0);
            stack_pin_init!(let list = PageList::new());
            // SAFETY: `self.slots[..len]` are initialized distinct, unlinked, exclusively owned
            // `VmPagePtr`s whose ownership moves out of `self` (`self.len` was cleared above).
            let pages = unsafe { self.slots[..len].assume_init_ref() };
            for &page in pages {
                // SAFETY: `page` is valid, unlinked, and uniquely owned; moves into `list`.
                unsafe { list.as_mut().list_mut().push_back_raw(page.as_non_null()) };
            }
            // SAFETY: `list` transfers exclusive ownership of valid, non-loaned, non-queued
            // allocated PMM pages; thread-context and `CpuCacheGuard` exclusivity preconditions
            // are forwarded from the caller.
            unsafe { cache.free(list.as_mut().list_mut()) };
            list.is_empty()
        }

        /// # Safety
        ///
        /// The caller must satisfy `PageCache::allocate`'s thread-context and exclusivity
        /// preconditions (with no live `CpuCacheGuard` for `cache` on the calling CPU).
        unsafe fn free_via_slice(&mut self, cache: &PageCache) {
            let len = core::mem::replace(&mut self.len, 0);
            // SAFETY: `self.slots[..len]` are initialized distinct, unlinked, exclusively owned
            // `VmPagePtr`s whose ownership moves out of `self` (`self.len` was cleared above).
            let pages = unsafe { self.slots[..len].assume_init_ref() };
            // SAFETY: `pages` transfers exclusive ownership of distinct, valid, non-loaned,
            // unlinked allocated PMM pages; thread-context and `CpuCacheGuard` exclusivity
            // preconditions are forwarded from the caller.
            unsafe { cache.free_pages(pages) };
        }
    }

    impl<const N: usize> Drop for OwnedPages<N> {
        fn drop(&mut self) {
            let len = core::mem::replace(&mut self.len, 0);
            for slot in &mut self.slots[..len] {
                // SAFETY: Each slot in `0..len` holds an initialized, exclusively owned,
                // non-loaned, unlinked allocated PMM page (`self.len` was cleared above).
                unsafe { pmm::free_page((*slot).assume_init()) };
            }
        }
    }

    /// Reads `cache.available_pages()` in kernel unit tests.
    ///
    /// # Safety
    ///
    /// The caller must satisfy `PageCache::available_pages`'s thread-context and exclusivity
    /// preconditions (with no live `CpuCacheGuard` for `cache` on the calling CPU).
    unsafe fn read_available(cache: &PageCache) -> usize {
        // SAFETY: Thread-context and `CpuCacheGuard` exclusivity preconditions are forwarded from
        // the caller.
        unsafe { cache.available_pages() }
    }

    /// Allocates one page via `cache.alloc_page()` in kernel unit tests.
    ///
    /// # Safety
    ///
    /// The caller must satisfy `PageCache::allocate`'s thread-context and exclusivity
    /// preconditions (with no live `CpuCacheGuard` for `cache` on the calling CPU).
    unsafe fn alloc_one_test(cache: &PageCache) -> Result<VmPagePtr, Status> {
        // SAFETY: Thread-context and `CpuCacheGuard` exclusivity preconditions are forwarded from
        // the caller.
        unsafe { cache.alloc_page() }
    }

    /// Frees one exclusively owned, non-loaned, unlinked page back to `cache` via
    /// `cache.free_page()` in tests.
    ///
    /// # Safety
    ///
    /// `page` must be a valid, exclusively owned, non-loaned, unlinked allocated PMM page, and the
    /// caller must satisfy `PageCache::allocate`'s thread-context and exclusivity preconditions
    /// (with no live `CpuCacheGuard` for `cache` on the calling CPU).
    unsafe fn free_one_test(cache: &PageCache, page: VmPagePtr) {
        // SAFETY: `page` ownership/state, thread-context, and `CpuCacheGuard` exclusivity
        // preconditions are forwarded from the caller.
        unsafe { cache.free_page(page) };
    }

    /// Pins the calling kernel test thread to its current CPU and restores its original affinity
    /// mask when the returned guard drops.
    fn pin_current_thread() -> impl Drop {
        // SAFETY: Kernel unit tests execute after threading is initialized with a valid current
        // thread.
        let current_thread = unsafe { ThreadPtr::current() };
        // SAFETY: `current_thread` is live for the duration of the test, and neither its thread
        // lock nor any `ChainLockTransaction` is held.
        let original_affinity_mask = unsafe { current_thread.get_cpu_affinity() };
        let restore_affinity = zr::defer(move || {
            // SAFETY: `current_thread` is still the live calling test thread, and no thread lock,
            // scheduler queue lock, or `ChainLockTransaction` is held when the guard drops.
            unsafe {
                current_thread.set_cpu_affinity(original_affinity_mask);
            }
        });
        {
            let _preempt_disable = AutoPreemptDisabler::new();
            let current_cpu = curr_cpu_num();
            // SAFETY: `current_thread` is live, preemption is disabled only while reading
            // `curr_cpu_num()`, and no thread lock, scheduler queue lock, or
            // `ChainLockTransaction` is held.
            unsafe {
                current_thread.set_cpu_affinity(cpu_num_to_mask(current_cpu));
            }
        }
        restore_affinity
    }

    /// Tests page cache allocation, refill, free, single-page paths, and random `SHOULD_WAIT`.
    #[test]
    fn page_cache_tests() {
        const RESERVE_PAGES: usize = 8;
        const MAX_WAIT_ATTEMPTS: usize = 10_000;
        let mut page_cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        expect_eq!(RESERVE_PAGES, page_cache.reserve_pages());

        page_cache.seed_random_should_wait();

        // Stay on one CPU during the following tests to verify numeric properties of a single
        // per-CPU cache.
        let _restore_affinity = pin_current_thread();

        // A freshly created cache starts empty, and empty-slice requests are no-ops.
        // SAFETY: All `PageCache` test helper calls in this function run on an initialized kernel
        // unit-test thread in blockable, non-interrupt `ThreadState::Running` context with no
        // spinlocks, locks, conflicting `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
        expect_eq!(0, unsafe { read_available(&page_cache) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        assert_ok!(unsafe { page_cache.allocate(&mut [], ALLOC_FLAG_CAN_WAIT) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        unsafe { page_cache.free_pages(&[]) };
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&page_cache) });

        // An allocation from an empty cache refills to `RESERVE_PAGES` and returns `ALLOC` pages.
        {
            let page_count = RESERVE_PAGES / 2;
            let mut pages = OwnedPages::<RESERVE_PAGES>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&page_cache, page_count) });
            for &page in pages.as_slice() {
                // SAFETY: `page` is valid and owned by `pages`.
                expect_true!(unsafe { page.as_ref().state() } == VmPageState::ALLOC);
            }
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });
        }

        // An allocation from a sufficient cache does not refill and decrements occupancy.
        {
            let page_count = RESERVE_PAGES / 2;
            let mut pages = OwnedPages::<RESERVE_PAGES>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&page_cache, page_count) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(page_count, unsafe { read_available(&page_cache) });
        }

        // An allocation larger than `RESERVE_PAGES` refills the cache and returns all pages.
        {
            let page_count = RESERVE_PAGES * 2;
            let mut pages = OwnedPages::<{ RESERVE_PAGES * 2 }>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&page_cache, page_count) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });
        }

        // Exercise basic list free fitting within reserve capacity.
        {
            let page_count = RESERVE_PAGES / 2;
            let mut pages = OwnedPages::<RESERVE_PAGES>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&page_cache, page_count) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES - page_count, unsafe { read_available(&page_cache) });

            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_true!(unsafe { pages.free_via_list(&page_cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });
        }

        // Exercise intermixing small and oversized allocations and frees (including excess list
        // free).
        {
            let large_page_count = RESERVE_PAGES * 2;
            let mut large_pages = OwnedPages::<{ RESERVE_PAGES * 2 }>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { large_pages.alloc_from(&page_cache, large_page_count) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });

            // SAFETY: Same test thread-context and no-guard preconditions as above.
            let single = unwrap_ok!(unsafe { alloc_one_test(&page_cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES - 1, unsafe { read_available(&page_cache) });

            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_true!(unsafe { large_pages.free_via_list(&page_cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });

            // Overflow single-page free returns the page directly to the PMM.
            // SAFETY: `single` came from `alloc_one_test`; same context/no-guard preconditions.
            unsafe { free_one_test(&page_cache, single) };
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&page_cache) });
        }

        // Verify that random `SHOULD_WAIT` triggers on both `allocate` and `allocate_page`.
        {
            let mut pages = OwnedPages::<2>::new();
            let mut status = None;
            for _ in 0..MAX_WAIT_ATTEMPTS {
                // SAFETY: Same test thread-context and no-guard preconditions as above.
                match unsafe { page_cache.allocate(&mut pages.slots[..2], ALLOC_FLAG_CAN_WAIT) } {
                    Ok(()) => {
                        pages.len = 2;
                        // SAFETY: Same test thread-context and no-guard preconditions as above.
                        unsafe { pages.free_via_slice(&page_cache) };
                    }
                    Err(err) => {
                        status = Some(err);
                        break;
                    }
                }
            }
            expect_true!(status == Some(Status::SHOULD_WAIT));

            let mut single_status = None;
            for _ in 0..MAX_WAIT_ATTEMPTS {
                // SAFETY: Same test thread-context and no-guard preconditions as above.
                match unsafe { page_cache.allocate_page(ALLOC_FLAG_CAN_WAIT) } {
                    Ok(page) => {
                        // SAFETY: `page` came from `allocate_page`; same context/no-guard.
                        unsafe { page_cache.free_page(page) };
                    }
                    Err(err) => {
                        single_status = Some(err);
                        break;
                    }
                }
            }
            expect_true!(single_status == Some(Status::SHOULD_WAIT));
        }
    }

    /// Tests `free_pages`/`free_page` caching and mixed-state spills.
    #[test]
    fn test_free_pages_and_free_page() {
        const RESERVE_PAGES: usize = 8;
        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        let _restore_affinity = pin_current_thread();

        // Populate cache via `alloc_page`, then drain all slots via `alloc`.
        // SAFETY: Kernel unit-test thread runs with initialized per-CPU/thread state in blockable,
        // non-interrupt `ThreadState::Running` context with no spinlocks, locks, conflicting
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
        let first = unwrap_ok!(unsafe { cache.alloc_page() });
        // SAFETY: `first` came from `alloc_page` (`ALLOC` state).
        expect_true!(unsafe { first.as_ref().state() } == VmPageState::ALLOC);
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });
        let mut drained = OwnedPages::<RESERVE_PAGES>::new();
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        assert_ok!(unsafe { drained.alloc_from(&cache, RESERVE_PAGES) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&cache) });

        // Test `free_page` into an empty cache with a non-`ALLOC` source state.
        // SAFETY: `first` is exclusively owned by this test.
        unsafe { first.as_ref().set_state(VmPageState::IPC) };
        // SAFETY: `first` is valid, unlinked, non-loaned; same context/no-guard preconditions.
        unsafe { cache.free_page(first) };
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(1, unsafe { read_available(&cache) });

        // Test `free_pages` with mixed source states `[IPC, IOMMU, IPC]` fitting inside reserve.
        let mut mixed = OwnedPages::<3>::new();
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        assert_ok!(unsafe { mixed.alloc_from(&cache, 3) });
        // Cache refilled to `RESERVE_PAGES`; drain it so `free_pages` caches all 3 pages.
        let mut drain2 = OwnedPages::<RESERVE_PAGES>::new();
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        assert_ok!(unsafe { drain2.alloc_from(&cache, RESERVE_PAGES) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&cache) });

        let states = [VmPageState::IPC, VmPageState::IOMMU, VmPageState::IPC];
        for (&page, target_state) in mixed.as_slice().iter().zip(states) {
            // SAFETY: Each page in `mixed` is exclusively owned by this test.
            unsafe { page.as_ref().set_state(target_state) };
        }
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        unsafe { mixed.free_via_slice(&cache) };

        let (avail, all_cached) = {
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
            let avail = guard.available_pages();
            let state = guard.state_mut();
            let mut all_cached = avail == 3;
            if all_cached {
                // SAFETY: `avail == 3 <= RESERVE_PAGES`.
                let cached_slots = unsafe { state.slots_slice_mut(0, avail) };
                for slot in cached_slots {
                    // SAFETY: Every slot in `0..avail` is initialized with a cached `VmPagePtr`.
                    let page = unsafe { slot.assume_init_ref() };
                    // SAFETY: `page` is valid and owned by `cache`.
                    all_cached &= unsafe { page.as_ref().state() } == VmPageState::CACHE;
                }
            }
            guard.exit();
            (avail, all_cached)
        };
        expect_eq!(3, avail);
        expect_true!(all_cached);

        // Partial fit + multi-page spill: cache holds 3/8 (headroom = 5); freeing 8 pages via
        // `free_pages` caches 5 and spills 3 through `free_excess_pages`.
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        unsafe { drained.free_via_slice(&cache) };
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });

        // Full-cache multi-page spill (`headroom == 0`).
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        unsafe { drain2.free_via_slice(&cache) };
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });
    }

    /// Tests zero-reserve bypass and `PageCache::new(usize::MAX)` multiplication overflow.
    #[test]
    fn test_zero_reserve_and_overflow() {
        expect_err!(PageCache::new(usize::MAX).map(|_| ()), Status::NO_MEMORY);

        let cache = unwrap_ok!(PageCache::new(0));
        expect_eq!(0, cache.reserve_pages());
        let _restore_affinity = pin_current_thread();

        // SAFETY: Kernel unit-test thread runs with initialized per-CPU/thread state in blockable,
        // non-interrupt `ThreadState::Running` context with no locks, conflicting
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
        let page = unwrap_ok!(unsafe { alloc_one_test(&cache) });
        // SAFETY: `page` came from `alloc_one_test`; same context/no-guard preconditions as above.
        unsafe { free_one_test(&cache, page) };
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&cache) });

        let mut pages = OwnedPages::<3>::new();
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        assert_ok!(unsafe { pages.alloc_from(&cache, 3) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&cache) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_true!(unsafe { pages.free_via_list(&cache) });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(0, unsafe { read_available(&cache) });
    }

    /// Tests a larger per-CPU reserve and `free_entry` with mixed source page states.
    #[test]
    fn test_large_reserve_and_mixed_state_free() {
        const RESERVE_PAGES: usize = 17;
        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        let _restore_affinity = pin_current_thread();

        // Populate and round-trip the full reserve on the pinned CPU.
        {
            let mut pages = OwnedPages::<RESERVE_PAGES>::new();
            // SAFETY: Kernel unit-test thread runs with initialized per-CPU/thread state in
            // blockable, non-interrupt `ThreadState::Running` context with no locks, conflicting
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
            assert_ok!(unsafe { pages.alloc_from(&cache, 1) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_true!(unsafe { pages.free_via_list(&cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });

            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&cache, RESERVE_PAGES) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(0, unsafe { read_available(&cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_true!(unsafe { pages.free_via_list(&cache) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });

            // Drain to empty for the mixed-state `free_entry` check below.
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { pages.alloc_from(&cache, RESERVE_PAGES) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(0, unsafe { read_available(&cache) });
        }

        // Tag three freshly allocated pages as `[IPC, IOMMU, IPC]` and exercise `free_entry`
        // end-to-end across mixed source page states.
        let states = [VmPageState::IPC, VmPageState::IOMMU, VmPageState::IPC];
        stack_pin_init!(let mixed = PageList::new());
        assert_ok!(pmm::alloc_pages(3, 0, mixed.as_mut().list_mut()));
        for (page, target_state) in mixed.iter().zip(states) {
            // SAFETY: Each page in `mixed` is freshly allocated and exclusively owned here.
            unsafe { page.set_state(target_state) };
        }
        let (has_excess, avail, all_cached) = {
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `ThreadState::Running` context (no locks or conflicting
            // `Thread`/`SchedulerState` refs held), no other `CpuCacheGuard` for `cache` is live,
            // and `free_entry` upholds its safety-usable invariant.
            let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
            // SAFETY: `guard.state_mut()` belongs to `cache.per_cpu_caches`, and `mixed` transfers
            // exclusive ownership of three valid, non-loaned, non-queued allocated PMM pages.
            let has_excess =
                unsafe { cache.free_entry(guard.state_mut(), mixed.as_mut().list_mut()) };
            let avail = guard.available_pages();
            let state = guard.state_mut();
            let mut all_cached = avail == 3;
            if all_cached {
                // SAFETY: `avail == 3 <= RESERVE_PAGES`.
                let cached_slots = unsafe { state.slots_slice_mut(0, avail) };
                for slot in cached_slots {
                    // SAFETY: Every slot in `0..avail` is initialized with a cached `VmPagePtr`.
                    let page = unsafe { slot.assume_init_ref() };
                    // SAFETY: `page` is valid and owned by `cache`.
                    all_cached &= unsafe { page.as_ref().state() } == VmPageState::CACHE;
                }
            }
            guard.exit();
            (has_excess, avail, all_cached)
        };
        expect_true!(!has_excess);
        expect_true!(mixed.is_empty());
        expect_eq!(3, avail);
        expect_true!(all_cached);
    }

    /// Tests that `cache_alloc_pages` caps cached refill pages at `reserve_pages`.
    #[test]
    fn test_refill_caps_excess_on_warm_cache() {
        const RESERVE_PAGES: usize = 4;
        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        let _restore_affinity = pin_current_thread();

        // Fill the current CPU's cache to `RESERVE_PAGES`.
        // SAFETY: Kernel unit-test thread runs with initialized per-CPU/thread state in blockable,
        // non-interrupt `ThreadState::Running` context with no locks, conflicting
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
        let seed = unwrap_ok!(unsafe { alloc_one_test(&cache) });
        let _free_seed = zr::defer(move || {
            // SAFETY: `seed` came from `alloc_one_test` (valid, owned, non-loaned, unlinked).
            unsafe { pmm::free_page(seed) };
        });
        // SAFETY: Same test thread-context and no-guard preconditions as above.
        expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });

        // Already-full destination CPU: cache nothing and leave all refill pages in `alloc_list`.
        {
            stack_pin_init!(let alloc_list = PageList::new());
            assert_ok!(pmm::alloc_pages(RESERVE_PAGES, 0, alloc_list.as_mut().list_mut()));
            let added = {
                // SAFETY: Normal initialized, non-interrupt, blockable `ThreadState::Running`
                // context, no locks or conflicting `Thread`/`SchedulerState` refs held, single
                // `CpuCacheGuard` for `cache`, and `cache_alloc_pages` is non-blocking.
                let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
                // SAFETY: `guard.state_mut()` belongs to `cache.per_cpu_caches`, and `alloc_list`
                // holds `RESERVE_PAGES` fresh, non-loaned `ALLOC`-state PMM pages.
                let added = unsafe {
                    cache.cache_alloc_pages(guard.state_mut(), alloc_list.as_mut().list_mut())
                };
                guard.exit();
                added
            };
            expect_eq!(0, added);
            // SAFETY: `guard` has exited; same test thread-context preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });
            expect_eq!(RESERVE_PAGES, alloc_list.iter().count());
            for page in alloc_list.iter() {
                expect_true!(page.state() == VmPageState::ALLOC);
            }
        }

        // Partially warm destination CPU: cache only enough refill pages to hit `RESERVE_PAGES`.
        {
            let mut drain = OwnedPages::<2>::new();
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            assert_ok!(unsafe { drain.alloc_from(&cache, 2) });
            // SAFETY: Same test thread-context and no-guard preconditions as above.
            expect_eq!(2, unsafe { read_available(&cache) });

            stack_pin_init!(let alloc_list = PageList::new());
            assert_ok!(pmm::alloc_pages(RESERVE_PAGES, 0, alloc_list.as_mut().list_mut()));
            let added = {
                // SAFETY: Normal initialized, non-interrupt, blockable `ThreadState::Running`
                // context, no locks or conflicting `Thread`/`SchedulerState` refs held, single
                // `CpuCacheGuard` for `cache`, and `cache_alloc_pages` is non-blocking.
                let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
                // SAFETY: `guard.state_mut()` belongs to `cache.per_cpu_caches`, and `alloc_list`
                // holds `RESERVE_PAGES` fresh, non-loaned `ALLOC`-state PMM pages.
                let added = unsafe {
                    cache.cache_alloc_pages(guard.state_mut(), alloc_list.as_mut().list_mut())
                };
                guard.exit();
                added
            };
            expect_eq!(2, added);
            // SAFETY: `guard` has exited; same test thread-context preconditions as above.
            expect_eq!(RESERVE_PAGES, unsafe { read_available(&cache) });
            expect_eq!(2, alloc_list.iter().count());
            for page in alloc_list.iter() {
                expect_true!(page.state() == VmPageState::ALLOC);
            }
        }
    }

    /// Tests concurrent unpinned allocations and frees across single, slice, and list paths.
    #[test]
    fn test_concurrent_alloc_free_unpinned() {
        const WORKER_COUNT: usize = 4;
        const RESERVE_PAGES: usize = 4;
        const MAX_COUNT: usize = RESERVE_PAGES + 2;
        const ITERATIONS: usize = 200;

        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));

        extern "C" fn worker_fn(arg: *mut c_void) -> c_int {
            let ok = (unittest::subtest!(|| {
                // SAFETY: `arg` was produced by `core::ptr::from_ref(&cache)` on the parent test
                // thread's stack, so it is non-null, aligned, and points to an initialized `Sync`
                // `PageCache` that stays live until `thread.join(InstantMono::INFINITE)` returns
                // (or panics) below.
                let cache = unsafe { &*arg.cast::<PageCache>() };
                for i in 0..ITERATIONS {
                    let count = (i % MAX_COUNT) + 1;
                    if count == 1 {
                        // SAFETY: Worker thread runs with initialized per-CPU/thread state in
                        // blockable, non-interrupt `ThreadState::Running` context with no locks,
                        // conflicting `Thread`/`SchedulerState` refs, or live `CpuCacheGuard`.
                        let page = unwrap_ok!(unsafe { alloc_one_test(cache) });
                        // SAFETY: Same worker thread-context and no-guard preconditions as above.
                        expect_le!(unsafe { read_available(cache) }, RESERVE_PAGES);
                        // SAFETY: `page` came from `alloc_one_test`; same context/no-guard.
                        unsafe { free_one_test(cache, page) };
                    } else {
                        let mut pages = OwnedPages::<MAX_COUNT>::new();
                        // SAFETY: Same worker thread-context and no-guard preconditions as above.
                        assert_ok!(unsafe { pages.alloc_from(cache, count) });
                        // SAFETY: Same worker thread-context and no-guard preconditions as above.
                        expect_le!(unsafe { read_available(cache) }, RESERVE_PAGES);
                        // SAFETY: Same worker thread-context and no-guard preconditions as above.
                        if (i & 1) == 0 {
                            expect_true!(unsafe { pages.free_via_list(cache) });
                        } else {
                            unsafe { pages.free_via_slice(cache) };
                        }
                    }
                }
            }))();
            c_int::from(!ok)
        }

        let workers: RefCell<[Option<ThreadPtr>; WORKER_COUNT]> =
            RefCell::new([None; WORKER_COUNT]);
        // Register join cleanup before spawning so any future early return still waits for every
        // resumed worker before stack-local `cache` drops. Wait indefinitely (and abort via panic
        // on join error) because each resumed worker borrows stack-local `cache`.
        /// # Safety
        ///
        /// `thread` must be exclusively owned, not the calling thread, resumed, never detached,
        /// joined only once, have no live `&Thread` reference across `join`, and be joined in
        /// normal blockable thread context with neither its thread lock, `Thread::get_list_lock()`,
        /// nor any `ChainLockTransaction` held.
        unsafe fn join_worker(thread: ThreadPtr) -> c_int {
            // SAFETY: Preconditions are forwarded from `join_worker`.
            unsafe { thread.join(InstantMono::INFINITE) }.expect("failed to join page_cache_worker")
        }
        let _join_workers = zr::defer(|| {
            for slot in workers.borrow_mut().iter_mut() {
                if let Some(thread) = slot.take() {
                    // SAFETY: Every thread stored in `workers` was resumed immediately after
                    // insertion (with no early return in between) and is taken once here in normal
                    // blockable test-thread context with no locks or `ChainLockTransaction` held.
                    let _ = unsafe { join_worker(thread) };
                }
            }
        });
        for i in 0..WORKER_COUNT {
            // SAFETY: `c"page_cache_worker"` is NUL-terminated, `worker_fn` borrows `arg` as
            // `&PageCache` which outlives every resumed worker joined below (or by
            // `_join_workers`), and the test runs in normal, blockable thread context with no
            // active `ChainLockTransaction`.
            let thread = match unsafe {
                create_thread(
                    c"page_cache_worker".as_ptr(),
                    worker_fn,
                    core::ptr::from_ref(&cache).cast_mut().cast::<c_void>(),
                )
            } {
                Ok(t) => t,
                Err(err) => {
                    expect_ok!(err);
                    break;
                }
            };
            workers.borrow_mut()[i] = Some(thread);
            // SAFETY: `thread` was just created, has not been resumed or joined yet, and the test
            // runs with no spinlocks or `ChainLockTransaction` held.
            unsafe { thread.resume() };
        }

        for i in 0..WORKER_COUNT {
            let thread = workers.borrow_mut()[i].take();
            if let Some(thread) = thread {
                // SAFETY: `thread` was resumed immediately after insertion into `workers` and
                // taken once here in normal blockable test-thread context with no locks or
                // `ChainLockTransaction` held.
                expect_eq!(0, unsafe { join_worker(thread) });
            }
        }

        for entry in cache.per_cpu_caches.iter() {
            // SAFETY: `entry.state.get()` comes from `UnsafeCell::get()` on a live slot
            // initialized in `PageCache::new`, so it is non-null, aligned, and valid for a `usize`
            // read. Every resumed worker was stored in `workers` before `resume()` (including
            // before any early `break` on `create_thread` failure) and joined via `join_worker`
            // (`InstantMono::INFINITE` with `.expect(...)`), establishing happens-before with all
            // worker writes. `cache` is stack-local and no `CpuCacheGuard` is live on this thread.
            let available = unsafe { (*entry.state.get()).available_pages };
            expect_le!(available, RESERVE_PAGES);
        }
    }
}
