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
use crate::vm::page::VmPageDoublyLinkedList;
use crate::vm::page_state::VmPageState;
use crate::vm::page_state::bindings::vm_page_state;
use crate::vm::pmm::{self, ALLOC_FLAG_CAN_WAIT};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::ops::Deref;
use core::pin::Pin;
use core::sync::atomic::{Ordering, compiler_fence};
use ksync::KMutex;
use pin_init::{PinInit, Wrapper, pin_data, pin_init, pinned_drop, stack_pin_init};
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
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

    /// Creates an in-place initializer for a `PageList` by splicing the contents of `other`.
    ///
    /// # Safety
    ///
    /// Every page in `other` must be a valid, exclusively owned, non-loaned allocated PMM page
    /// that is not in any page queue.
    pub unsafe fn from_list(
        other: Pin<&mut VmPageDoublyLinkedList>,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        Self::new().pin_chain(move |this| {
            this.list_mut().splice(other);
            Ok(())
        })
    }

    /// Returns a shared reference to the underlying `VmPageDoublyLinkedList`.
    pub fn list(&self) -> &VmPageDoublyLinkedList {
        &self.pages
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
#[pin_data]
#[repr(C)]
struct CpuCacheState {
    available_pages: usize,
    #[pin]
    free_list: PageList,
    random_should_wait_rng: Option<SmallRng>,
}

impl CpuCacheState {
    fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            available_pages: 0,
            free_list <- PageList::new(),
            random_should_wait_rng: None,
        })
    }
}

/// Per-CPU slot pairing preemption-guarded cache state with its refill mutex.
///
/// `#[repr(C)]` keeps the fast-path `state` (`available_pages`, `free_list`, and
/// `random_should_wait_rng`, 56 bytes total) together in the first cache line, while `_align_fill`
/// places the slow-path `fill_lock` on the next cache line so releasing it from another CPU after
/// migration during refill does not bounce the hot cache line.
#[ksync::guarded]
#[repr(C)]
struct CpuCache {
    _align: CpuAlignMarker,
    #[pin]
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
            state <- UnsafeCell::pin_init(CpuCacheState::init()),
            _align_fill: CpuAlignMarker,
            fill_lock <- KMutex::init(),
        })
    }
}

/// RAII guard providing exclusive pinned mutable access to the current CPU's [`CpuCacheState`] by
/// disabling preemption for its lifetime.
///
/// This guard is `!Send` and `!Sync` via its raw-pointer phantom marker.
struct CpuCacheGuard<'a> {
    entry: &'a CpuCache,
    // Covariant marker tying `entry.state` to `'a`; `*mut ()` enforces `!Send + !Sync`.
    _marker: PhantomData<(&'a mut CpuCacheState, *mut ())>,
}

impl<'a> CpuCacheGuard<'a> {
    /// Disables preemption and binds exclusive access to the calling CPU's cache entry.
    ///
    /// Preemption remains disabled (by at least the increment held in the returned guard) until
    /// the returned `CpuCacheGuard` is dropped or passed to [`Self::exit`].
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - This is called after per-CPU state and the current thread are initialized, and not from
    ///   interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`).
    /// - When the returned guard is dropped or exited via [`Self::exit`], either the current
    ///   thread is in `ThreadState::Running` with blocking allowed and holds no thread lock,
    ///   local scheduler `queue_lock_`, or conflicting Rust reference to the current `Thread` or
    ///   `SchedulerState`, or an outer preemption- or eager-rescheduling-disable count remains
    ///   non-zero (so releasing this guard cannot flush a pending local preemption via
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
        // `&self` statically precludes any live `Pin<&mut CpuCacheState>` from `state_mut(&mut
        // self)`, and because `CpuCacheGuard` is `!Send + !Sync`, preemption stays disabled on the
        // entering CPU for `self`'s lifetime, and `enter`'s caller guarantees non-interrupt
        // context, no overlapping `CpuCacheGuard` for the same `PageCache` on this CPU, and no
        // blocking, yielding, or preemption re-enablement, no concurrent write to
        // `available_pages` can race with this `usize` copy.
        unsafe { (*ptr).available_pages }
    }

    #[inline]
    fn state_mut(&mut self) -> Pin<&mut CpuCacheState> {
        let ptr = self.entry.state.get();
        // SAFETY:
        // - `&mut *ptr`: `ptr` is obtained via `UnsafeCell::get()` from `self.entry.state`, which
        //   was initialized in place by `CpuCache::init` and remains valid, aligned, and
        //   dereferenceable for the `&mut self` borrow (bounded by `'a`). Because `CpuCacheGuard`
        //   is `!Send + !Sync`, preemption has remained disabled on the entering CPU since
        //   `self.entry` was chosen, and `enter`'s caller guarantees non-interrupt context, no
        //   overlapping guard for the same `PageCache` on this CPU, and no blocking, yielding, or
        //   preemption re-enablement, no aliasing reference can exist.
        // - `Pin::new_unchecked`: `self.entry` resides in `Pin<fbl::Array<CpuCache>>`, and
        //   `CpuCache::state` is structurally pinned until dropped in place.
        unsafe { Pin::new_unchecked(&mut *ptr) }
    }

    /// Releases the guard by value without taking `&mut self` (avoiding cold-edge `drop_glue`
    /// calls that reserve a SafeStack slot and inhibit tail-calling
    /// `allocate_pages_and_fill_cache` on x64).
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

/// `PageCache` provides a front end to the PMM that reserves a given number of
/// pages in per-CPU caches to reduce contention on the PMM.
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
    reserve_pages: usize,
    per_cpu_caches: Pin<fbl::Array<CpuCache>>,
}

// SAFETY: Transferring a `PageCache` by value requires exclusive ownership, so no `CpuCacheGuard`
// or `fill_lock` guard borrowing it can be live (including for fresh instances). Every contained
// field (`reserve_pages: usize`, `CpuAlignMarker`, `available_pages: usize`, `free_list: PageList`
// which is `Send`, `random_should_wait_rng: Option<SmallRng>` which is `Send`, and unlocked
// `fill_lock: KMutex<TrackedMutex>`) is safe to move and drop on another thread; dropping frees
// cached pages via `pmm::free_list` and releases the backing array via `fbl`'s default allocator.
unsafe impl Send for PageCache {}

// SAFETY: Across shared `&PageCache` references, `reserve_pages` and the `per_cpu_caches` slice
// metadata are immutable after `PageCache::new`, each `CpuCache::fill_lock` (`KMutex`) provides
// its own cross-thread synchronization, and `CpuCache::state` is accessed only via
// `CpuCacheGuard` under the non-interrupt thread-context contract of `alloc`, `allocate`, `free`,
// `#[cfg(ktest)] available_pages`, and intra-module `#[cfg(ktest)]` `CpuCacheGuard::enter` calls
// (plus post-join reads of `available_pages` on a stack-local `PageCache` in `mod tests` after
// every resumed worker thread has been joined), ensuring no unsynchronized concurrent access.
unsafe impl Sync for PageCache {}

impl PageCache {
    /// Creates a new page cache with the given number of reserve pages per CPU.
    /// Filling the per-CPU page caches is deferred until the first allocation
    /// request.
    pub fn new(reserve_pages: usize) -> Result<Self, Status> {
        let cpu_count = PerCpu::processor_count();
        debug_assert!(cpu_count != 0);

        let entries = fbl::Array::<CpuCache>::try_new_pin_init(cpu_count, CpuCache::init)
            .map_err(|_| Status::NO_MEMORY)?;
        debug_assert!((entries.as_ptr() as usize) & (MAX_CACHE_LINE - 1) == 0);
        Ok(Self { reserve_pages, per_cpu_caches: entries })
    }

    /// Returns the number of reserve pages per CPU configured for this cache.
    pub fn reserve_pages(&self) -> usize {
        self.reserve_pages
    }

    /// Seeds the per-CPU PRNG state used to randomly return `Status::SHOULD_WAIT`
    /// on waitable allocations.
    pub fn seed_random_should_wait(&mut self) {
        assert!(!self.per_cpu_caches.is_empty());
        // SAFETY: We only take pinned mutable access to each element's `state` to replace its
        // `Unpin` `random_should_wait_rng` field and never move any `CpuCache` out of the array.
        let caches = unsafe { self.per_cpu_caches.as_mut().get_unchecked_mut() };
        for entry in caches.iter_mut() {
            let mut seed = [0u8; 32];
            global_prng::draw(&mut seed);
            let rng = SmallRng::from_seed(seed);
            // SAFETY: `entry` resides in `Pin<fbl::Array<CpuCache>>` and `state` is structurally
            // pinned until dropped in place; `UnsafeCell::get_mut` provides exclusive mutable
            // access guaranteed by `&mut self`.
            let state = unsafe { Pin::new_unchecked(entry.state.get_mut()) };
            *state.project().random_should_wait_rng = Some(rng);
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
    ///   `int_handler_start`/`int_handler_finish`).
    /// - Either the current thread is in `ThreadState::Running` with blocking allowed and holds no
    ///   thread lock, local scheduler `queue_lock_`, or conflicting Rust reference to the current
    ///   `Thread` or `SchedulerState`, or preemption or eager rescheduling is already disabled (so
    ///   releasing the internal preemption guard cannot flush a pending local preemption via
    ///   `scheduler::preempt`).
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
        // preconditions are forwarded from `PageCache::available_pages`. Exclusivity (no other
        // live `CpuCacheGuard` for `self` on this CPU) holds because `CpuCacheGuard` is private to
        // this module, no `PageCache` method invokes external code while holding one, and
        // intra-module callers discharge the `# Safety` clause above. Reading `available_pages`
        // does not lock, block, yield, or re-enable preemption.
        let guard = unsafe { CpuCacheGuard::enter(self) };
        guard.available_pages()
    }

    /// Allocates `count` pages from the page cache into `out_pages`.
    ///
    /// # Safety
    ///
    /// The caller must satisfy [`PageCache::allocate`]'s `# Safety` contract.
    pub unsafe fn alloc(
        &self,
        count: NonZeroUsize,
        out_pages: Pin<&mut PageList>,
    ) -> Result<(), Status> {
        // SAFETY: All preconditions are forwarded directly from `PageCache::alloc`.
        unsafe { self.allocate(count, 0, out_pages) }
    }

    /// Allocates `page_count` pages from the page cache into `out_pages`.
    /// Falls back to the PMM if the cache is insufficient to fulfill the request.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - Per-CPU state and the current thread are initialized, and the call is not made from
    ///   interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`).
    /// - Thread context allows blocking (the refill slow path may acquire `fill_lock` and call
    ///   into the PMM).
    /// - Either the current thread is in `ThreadState::Running` with blocking allowed and holds no
    ///   thread lock, local scheduler `queue_lock_`, or conflicting Rust reference to the current
    ///   `Thread` or `SchedulerState`, or an outer preemption- or eager-rescheduling-disable count
    ///   remains non-zero for the duration of the call (so releasing internal preemption guards
    ///   cannot flush a pending local preemption via `scheduler::preempt`).
    /// - No live `CpuCacheGuard` for `self` exists on the calling CPU (only relevant within the
    ///   `page_cache` module, as `CpuCacheGuard` is private).
    pub unsafe fn allocate(
        &self,
        page_count: NonZeroUsize,
        alloc_flags: u32,
        mut out_pages: Pin<&mut PageList>,
    ) -> Result<(), Status> {
        enum FastAllocOutcome<'a> {
            Done(Result<(), Status>),
            Miss(&'a CpuCache),
        }

        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::Allocate",
            "page_count" => page_count.get() as u64,
            "alloc_flags" => alloc_flags
        );
        debug_assert!(current_memory_allocation_state_is_enabled());
        debug_assert!(!self.per_cpu_caches.is_empty());

        // Use a single-exit block and by-value `exit(self)` so `CpuCacheGuard` releases preemption
        // without taking `&mut self` (avoiding SafeStack spills and enabling a tail call to the
        // slow path).
        let outcome = {
            // SAFETY: Initialization, non-interrupt, and drop/exit preemption-reenable
            // flush-context preconditions are forwarded from `PageCache::allocate`. No other
            // `CpuCacheGuard` for `self` is live on this CPU (private module type plus caller
            // clause), and `should_inject_wait` and `allocate_cache_pages` uphold their
            // safety-usable invariants (no locking, blocking, yielding, or preemption
            // re-enablement, so the flush-context clause still holds at `guard.exit()`).
            let mut guard = unsafe { CpuCacheGuard::enter(self) };
            let mut state = guard.state_mut();
            let fields = state.as_mut().project();
            let outcome = if let Some(rng) = fields.random_should_wait_rng.as_mut()
                && (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                && Self::should_inject_wait(rng)
            {
                FastAllocOutcome::Done(Err(Status::SHOULD_WAIT))
            } else if page_count.get() <= *fields.available_pages {
                Self::allocate_cache_pages(state, page_count, out_pages.as_mut());
                FastAllocOutcome::Done(Ok(()))
            } else {
                FastAllocOutcome::Miss(guard.entry())
            };
            guard.exit();
            outcome
        };

        match outcome {
            FastAllocOutcome::Done(result) => result,
            FastAllocOutcome::Miss(initial_entry) => {
                core::hint::cold_path();
                // SAFETY: All preconditions are forwarded from `PageCache::allocate`, `guard` has
                // already exited via `exit()`, and `initial_entry` is an entry in
                // `self.per_cpu_caches`.
                unsafe {
                    self.allocate_pages_and_fill_cache(
                        initial_entry,
                        page_count,
                        alloc_flags,
                        out_pages,
                    )
                }
            }
        }
    }

    /// Frees pages back to the page cache. Excess pages are returned to the PMM.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - Per-CPU state and the current thread are initialized, and the call is not made from
    ///   interrupt context (including raw interrupt entry/exit outside
    ///   `int_handler_start`/`int_handler_finish`).
    /// - Thread context allows blocking (excess pages are returned to the PMM).
    /// - Either the current thread is in `ThreadState::Running` with blocking allowed and holds no
    ///   thread lock, local scheduler `queue_lock_`, or conflicting Rust reference to the current
    ///   `Thread` or `SchedulerState`, or an outer preemption- or eager-rescheduling-disable count
    ///   remains non-zero for the duration of the call (so releasing the internal preemption guard
    ///   cannot flush a pending local preemption via `scheduler::preempt`).
    /// - No live `CpuCacheGuard` for `self` exists on the calling CPU (only relevant within the
    ///   `page_cache` module, as `CpuCacheGuard` is private).
    pub unsafe fn free(&self, pages: Pin<&mut PageList>) {
        let mut page_list = pages.list_mut();
        let _trace =
            crate::ktrace::begin_scope_cond!(TRACE_ENABLED, "kernel:sched", "PageCache::Free");
        debug_assert!(!self.per_cpu_caches.is_empty());

        if !page_list.is_empty() {
            {
                // Exit `guard` before excess pages in `page_list` are freed to the PMM so
                // preemption is re-enabled and no guard is held across the blocking PMM call.
                // SAFETY: Initialization, non-interrupt, and drop/exit preemption-reenable
                // flush-context preconditions are forwarded from `PageCache::free`. No other
                // `CpuCacheGuard` for `self` is live on this CPU (private module type plus caller
                // clause), and `free_entry` upholds its safety-usable invariant (no locking,
                // blocking, yielding, or preemption re-enablement, so the flush-context clause
                // still holds at `guard.exit()`).
                let mut guard = unsafe { CpuCacheGuard::enter(self) };
                // SAFETY: `pages: Pin<&mut PageList>` owns valid, exclusively owned, non-loaned
                // allocated PMM pages that are not in any page queue.
                unsafe { self.free_entry(guard.state_mut(), page_list.as_mut()) };
                guard.exit();
            }
            if !page_list.is_empty() {
                core::hint::cold_path();
                // SAFETY: Remaining pages in `page_list` are valid, exclusively owned allocated
                // PMM pages that did not fit in the per-CPU cache.
                unsafe { pmm::free_list(page_list) };
            }
        }
    }

    /// Returns `true` for 10% of waitable allocations when debug random-wait injection is enabled.
    ///
    /// Outlined to keep the PRNG step and rejection loop off the `PageCache::allocate` fast path.
    ///
    /// # Safety-usable invariant
    ///
    /// Executes only in-memory arithmetic on `rng`; never acquires a lock, blocks, yields,
    /// re-enables preemption, or re-enters `PageCache`.
    #[cold]
    #[inline(never)]
    fn should_inject_wait(rng: &mut SmallRng) -> bool {
        rng.random_ratio(1, 10)
    }

    /// Allocates the given number of pages from the given CPU cache state.
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, `out_pages`, `VmPage::set_state`, and per-CPU kcounters; never
    /// acquires a lock, blocks, yields, re-enables preemption, drops a non-empty `PageList`, or
    /// re-enters `PageCache`.
    #[inline(always)]
    fn allocate_cache_pages(
        state: Pin<&mut CpuCacheState>,
        requested_pages: NonZeroUsize,
        out_pages: Pin<&mut PageList>,
    ) {
        let requested = requested_pages.get();
        let fields = state.project();
        debug_assert!(requested <= *fields.available_pages);

        *fields.available_pages -= requested;
        let mut out_list = out_pages.list_mut();
        let mut free_list = fields.free_list.list_mut();
        for _ in 0..requested {
            let page = free_list.as_mut().pop_back().expect("free_list underflow");
            // SAFETY:
            // - `page.as_ref()`: `page` was just popped from `fields.free_list`, so it is
            //   non-null, aligned, initialized, dereferenceable, and exclusively owned.
            // - `set_state(ALLOC)`: transitions our exclusively owned `CACHE` page to `ALLOC`.
            // - `push_front_raw(page)`: `page` is valid, unlinked from `free_list`, and outlives
            //   its membership in `out_list`.
            unsafe {
                page.as_ref().set_state(VmPageState(vm_page_state::ALLOC));
                out_list.as_mut().push_front_raw(page);
            }
        }

        count_hit_pages(requested);
    }

    /// Returns the given list of pages to the given CPU cache state, leaving excess
    /// pages in `page_list` to be returned to the PMM by the caller.
    ///
    /// # Safety
    ///
    /// Every page in `page_list` must be a valid, exclusively owned, non-loaned allocated PMM
    /// page that is not in any page queue.
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, `page_list`, `VmPage::set_state`, and per-CPU kcounters; never
    /// acquires a lock, blocks, yields, re-enables preemption, drops a non-empty `PageList`, or
    /// re-enters `PageCache`.
    unsafe fn free_entry(
        &self,
        state: Pin<&mut CpuCacheState>,
        page_list: Pin<&mut VmPageDoublyLinkedList>,
    ) {
        let fields = state.project();
        let initial_available = *fields.available_pages;
        let mut available = initial_available;
        let mut insert_cursor = fields.free_list.list_mut().cursor_front_mut();

        // Insert directly before the original head of `free_list` (preserving order without a
        // stack-pinned staging list or SafeStack slot). Excess pages remain in `page_list` for
        // the caller to free outside `CpuCacheGuard`.
        let mut cursor = page_list.cursor_front_mut();
        while let Some(page) = cursor.get() {
            if available >= self.reserve_pages {
                core::hint::cold_path();
                // Once `reserve_pages` is reached, `available` never decreases; count all
                // remaining overflow pages without re-checking the cap on each iteration.
                debug_assert!(!page.is_loaned());
                let mut free_count = 1;
                cursor.move_next();
                while let Some(excess) = cursor.get() {
                    debug_assert!(!excess.is_loaned());
                    free_count += 1;
                    cursor.move_next();
                }
                count_free_pages(free_count);
                break;
            }
            debug_assert!(!page.is_loaned());
            // SAFETY: Caller guarantees `page` is an exclusively owned allocated PMM page;
            // transitions its state to `CACHE` while owned between lists.
            unsafe { page.set_state(VmPageState(vm_page_state::CACHE)) };
            let erased = cursor.erase().expect("cursor had current element");
            // SAFETY: `erased` was just removed from `page_list`, so it is a valid, unlinked
            // `VmPage` node whose ownership transfers into `fields.free_list`.
            unsafe { insert_cursor.insert_before_raw(erased) };
            available += 1;
        }

        debug_assert!(available <= self.reserve_pages);
        let return_count = available - initial_available;
        if return_count > 0 {
            *fields.available_pages = available;
            count_return_pages(return_count);
        }
    }

    /// Moves the caller's requested pages (every page in `alloc_list` beyond `refill_pages`) into
    /// `out_pages`, refills `state` with up to `refill_pages` without exceeding
    /// `self.reserve_pages`, and moves any surplus refill pages into `excess_list` for the caller
    /// to free outside `CpuCacheGuard` and `fill_lock`.
    ///
    /// # Safety
    ///
    /// Every page in `alloc_list` must be a valid, exclusively owned, non-loaned `ALLOC`-state
    /// PMM page that is not in any page queue, and `alloc_list` must contain strictly more than
    /// `refill_pages` pages (i.e., `requested_pages + refill_pages` with `requested_pages >= 1`).
    ///
    /// # Safety-usable invariant
    ///
    /// Manipulates only `state`, the provided lists, `VmPage::set_state`, and per-CPU kcounters;
    /// never acquires a lock, blocks, yields, re-enables preemption, drops a non-empty
    /// `PageList`, or re-enters `PageCache`.
    unsafe fn complete_allocation(
        &self,
        state: Pin<&mut CpuCacheState>,
        refill_pages: usize,
        mut alloc_list: Pin<&mut VmPageDoublyLinkedList>,
        mut excess_list: Pin<&mut VmPageDoublyLinkedList>,
        out_pages: Pin<&mut PageList>,
    ) {
        let fields = state.project();
        let available = *fields.available_pages;
        debug_assert!(available <= self.reserve_pages);
        let pages_to_cache = refill_pages.min(self.reserve_pages.saturating_sub(available));
        let excess_count = refill_pages - pages_to_cache;
        if excess_count > 0 {
            core::hint::cold_path();
            for _ in 0..excess_count {
                let page = alloc_list.as_mut().pop_back().expect("excess_count > alloc_list len");
                // SAFETY: `page` was just unlinked from `alloc_list`, so it is a valid, unlinked
                // `VmPage` node whose `ALLOC`-state ownership transfers into `excess_list`.
                unsafe { excess_list.as_mut().push_back_raw(page) };
            }
        }

        let out_list = out_pages.list_mut();
        if pages_to_cache > 0 {
            let mut cursor = alloc_list.as_mut().cursor_front_mut();
            for i in 0..pages_to_cache {
                let page = cursor.get().expect("pages_to_cache > alloc_list len");
                // SAFETY: Caller guarantees `page` is an exclusively owned `ALLOC`-state PMM page
                // not in any queue; transitions it to `CACHE` before splicing into `free_list`.
                unsafe { page.set_state(VmPageState(vm_page_state::CACHE)) };
                if i + 1 < pages_to_cache {
                    cursor.move_next();
                }
            }

            // Separate the return list from the refill list and add the latter to the free list.
            let mut out_cursor = out_list.cursor_back_mut();
            cursor.split_after(&mut out_cursor);
            let free_list = fields.free_list.list_mut();
            free_list.cursor_front_mut().splice(alloc_list);
            *fields.available_pages = available + pages_to_cache;
            count_refill_pages(pages_to_cache);
        } else {
            out_list.splice(alloc_list);
        }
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
    /// The caller must satisfy [`PageCache::allocate`]'s full `# Safety` contract (initialized
    /// per-CPU/thread state, non-interrupt blockable thread context, preemption-reenable
    /// flush-context clause, and no live `CpuCacheGuard` for `self` on the calling CPU).
    #[cold]
    #[inline(never)]
    unsafe fn allocate_pages_and_fill_cache(
        &self,
        initial_entry: &CpuCache,
        requested_pages: NonZeroUsize,
        alloc_flags: u32,
        mut out_pages: Pin<&mut PageList>,
    ) -> Result<(), Status> {
        enum PreFillOutcome {
            Satisfied,
            Overflow,
            NeedAlloc { refill_pages: usize, total_pages: NonZeroUsize },
        }

        let requested = requested_pages.get();
        let _trace = crate::ktrace::begin_scope_cond!(
            TRACE_ENABLED,
            "kernel:sched",
            "PageCache::AllocatePagesAndFillCache",
            "requested_pages" => requested as u64,
            "alloc_flags" => alloc_flags
        );

        // Keep temporary `PageList`s outside the `fill_lock` block so surplus or trimmed pages are
        // structurally guaranteed to be freed to the PMM after both `CpuCacheGuard` and
        // `fill_lock` have exited scope.
        stack_pin_init!(let page_list = PageList::new());
        stack_pin_init!(let excess_list = PageList::new());

        {
            // Cap the number of threads concurrently refilling from the PMM to the number of CPUs
            // so mass contention cannot trigger unbounded simultaneous refill allocations and OOM.
            // If this thread migrates to another CPU before or during the PMM allocation it keeps
            // holding `initial_entry`'s `fill_lock` while refilling its new CPU's cache; that is
            // safe because mutual exclusion on each `CpuCacheState` comes from `CpuCacheGuard`,
            // not `fill_lock`.
            ksync::lock!(initial_entry.lock_fill_lock());

            // Single-exit block: re-check whichever CPU's cache we are now running on after
            // acquiring `fill_lock`, then exit `guard` by value before returning or calling into
            // the PMM (avoiding a SafeStack spill and out-of-line `drop_glue` call on `Overflow`).
            let pre_fill = {
                // SAFETY: Initialization, non-interrupt, and drop/exit preemption-reenable
                // flush-context preconditions are forwarded from the caller (`fill_lock` is a
                // `KMutex`, not a thread lock or local scheduler `queue_lock_`, and borrows
                // neither `Thread` nor `SchedulerState`). No other `CpuCacheGuard` for `self` is
                // live on this CPU, and `allocate_cache_pages` upholds its safety-usable invariant
                // (so the flush-context clause still holds at `guard.exit()`).
                let mut guard = unsafe { CpuCacheGuard::enter(self) };
                let state = guard.state_mut();
                let available = state.available_pages;
                let pre_fill = if requested <= available {
                    Self::allocate_cache_pages(state, requested_pages, out_pages.as_mut());
                    PreFillOutcome::Satisfied
                } else {
                    let refill_pages = self.reserve_pages.saturating_sub(available);
                    match requested_pages.checked_add(refill_pages) {
                        Some(total_pages) => {
                            count_miss_pages(requested);
                            PreFillOutcome::NeedAlloc { refill_pages, total_pages }
                        }
                        None => PreFillOutcome::Overflow,
                    }
                };
                guard.exit();
                pre_fill
            };

            match pre_fill {
                PreFillOutcome::Satisfied => Ok(()),
                PreFillOutcome::Overflow => Err(Status::NO_MEMORY),
                PreFillOutcome::NeedAlloc { refill_pages, total_pages } => {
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

                    // Single-exit block: re-disable preemption while still holding
                    // `initial_entry`'s `fill_lock`, and re-check the current CPU's occupancy in
                    // case we migrated CPUs (or raced with concurrent frees/allocations) during
                    // the PMM call.
                    // SAFETY: Initialization, non-interrupt, and drop/exit preemption-reenable
                    // flush-context preconditions are forwarded from the caller (`fill_lock` is a
                    // `KMutex`, not a thread lock or local scheduler `queue_lock_`, and borrows
                    // neither `Thread` nor `SchedulerState`). No other `CpuCacheGuard` for `self`
                    // is live on this CPU, and only non-blocking list/page-state/kcounter
                    // operations plus `allocate_cache_pages` and `complete_allocation` (both
                    // carrying safety-usable invariants) run before `guard.exit()`.
                    let mut guard = unsafe { CpuCacheGuard::enter(self) };
                    let mut state = guard.state_mut();

                    let outcome = if let Err(err) = status {
                        // Even if allocating all the pages failed, we may have received a few.
                        // Combine them with the current CPU's cache to see if we can satisfy the
                        // request, then move any excess above `reserve_pages` back into
                        // `alloc_list` so it is freed once `guard` and `fill_lock` exit.
                        let (before, available) = {
                            let fields = state.as_mut().project();
                            let before = *fields.available_pages;
                            debug_assert!(before <= self.reserve_pages);
                            let mut count = before;
                            let mut free_list = fields.free_list.list_mut();
                            while let Some(page) = alloc_list.as_mut().pop_front() {
                                // SAFETY:
                                // - `page.as_ref()`: freshly allocated by the PMM into
                                //   `alloc_list` and just popped, so non-null, aligned,
                                //   initialized, dereferenceable, and exclusively owned.
                                // - `set_state(CACHE)`: transitions our `ALLOC` page to `CACHE`.
                                // - `push_back_raw(page)`: valid unlinked node moved into
                                //   `free_list`.
                                unsafe {
                                    page.as_ref().set_state(VmPageState(vm_page_state::CACHE));
                                    free_list.as_mut().push_back_raw(page);
                                }
                                count += 1;
                            }
                            *fields.available_pages = count;
                            (before, count)
                        };
                        let result = if requested <= available {
                            Self::allocate_cache_pages(state.as_mut(), requested_pages, out_pages);
                            Ok(())
                        } else {
                            Err(err)
                        };
                        let fields = state.project();
                        let mut after = *fields.available_pages;
                        let mut free_list = fields.free_list.list_mut();
                        while after > self.reserve_pages {
                            let page = free_list.as_mut().pop_back().expect("free_list underflow");
                            // SAFETY:
                            // - `page.as_ref()`: just popped from `fields.free_list`, so non-null,
                            //   aligned, initialized, dereferenceable, and exclusively owned.
                            // - `set_state(ALLOC)`: restores `ALLOC` state before returning `page`
                            //   to the PMM via `page_list`.
                            // - `push_back_raw(page)`: valid unlinked node moved into
                            //   `alloc_list`.
                            unsafe {
                                page.as_ref().set_state(VmPageState(vm_page_state::ALLOC));
                                alloc_list.as_mut().push_back_raw(page);
                            }
                            after -= 1;
                        }
                        *fields.available_pages = after;
                        count_refill_pages(after.saturating_sub(before));
                        result
                    } else {
                        // SAFETY: `alloc_list` started empty (`PageList::new()`), `checked_add`
                        // computed `total_pages == requested_pages.get() + refill_pages` without
                        // overflow with `requested_pages: NonZeroUsize` (`>= 1`), and `status` is
                        // `Ok(())`, so `pmm::alloc_pages` (or `alloc_pages_one_by_one`) populated
                        // `alloc_list` with strictly more than `refill_pages` valid, exclusively
                        // owned, non-loaned `ALLOC`-state PMM pages not in any queue.
                        unsafe {
                            self.complete_allocation(
                                state,
                                refill_pages,
                                alloc_list,
                                excess_list.list_mut(),
                                out_pages,
                            );
                        }
                        Ok(())
                    };
                    guard.exit();
                    outcome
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
    use crate::vm::page_state::VmPageState;
    use crate::vm::page_state::bindings::vm_page_state;
    use crate::vm::pmm::{self, ALLOC_FLAG_CAN_WAIT};
    use core::cell::RefCell;
    use core::ffi::{c_int, c_void};
    use core::num::NonZeroUsize;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_false, expect_le, expect_ok, expect_true, unwrap_ok,
    };
    use zx_status::Status;

    const fn non_zero_pages(count: usize) -> NonZeroUsize {
        NonZeroUsize::new(count).expect("page count must be non-zero")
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

    /// Tests page cache allocation, refill, free, and random `SHOULD_WAIT` behavior.
    #[test]
    fn page_cache_tests() {
        const RESERVE_PAGES: usize = 8;
        let mut page_cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        expect_eq!(RESERVE_PAGES, page_cache.reserve_pages());

        page_cache.seed_random_should_wait();

        // Stay on one CPU during the following tests to verify numeric properties of
        // a single per-CPU cache. Accounting for CPU migration during the tests would
        // make them overly complicated for little value.
        let _restore_affinity = pin_current_thread();

        // A freshly created cache starts empty.
        // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in non-interrupt,
        // blockable `Running` context (no locks or current `Thread`/`SchedulerState` refs held),
        // and no `CpuCacheGuard` for `page_cache` is live on this pinned CPU.
        expect_eq!(0, unsafe { page_cache.available_pages() });

        // An allocation from an empty or insufficient page cache fills the cache AND
        // returns the pages requested.
        {
            const PAGE_COUNT: usize = RESERVE_PAGES / 2;
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `page_cache` is
            // live on this pinned CPU.
            assert_ok!(unsafe {
                page_cache.alloc(const { non_zero_pages(PAGE_COUNT) }, page_list.as_mut())
            });
            expect_eq!(PAGE_COUNT, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });
        }

        // An allocation from a sufficient page cache does not fill the cache AND
        // reduces the number of pages available.
        {
            const PAGE_COUNT: usize = RESERVE_PAGES / 2;
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe {
                page_cache.alloc(const { non_zero_pages(PAGE_COUNT) }, page_list.as_mut())
            });
            expect_eq!(PAGE_COUNT, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(PAGE_COUNT, unsafe { page_cache.available_pages() });
        }

        // An allocation that is too large for the page cache fills the cache AND
        // returns the pages requested.
        {
            const PAGE_COUNT: usize = RESERVE_PAGES * 2;
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe {
                page_cache.alloc(const { non_zero_pages(PAGE_COUNT) }, page_list.as_mut())
            });
            expect_eq!(PAGE_COUNT, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });
        }

        // Exercise basic free.
        {
            const PAGE_COUNT: usize = RESERVE_PAGES / 2;
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe {
                page_cache.alloc(const { non_zero_pages(PAGE_COUNT) }, page_list.as_mut())
            });
            expect_eq!(PAGE_COUNT, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES - PAGE_COUNT, unsafe { page_cache.available_pages() });

            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            unsafe { page_cache.free(page_list.as_mut()) };
            expect_eq!(0, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });
        }

        // Exercise intermixing small and oversized allocations and frees.
        {
            const LARGE_PAGE_COUNT: usize = RESERVE_PAGES * 2;
            stack_pin_init!(let large_list = PageList::new());
            // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe {
                page_cache.alloc(const { non_zero_pages(LARGE_PAGE_COUNT) }, large_list.as_mut())
            });
            expect_eq!(LARGE_PAGE_COUNT, large_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });

            const PAGE_COUNT: usize = 1;
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe { page_cache.alloc(NonZeroUsize::MIN, page_list.as_mut()) });
            expect_eq!(PAGE_COUNT, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES - PAGE_COUNT, unsafe { page_cache.available_pages() });

            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            unsafe { page_cache.free(large_list.as_mut()) };
            expect_eq!(0, large_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });

            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            unsafe { page_cache.free(page_list.as_mut()) };
            expect_eq!(0, page_list.iter().count());
            // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no
            // locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            expect_eq!(RESERVE_PAGES, unsafe { page_cache.available_pages() });
        }

        // Verify that random should wait will work by repeatedly allocating and freeing a
        // page until we get should wait.
        {
            // Allocate a page without SHOULD_WAIT to ensure that the cache has items.
            stack_pin_init!(let page_list = PageList::new());
            // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
            // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `page_cache`.
            assert_ok!(unsafe { page_cache.alloc(NonZeroUsize::MIN, page_list.as_mut()) });

            // Now repeatedly free and allocate this page until we get should wait.
            let status = loop {
                // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with
                // no locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for
                // `page_cache`.
                unsafe { page_cache.free(page_list.as_mut()) };
                // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with
                // no locks, `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for
                // `page_cache`.
                let res = unsafe {
                    page_cache.allocate(NonZeroUsize::MIN, ALLOC_FLAG_CAN_WAIT, page_list.as_mut())
                };
                if let Err(err) = res {
                    break err;
                }
            };
            expect_eq!(status.into_raw(), Status::SHOULD_WAIT.into_raw());
        }
    }

    /// Tests that PageList drop automatically frees unconsumed pages back to PMM.
    #[test]
    fn test_page_list_drop_frees_pages() {
        let cache = unwrap_ok!(PageCache::new(4));

        {
            stack_pin_init!(let pages = PageList::new());
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is live on
            // the calling CPU.
            assert_ok!(unsafe { cache.alloc(const { non_zero_pages(2) }, pages.as_mut()) });
            expect_false!(pages.is_empty());
            // Dropping `pages` without calling `cache.free`:
            // `PageList::drop` must safely return pages to the PMM without leaking.
        }
    }

    /// Tests that `complete_allocation` caps cached refill pages at `reserve_pages`.
    #[test]
    fn test_refill_caps_excess_on_warm_cache() {
        const RESERVE_PAGES: usize = 4;
        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));
        let _restore_affinity = pin_current_thread();

        // Fill the current CPU's cache to `RESERVE_PAGES`.
        stack_pin_init!(let seed = PageList::new());
        // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in non-interrupt,
        // blockable `Running` context (no locks or current `Thread`/`SchedulerState` refs held),
        // and no `CpuCacheGuard` for `cache` is live on this pinned CPU.
        assert_ok!(unsafe { cache.alloc(NonZeroUsize::MIN, seed.as_mut()) });
        // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in non-interrupt,
        // blockable `Running` context (no locks or current `Thread`/`SchedulerState` refs held),
        // and no `CpuCacheGuard` for `cache` is live on this pinned CPU.
        expect_eq!(RESERVE_PAGES, unsafe { cache.available_pages() });

        // Already-full destination CPU: return only the requested pages and route all refill
        // pages to `excess_list`.
        {
            stack_pin_init!(let alloc_list = PageList::new());
            stack_pin_init!(let excess_list = PageList::new());
            stack_pin_init!(let out_pages = PageList::new());
            assert_ok!(pmm::alloc_pages(2 + RESERVE_PAGES, 0, alloc_list.as_mut().list_mut()));
            {
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt, blockable `Running` context (no locks or current
                // `Thread`/`SchedulerState` refs held), no other `CpuCacheGuard` for `cache` is
                // live on this pinned CPU, and `complete_allocation` upholds its safety-usable
                // invariant (so the flush-context clause still holds when `guard` drops).
                let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
                // SAFETY: `assert_ok!(pmm::alloc_pages(...))` populated `alloc_list` with exactly
                // `2 + RESERVE_PAGES` valid, exclusively owned, non-loaned `ALLOC`-state PMM pages
                // not in any page queue.
                unsafe {
                    cache.complete_allocation(
                        guard.state_mut(),
                        RESERVE_PAGES,
                        alloc_list.as_mut().list_mut(),
                        excess_list.as_mut().list_mut(),
                        out_pages.as_mut(),
                    );
                }
            }
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and the prior `CpuCacheGuard` scope for `cache`
            // has ended on this pinned CPU.
            expect_eq!(RESERVE_PAGES, unsafe { cache.available_pages() });
            expect_eq!(2, out_pages.iter().count());
            expect_eq!(RESERVE_PAGES, excess_list.iter().count());
            expect_true!(alloc_list.is_empty());
            for page in out_pages.iter().chain(excess_list.iter()) {
                expect_true!(page.state() == VmPageState(vm_page_state::ALLOC));
            }
        }

        // Partially warm destination CPU: cache only enough refill pages to hit `RESERVE_PAGES`.
        {
            stack_pin_init!(let drain = PageList::new());
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is live on
            // this pinned CPU.
            assert_ok!(unsafe { cache.alloc(const { non_zero_pages(2) }, drain.as_mut()) });
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is live on
            // this pinned CPU.
            expect_eq!(2, unsafe { cache.available_pages() });

            stack_pin_init!(let alloc_list = PageList::new());
            stack_pin_init!(let excess_list = PageList::new());
            stack_pin_init!(let out_pages = PageList::new());
            assert_ok!(pmm::alloc_pages(2 + RESERVE_PAGES, 0, alloc_list.as_mut().list_mut()));
            {
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt, blockable `Running` context (no locks or current
                // `Thread`/`SchedulerState` refs held), no other `CpuCacheGuard` for `cache` is
                // live on this pinned CPU, and `complete_allocation` upholds its safety-usable
                // invariant (so the flush-context clause still holds when `guard` drops).
                let mut guard = unsafe { CpuCacheGuard::enter(&cache) };
                // SAFETY: `assert_ok!(pmm::alloc_pages(...))` populated `alloc_list` with exactly
                // `2 + RESERVE_PAGES` valid, exclusively owned, non-loaned `ALLOC`-state PMM pages
                // not in any page queue.
                unsafe {
                    cache.complete_allocation(
                        guard.state_mut(),
                        RESERVE_PAGES,
                        alloc_list.as_mut().list_mut(),
                        excess_list.as_mut().list_mut(),
                        out_pages.as_mut(),
                    );
                }
            }
            // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
            // non-interrupt, blockable `Running` context (no locks or current
            // `Thread`/`SchedulerState` refs held), and the prior `CpuCacheGuard` scope for `cache`
            // has ended on this pinned CPU.
            expect_eq!(RESERVE_PAGES, unsafe { cache.available_pages() });
            expect_eq!(2, out_pages.iter().count());
            expect_eq!(2, excess_list.iter().count());
            expect_true!(alloc_list.is_empty());
            for page in out_pages.iter().chain(excess_list.iter()) {
                expect_true!(page.state() == VmPageState(vm_page_state::ALLOC));
            }
        }
    }

    /// Tests that `requested_pages + refill_pages` overflow returns `Status::NO_MEMORY`.
    #[test]
    fn test_alloc_refill_overflow_returns_no_memory() {
        let cache = unwrap_ok!(PageCache::new(4));
        stack_pin_init!(let pages = PageList::new());
        // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in non-interrupt,
        // blockable `Running` context (no locks or current `Thread`/`SchedulerState` refs held),
        // and no `CpuCacheGuard` for `cache` is live on the calling CPU.
        let res = unsafe { cache.alloc(NonZeroUsize::MAX, pages.as_mut()) };
        expect_true!(res == Err(Status::NO_MEMORY));
        expect_true!(pages.is_empty());
    }

    /// Tests allocation and freeing on a cache configured with `reserve_pages == 0`.
    #[test]
    fn test_zero_reserve_cache() {
        let cache = unwrap_ok!(PageCache::new(0));
        expect_eq!(0, cache.reserve_pages());

        stack_pin_init!(let pages = PageList::new());
        // SAFETY: Initialized, non-interrupt, blockable `Running` test context with no locks,
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `cache`.
        expect_eq!(0, unsafe { cache.available_pages() });
        // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no locks,
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `cache`.
        assert_ok!(unsafe { cache.alloc(const { non_zero_pages(2) }, pages.as_mut()) });
        // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no locks,
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `cache`.
        expect_eq!(0, unsafe { cache.available_pages() });
        expect_eq!(2, pages.iter().count());
        // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no locks,
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `cache`.
        unsafe { cache.free(pages.as_mut()) };
        expect_true!(pages.is_empty());
        // SAFETY: Same initialized, non-interrupt, blockable `Running` test context with no locks,
        // `Thread`/`SchedulerState` refs, or live `CpuCacheGuard` for `cache`.
        expect_eq!(0, unsafe { cache.available_pages() });
    }

    /// Tests concurrent unpinned allocations and frees across multiple threads.
    #[test]
    fn test_concurrent_alloc_free_unpinned() {
        const WORKER_COUNT: usize = 4;
        const RESERVE_PAGES: usize = 4;
        const ITERATIONS: usize = 200;

        let cache = unwrap_ok!(PageCache::new(RESERVE_PAGES));

        extern "C" fn worker_fn(arg: *mut c_void) -> c_int {
            let ok = (unittest::subtest!(|| {
                // SAFETY: `arg` was produced by `core::ptr::from_ref(&cache)` on the parent test
                // thread's stack, so it is non-null, properly aligned, and points to an
                // initialized `PageCache` (`Sync`, mutated only through interior mutability) that
                // remains live until `thread.join(InstantMono::INFINITE)` returns (or panics)
                // below.
                let cache = unsafe { &*arg.cast::<PageCache>() };
                for i in 0..ITERATIONS {
                    let count = NonZeroUsize::MIN.saturating_add(i % (RESERVE_PAGES + 2));
                    stack_pin_init!(let pages = PageList::new());
                    // SAFETY: Worker thread runs with per-CPU/thread state initialized in
                    // non-interrupt, blockable `Running` context (no locks or current
                    // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is
                    // live on the calling CPU.
                    assert_ok!(unsafe { cache.alloc(count, pages.as_mut()) });
                    expect_eq!(count.get(), pages.iter().count());
                    // SAFETY: Worker thread runs with per-CPU/thread state initialized in
                    // non-interrupt, blockable `Running` context (no locks or current
                    // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is
                    // live on the calling CPU.
                    expect_le!(unsafe { cache.available_pages() }, RESERVE_PAGES);
                    // SAFETY: Worker thread runs with per-CPU/thread state initialized in
                    // non-interrupt, blockable `Running` context (no locks or current
                    // `Thread`/`SchedulerState` refs held), and no `CpuCacheGuard` for `cache` is
                    // live on the calling CPU.
                    unsafe { cache.free(pages.as_mut()) };
                    expect_true!(pages.is_empty());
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
            // initialized in place by `CpuCache::init` in `cache.per_cpu_caches`, so it is
            // non-null, aligned for `CpuCacheState`/`usize`, and valid for a `usize` read. Every
            // resumed worker was stored in `workers` before `resume()` (including before any early
            // `break` on `create_thread` failure) and joined via `join_worker`
            // (`InstantMono::INFINITE` with `.expect(...)`), establishing happens-before with all
            // worker writes. `cache` is stack-local (unreachable from other threads or interrupts)
            // and no `CpuCacheGuard` is live on this thread.
            let available = unsafe { (*entry.state.get()).available_pages };
            expect_le!(available, RESERVE_PAGES);
        }
    }
}
