// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::kernel::deadline::{Deadline, TimerSlack};
use crate::kernel::event::{AutounsignalEvent, Event};
use crate::kernel::relaxed_atomic::{RelaxedAtomicBool, RelaxedAtomicU32};
use crate::kernel::thread::{self, Thread, ThreadPtr};
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
use crate::vm::compressor::VmCompressor;
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::{VmPageState, page_state_to_string};
use crate::vm::physical_page_borrowing_config::PhysicalPageBorrowingConfig;
use crate::vm::vm::vm_ktrace_duration;
use crate::vm::vm_cow_pages::{EvictionAction, VmCowPages, VmCowReclaimType};
use crate::vm::{pmm, scanner};
#[cfg(debug_assertions)]
use core::cell::UnsafeCell;
use core::ffi::{CStr, c_void};
use core::marker::{PhantomData, PhantomPinned};
use core::mem::{ManuallyDrop, MaybeUninit};
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{
    AtomicBool, AtomicI64, AtomicPtr, AtomicU64, AtomicUsize, Ordering, fence,
};
use debug::kernel_oops;
use fbl::{BoundedVec, DoublyLinkedListContainable, RefPtr};
#[cfg(debug_assertions)]
use kalloc::prelude::*;
use kprint::{kformat, kprintln};
use ksync::{KMutex, LockToken, guarded, kcell_init};
use pin_init::{PinInit, pin_data, pin_init_array_from_fn};
use zx_types::ZX_TIME_INFINITE_PAST;

define_kcounter!(PQ_AGING_REASON_TIMEOUT, "pq.aging.reason.timeout", Sum);
define_kcounter!(PQ_AGING_REASON_ACTIVE_RATIO, "pq.aging.reason.active_ratio", Sum);
define_kcounter!(PQ_AGING_REASON_MANUAL, "pq.aging.reason.manual", Sum);
define_kcounter!(PQ_LRU_SPURIOUS_WAKEUP, "pq.lru.spurious_wakeup", Sum);
define_kcounter!(PQ_LRU_PAGES_EVICTED, "pq.lru.pages_evicted", Sum);
define_kcounter!(PQ_LRU_PAGES_COMPRESSED, "pq.lru.pages_compressed", Sum);
define_kcounter!(PQ_LRU_PAGES_DISCARDED, "pq.lru.pages_discarded", Sum);
define_kcounter!(PQ_LRU_SWEEPING_SKIPPED_UNLOAN, "pq.lru.sweeping_skipped_unloan", Sum);
define_kcounter!(PQ_ACCESSED_NORMAL, "pq.accessed.normal", Sum);
define_kcounter!(PQ_ACCESSED_NORMAL_SAME_QUEUE, "pq.accessed.normal_same_queue", Sum);
define_kcounter!(PQ_ACCESSED_ISOLATE, "pq.accessed.isolate", Sum);
define_kcounter!(PQ_ACCESSED_NOT_RECLAIM, "pq.accessed.not_reclaim", Sum);
define_kcounter!(PQ_PEEK_SYNC_AGING, "pq.peek.sync_aging", Sum);
define_kcounter!(PQ_PEEK_PROCESS_LRU, "pq.peek.process_lru", Sum);
define_kcounter!(PQ_PEEK_SYNC_AGING_ALL_INACTIVE, "pq.peek.sync_aging.all_inactive", Sum);
define_kcounter!(PQ_PEEK_PROCESS_LRU_ALL_INACTIVE, "pq.peek.process_lru.all_inactive", Sum);
define_kcounter!(PQ_FAILED_RECLAIM_ADDED, "pq.failed_reclaim.added", Sum);
define_kcounter!(PQ_FAILED_RECLAIM_REMOVED, "pq.failed_reclaim.removed", Sum);
define_kcounter!(PQ_FAILED_RECLAIM_MOVED, "pq.failed_reclaim.moved", Sum);
define_kcounter!(PQ_FAILED_RECLAIM_MAX, "pq.failed_reclaim.max", Max);

/// Used to identify the reason that aging is triggered, mostly for debugging and informational
/// purposes.
// Widened to 8 bytes so `Result<AgeReason, InstantMono>` lowers to a 16-byte `ScalarPair` instead
// of returning via a hidden `sret` slot.
#[repr(u64)]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum AgeReason {
    /// Aging occurred due to the maximum timeout being reached before any other reason could
    /// trigger.
    Timeout,
    /// The allowable ratio of active versus inactive pages was exceeded.
    ActiveRatio,
    /// An explicit call to RotatePagerBackedQueues caused aging. This would typically occur due to
    /// test code or via the kernel debug console.
    Manual,
}

/// Describes any action to take when processing the LRU queue. This is applied to pages that would
/// otherwise have to be moved from the old LRU queue into the isolate queue.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum LruAction {
    None,
    EvictOnly,
    CompressOnly,
    EvictAndCompress,
}

/// Helper struct to group queue length counts returned by [`PageQueues::queue_counts`].
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Counts {
    pub reclaim: [usize; NUM_RECLAIM],
    pub reclaim_isolate: usize,
    pub pager_backed_dirty: usize,
    pub anonymous: usize,
    pub wired: usize,
    pub anonymous_zero_fork: usize,
    pub failed_reclaim: usize,
    pub high_priority: usize,
}

/// Helper struct to group reclaimable and high-priority (reclamation-disabled) queue length counts
/// returned by [`PageQueues::get_reclaim_queue_counts`].
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub struct ReclaimCounts {
    pub total: usize,
    pub newest: usize,
    pub oldest: usize,
    /// Pages in `PageQueue::HIGH_PRIORITY` (reclamation disabled). Not included in `total`.
    pub high_priority: usize,
}

/// One-shot signal configuration for tracking when the inactive reclaimable page count exits
/// `[lower, upper]`.
#[derive(Copy, Clone)]
struct InactiveMemorySignal {
    lower: usize,
    upper: usize,
    event: NonNull<Event>,
}

/// Helper struct to group active and inactive page counts returned by
/// [`PageQueues::get_active_inactive_counts`].
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub struct ActiveInactiveCounts {
    /// Pages that would normally be available for eviction, but are presently considered active
    /// and so will not be evicted.
    pub active: usize,
    /// Pages that are available for eviction due to not presently being considered active.
    pub inactive: usize,
}

/// Used to represent and return page backlink information acquired whilst holding the page queue
/// lock. As a VMO may not destruct while it has pages in it, the cow RefPtr will always be valid,
/// although the page and offset contained here are not synchronized and must be separately
/// validated before use. This can be done by acquiring the returned vmo's lock and then validating
/// that the page is still contained at the offset.
#[derive(Clone)]
pub struct VmoBacklink {
    pub cow: Option<RefPtr<VmCowPages>>,
    pub page: VmPagePtr,
    pub offset: u64,
}

impl core::fmt::Debug for VmoBacklink {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VmoBacklink")
            .field("cow", &self.cow.as_ref().map(|c| c.as_raw()))
            .field("page", &self.page)
            .field("offset", &self.offset)
            .finish()
    }
}

/// Specifies the indices for both the page_queues and the page_queue_counts
#[repr(transparent)]
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct PageQueue(u8);

impl PageQueue {
    const NONE: Self = Self(0);
    const ANONYMOUS: Self = Self(1);
    const WIRED: Self = Self(2);
    const HIGH_PRIORITY: Self = Self(3);
    const ANONYMOUS_ZERO_FORK: Self = Self(4);
    const PAGER_BACKED_DIRTY: Self = Self(5);
    const FAILED_RECLAIM: Self = Self(6);
    const RECLAIM_ISOLATE: Self = Self(7);
    const RECLAIM_BASE: Self = Self(8);
    const RECLAIM_LAST: Self = Self(Self::RECLAIM_BASE.0 + NUM_RECLAIM as u8 - 1);
    const NUM_QUEUES: Self = Self(Self::RECLAIM_LAST.0 + 1);
}

// Ensure that the reclaim queue counts are always at the end.
zr::static_assert!(PageQueue::RECLAIM_LAST.0 + 1 == PageQueue::NUM_QUEUES.0);

/// The number of reclamation queues is slightly arbitrary, but to be useful you want at least 3
/// representing
///  * Very new pages that you probably don't want to evict as doing so probably implies you are in
///    swap death
///  * Slightly old pages that could be evicted if needed
///  * Very old pages that you'd be happy to evict
///
/// With two active queues 8 page queues are used so that there is some fidelity of information
/// in the inactive queues. Additional queues have reduced value as sufficiently old pages
/// quickly become equivalently unlikely to be used in the future.
pub const NUM_RECLAIM: usize = 8;

/// Two active queues are used to allow for better fidelity of active information. This prevents
/// a race between aging once and needing to collect/harvest age information.
pub const NUM_ACTIVE_QUEUES: usize = 2;

const MB: usize = 1024 * 1024;

/// The amount of pages that will have to move around the queues before the active/inactive
/// ratio and any armed `inactive_memory_signal` are re-checked. This therefore represents how much
/// error the active ratio aging process or lazy inactive-count signal might have, or how delayed
/// the MRU generation might be. In the worst case once the active ratio is triggered or an
/// inactive-count bound is crossed, this value is how much page data needs to then change queues
/// before the check happens.
pub const ACTIVE_INACTIVE_ERROR_MARGIN: usize = (2 * MB) / page::SIZE;
// Must be a power of two so `record_active_ratio_skips` divides the `u64` counter space into
// equal-sized buckets across wraparound.
zr::static_assert!(ACTIVE_INACTIVE_ERROR_MARGIN.is_power_of_two());

// Needs to be at least one non-active queue
zr::static_assert!(NUM_RECLAIM > NUM_ACTIVE_QUEUES);

/// In addition to active and inactive, we want to consider some of the queues as 'oldest' to
/// provide an additional way to limit eviction. Presently the processing of the LRU queue to
/// make room for aging is not integrated with the Evictor, and so will not trigger eviction,
/// therefore to have a non-zero number of pages ever appear in an oldest queue for eviction the
/// last two queues are considered the oldest.
pub const NUM_OLDEST_QUEUES: usize = 2;
zr::static_assert!(NUM_OLDEST_QUEUES + NUM_ACTIVE_QUEUES <= NUM_RECLAIM);

/// Number of different isolate queues that are available. Different isolate queues allow for
/// separating isolate pages into different buckets such that more nuanced choices on what page
/// to reclaim can be made.
///
/// We use 2 queues to separate "Don't Need" pages (high reclamation priority, index 0) from
/// standard aged pages (standard reclamation priority, index 1).
pub const ISOLATE_QUEUE_DONT_NEED: usize = 0;
pub const ISOLATE_QUEUE_STANDARD: usize = 1;
pub const NUM_ISOLATE_QUEUES: usize = 2;

zr::static_assert!(ISOLATE_QUEUE_DONT_NEED < NUM_ISOLATE_QUEUES);
zr::static_assert!(ISOLATE_QUEUE_STANDARD < NUM_ISOLATE_QUEUES);
zr::static_assert!(ISOLATE_QUEUE_DONT_NEED < ISOLATE_QUEUE_STANDARD);

const DEFAULT_MIN_MRU_ROTATE_TIME: DurationMono = DurationMono::from_seconds(5);
const DEFAULT_MAX_MRU_ROTATE_TIME: DurationMono = DurationMono::from_seconds(5);

/// This is presently an arbitrary constant, since the min and max mru rotate time are currently
/// fixed at the same value, meaning that the active ratio can not presently trigger, or
/// prevent, aging.
const DEFAULT_ACTIVE_RATIO_MULTIPLIER: u64 = 0;

/// When holding the PageQueue lock, and performing an operation on an arbitrary number of pages,
/// the "operation batch size" controls the number of pages for which the lock will be held before
/// checking for contention and potentially releasing the lock if contended, allowing other
/// operations to proceed.
const OP_BATCH_SIZE: usize = 64;

/// Removes `page` from its intrusive doubly-linked list node in O(1) time without knowing which
/// list it belongs to, matching C++ `internal_erase`.
///
/// # Safety
///
/// Caller must guarantee that the `list_lock` guarding the containing list is held and `page` is
/// currently in an intrusive container.
#[inline]
unsafe fn remove_page_from_list_node(page: &VmPage) {
    // SAFETY: Caller guarantees `list_lock` is held and `page` is in an untracked
    // `VmPageDoublyLinkedList`.
    unsafe {
        let _ = fbl::remove_from_container::<VmPage, fbl::DefaultObjectTag, NonNull<VmPage>>(page);
    }
}

/// What [`PageQueues::process_lru_queue_impl`] does with isolated pages.
#[derive(Copy, Clone, PartialEq, Eq)]
enum ProcessLruMode {
    /// Apply the configured [`LruAction`].
    ApplyAction,
    /// Leave the pages in the isolate list and return the first one.
    Peek,
}

// The None is needed since to know if a page can be reclaimed by the current LruAction a RefPtr
// to the VMO must first be created. If the page shouldn't be reclaimed the RefPtr must not be
// dropped till outside the lock, in case it's the last ref. The None action provides a way to
// retain these RefPtrs and have them dropped outside the lock.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ListAction {
    None,
    ReplaceWithLoaned,
    Reclaim,
}

const MAX_DEFERRED_COUNT: usize = 16;

// Used to represent page backlink information acquired whilst holding the page queue lock, paired
// with the deferred `ListAction` to perform once the lock is dropped. As a VMO may not destruct
// while it has pages in it, the cow RefPtr will always be valid, although the page and offset
// contained here are not synchronized and must be separately validated before use. This can be done
// by acquiring the returned vmo's lock and then validating that the page is still contained at the
// offset.
struct LruIsolateItem {
    cow: RefPtr<VmCowPages>,
    page: VmPagePtr,
    offset: u64,
    action: ListAction,
}

// Helper class for building an isolate list for deferred processing when acting on the LRU queues.
// Pages are added while the page queues lock is held, and processed once the lock is dropped.
// Statically sized with the maximum number of items it might need to hold and it is an error to
// attempt to add more than this many items, as flush() cannot automatically be called due to
// incompatible locking requirements between flushing and adding items.
struct LruIsolate {
    // Cache of the PageQueues LruAction for checking what to do with different reclaimable pages.
    lru_action: LruAction,
    // List of pages and the actions to perform on them.
    items: ManuallyDrop<BoundedVec<LruIsolateItem, MAX_DEFERRED_COUNT>>,
}

impl LruIsolate {
    /// Creates an empty `LruIsolate` batch.
    ///
    /// # Safety
    ///
    /// The caller must ensure that [`Self::flush`] and [`Drop::drop`] on the returned `LruIsolate`
    /// only execute in blockable thread context when no `VmCowPages` lock, spinlock,
    /// current-thread lock, or active `ChainLockTransaction` is held (flushing may block during
    /// compression and acquire VMO locks).
    const unsafe fn new() -> Self {
        Self { lru_action: LruAction::None, items: ManuallyDrop::new(BoundedVec::new()) }
    }

    // Sets the LRU action, this allows the object construction to happen without the page queues
    // lock, where as setting the LruAction can be done within it.
    fn set_lru_action(&mut self, lru_action: LruAction) {
        self.lru_action = lru_action;
    }

    // Checks if there is space for additional pages to be added. If `true` the `add_*` methods
    // must not be called.
    #[inline]
    fn is_full(&self) -> bool {
        self.items.is_full()
    }

    /// # Safety
    ///
    /// Caller must ensure `!self.is_full()`, `page` is owned by `cow` (in the `OBJECT` state) and
    /// currently assigned to `PageQueues`, and `_token` proves the `list_lock` is held.
    #[inline]
    unsafe fn add_internal(
        &mut self,
        cow: Option<RefPtr<VmCowPages>>,
        page: VmPagePtr,
        action: ListAction,
        _token: &LockToken<'_, PageQueuesListLockClass>,
    ) {
        debug_assert!(cow.is_some());
        debug_assert!(!self.is_full());
        if let Some(cow) = cow {
            // SAFETY: Caller guarantees `page` is a valid `VmPagePtr` in the `OBJECT` state under
            // `list_lock`.
            let offset = unsafe { page.get_page_offset() };
            // SAFETY: The caller guarantees `!self.is_full()`, so `self.items.len()` is less than
            // `MAX_DEFERRED_COUNT` by the safety-usable invariant of `BoundedVec::is_full`.
            unsafe { self.items.push_unchecked(LruIsolateItem { cow, page, offset, action }) };
        }
    }

    /// Adds a page to be potentially replaced with a loaned page.
    ///
    /// # Safety
    ///
    /// Caller must ensure `!self.is_full()`, `page` is owned by a VMO (in the `OBJECT` state) and
    /// currently assigned to a reclaim queue of `PageQueues`, and `token` proves the `list_lock`
    /// is held.
    #[inline]
    unsafe fn add_loan_replacement(
        &mut self,
        page: VmPagePtr,
        token: &LockToken<'_, PageQueuesListLockClass>,
    ) {
        // SAFETY: Caller guarantees `page` is a valid `VmPagePtr` attached to a VM object.
        let raw_page = unsafe { page.as_ref() };
        debug_assert!(!raw_page.is_loaned());
        // SAFETY: `raw_page` is in the `OBJECT` state under `list_lock`.
        let cow_ptr = unsafe { raw_page.get_object() };
        debug_assert!(!cow_ptr.is_null());
        // If the VMO does not support borrowing then skip enqueuing the RefPtr, since the
        // replace_page_with_loaned can never succeed anyway.
        // SAFETY: `cow_ptr` is a non-null, aligned `VmCowPages` pointer kept alive by `page`'s
        // membership in `PageQueues` under `list_lock` (a VMO cannot be destroyed while it has
        // pages in `PageQueues`).
        if !unsafe { VmCowPages::from_raw_ref(cow_ptr.cast()) }.can_borrow() {
            return;
        }
        // SAFETY: `cow_ptr` is a valid `VmCowPages` with a positive reference count kept alive by
        // `page` under `list_lock`.
        let cow_ref = unsafe { VmCowPages::upgrade_from_raw(cow_ptr.cast()) };
        debug_assert!(cow_ref.is_some());
        // SAFETY: Caller guarantees `!self.is_full()` and `page` is in the `OBJECT` state under
        // `list_lock`.
        unsafe {
            self.add_internal(cow_ref, page, ListAction::ReplaceWithLoaned, token);
        }
    }

    /// Add a page to be reclaimed. Actual reclamation will only be done if the `set_lru_action` is
    /// compatible with the page and its VMO owner.
    ///
    /// # Safety
    ///
    /// Caller must ensure `!self.is_full()`, `page` is owned by a VMO (in the `OBJECT` state) and
    /// currently assigned to a reclaim queue of `PageQueues`, and `token` proves the `list_lock`
    /// is held.
    #[inline]
    unsafe fn add_reclaimable(
        &mut self,
        page: VmPagePtr,
        token: &LockToken<'_, PageQueuesListLockClass>,
    ) {
        if self.lru_action == LruAction::None {
            return;
        }
        // SAFETY: Caller guarantees `page` is a valid `VmPagePtr` attached to a VM object.
        let raw_page = unsafe { page.as_ref() };
        // SAFETY: `raw_page` is in the `OBJECT` state under `list_lock`.
        let cow_ptr = unsafe { raw_page.get_object() };
        debug_assert!(!cow_ptr.is_null());
        // Need to get the cow refptr before we can check if our lru action is appropriate for this
        // page.
        // SAFETY: `cow_ptr` is a non-null, aligned `VmCowPages` pointer with a positive reference
        // count kept alive by `page` under `list_lock`.
        let cow_ref = unsafe { VmCowPages::upgrade_from_raw(cow_ptr.cast()) };
        debug_assert!(cow_ref.is_some());
        if self.lru_action == LruAction::EvictAndCompress
            || cow_ref.as_ref().is_some_and(|cow| {
                (cow.can_evict() || cow.is_discardable())
                    == (self.lru_action == LruAction::EvictOnly)
            })
        {
            // SAFETY: Caller guarantees `!self.is_full()` and `page` is in the `OBJECT` state
            // under `list_lock`.
            unsafe {
                self.add_internal(cow_ref, page, ListAction::Reclaim, token);
            }
        } else {
            // Must not let the cow refptr get dropped till after the lock, so even if not
            // reclaiming must keep this entry.
            // SAFETY: Caller guarantees `!self.is_full()` and `page` is in the `OBJECT` state
            // under `list_lock`.
            unsafe {
                self.add_internal(cow_ref, page, ListAction::None, token);
            }
        }
    }

    // Performs any pending operations on the stored pages.
    // Requires PageQueues lock NOT be held
    fn flush(&mut self) {
        let count = self.items.len();
        if count == 0 {
            return;
        }
        // SAFETY: `0 <= MAX_DEFERRED_COUNT`, and the length shrinks, so no slot has to be
        // initialized. After this call `self.items` is empty and neither reads nor drops the
        // `count` items; they stay initialized in the first `count` spare slots, and only this
        // function uses them from here on.
        unsafe { self.items.set_len(0) };
        let items = &mut self.items.spare_capacity_mut()[..count];

        // Compression state will be lazily instantiated if needed, and then used for any remaining
        // pages in the list. Any items prior to the first Reclaim item are processed without
        // holding the compressor.
        let first_reclaim = items
            .iter()
            // SAFETY: By the safety-usable invariant of `BoundedVec::spare_capacity_mut`, the
            // slots in `items` are the `count` items that `set_len` leaked, so each is
            // initialized, and none has been read out yet.
            .position(|item| unsafe { item.assume_init_ref() }.action == ListAction::Reclaim)
            .unwrap_or(count);
        let (before_reclaim, from_reclaim) = items.split_at_mut(first_reclaim);
        if first_reclaim > 0 {
            // SAFETY: Every slot in `before_reclaim` is initialized, none has been read out yet,
            // and this function does not touch `before_reclaim` again. `compressor` is `None`,
            // and by `LruIsolate::new`'s `# Safety` no `VmCowPages` lock, spinlock,
            // current-thread lock, or `ChainLockTransaction` is held.
            unsafe {
                Self::flush_range(before_reclaim, None);
            }
        }

        // Attempt to acquire any compressor that might exist, unless only evicting. Note that if
        // LruAction::None we would not have enqueued any Reclaim pages, so we can just check for
        // EvictOnly.
        if first_reclaim < count {
            if self.lru_action != LruAction::EvictOnly
                && let Some(comp) = pmm::get_page_compression()
            {
                pin_init::stack_pin_init!(let compressor_guard = comp.acquire_compressor());
                // SAFETY: Every slot in `from_reclaim` is initialized, none has been read out yet,
                // and this function does not touch `from_reclaim` again. `compressor_guard`
                // exclusively owns an idle compressor from the global
                // `pmm::get_page_compression()` instance, and by `LruIsolate::new`'s `# Safety` no
                // `VmCowPages` lock, spinlock, current-thread lock, or `ChainLockTransaction` is
                // held.
                unsafe {
                    Self::flush_range(from_reclaim, Some(compressor_guard.get()));
                }
            } else {
                // SAFETY: Every slot in `from_reclaim` is initialized, none has been read out yet,
                // and this function does not touch `from_reclaim` again. `compressor` is `None`,
                // and by `LruIsolate::new`'s `# Safety` no `VmCowPages` lock, spinlock,
                // current-thread lock, or `ChainLockTransaction` is held.
                unsafe {
                    Self::flush_range(from_reclaim, None);
                }
            }
        }
    }

    /// Performs the pending operations for the items in `items`, consuming and dropping them.
    ///
    /// # Safety
    ///
    /// * Every slot in `items` must hold an initialized `LruIsolateItem` that nothing else reads
    ///   or drops, and the caller must not read or drop any slot of `items` after the call.
    /// * If `compressor` is `Some(c)`, the caller must exclusively own `c`, `c` must be idle
    ///   (armable via [`VmCompressor::arm`]), and `c` must belong to the global
    ///   `pmm::get_page_compression()` instance.
    /// * No `VmCowPages` lock, spinlock, current-thread lock, or active `ChainLockTransaction` may
    ///   be held (blockable thread context; reclamation may block and acquire VMO locks).
    unsafe fn flush_range(
        items: &mut [MaybeUninit<LruIsolateItem>],
        compressor: Option<&VmCompressor>,
    ) {
        for slot in items {
            // SAFETY: The caller guarantees that `slot` is initialized and that nothing else reads
            // or drops it, and the loop visits each slot once, so it has not been read before.
            // The read moves the item out: `item` is now its only owner, and the caller does not
            // read or drop `slot` again.
            let item = unsafe { slot.assume_init_read() };
            if item.action == ListAction::ReplaceWithLoaned {
                // Only replace with a loaned page if background borrowing/sweeping is still
                // active. We avoid calling replace_page_with_loaned if active unloans are in
                // progress to prevent lock contention on paged_vmo_lock and redundant
                // borrowing/reclaiming work.
                // Note that checking is_borrowing_active() during the initial sweep logic in
                // process_lru_queue is not sufficient because an unloan can start in the window
                // after process_lru_queue evaluates the flag but before we flush the deferred
                // list.
                if PhysicalPageBorrowingConfig::get().is_borrowing_active() {
                    // We ignore the return value because the page may have moved, become pinned,
                    // we may not have any free loaned pages any more, or the VmCowPages may not be
                    // able to borrow.
                    let _ = item.cow.replace_page_with_loaned(item.page, item.offset);
                }
            } else if item.action == ListAction::Reclaim {
                // If using a compressor, make sure it is Armed between reclamations.
                if let Some(c) = compressor
                    && c.arm().is_err()
                {
                    // Continue processing as we might still be able to evict and we need to clear
                    // all the refptrs as well.
                    continue;
                }
                // SAFETY: Per `# Safety`, `compressor` (if `Some`) is exclusively owned, belongs to
                // the global `VmCompression`, and was just armed into the `Ready` state above; no
                // `VmCowPages` lock, spinlock, current-thread lock, or `ChainLockTransaction` is
                // held.
                let reclaimed = unsafe {
                    item.cow.reclaim_page(
                        item.page,
                        item.offset,
                        EvictionAction::FollowHint,
                        compressor,
                    )
                };
                if let Ok(success) = reclaimed {
                    let num_pages = success.num_pages;
                    let num_loaned_pages = success.num_loaned_pages;

                    if num_pages > 0 || num_loaned_pages > 0 {
                        match success.type_ {
                            VmCowReclaimType::Evict => {
                                PQ_LRU_PAGES_EVICTED.add((num_pages + num_loaned_pages) as i64);
                            }
                            VmCowReclaimType::Discard => {
                                debug_assert_eq!(num_loaned_pages, 0);
                                PQ_LRU_PAGES_DISCARDED.add(num_pages as i64);
                            }
                            VmCowReclaimType::Compress => {
                                debug_assert_eq!(num_loaned_pages, 0);
                                PQ_LRU_PAGES_COMPRESSED.add(num_pages as i64);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Drop for LruIsolate {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Allocated pages that are part of the cow pages in a VmObjectPaged can be placed in a page queue.
/// The page queues provide a way to
///  * Classify and group pages across VMO boundaries
///  * Retrieve the VMO that a page is contained in (via a back reference stored in the vm_page_t)
///
/// Once a page has been placed in a page queue its queue_node becomes owned by the page queue and
/// must not be used until the page has been [`PageQueues::remove`]'d. It is not sufficient to call
/// list_delete on the queue_node yourself as this operation is not atomic and needs to be performed
/// whilst holding the [`PageQueues`] `list_lock`.
#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct PageQueues {
    /// The `list_lock` is used to protect the linked lists queues as these cannot be implemented
    /// with atomics. A few related members are also protected with this lock, such as the isolate
    /// cursor. The purpose of this separate spinlock, compared to the general `lock`, is so that
    /// latency sensitive operations, such as adding / removing pages, that only need to modify the
    /// list, can happen without false contention with other page queues operations.
    #[mutex]
    list_lock: KMutex<TrackedCriticalMutex>,

    /// General lock used to protect all logic and members that are not part of critical latency
    /// sensitive operations.
    /// Where both locks need to be acquired, `lock` must be acquired prior to the `list_lock`.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,

    /// Externally supplied event that we should signal anytime aging occurs.
    // Safety invariant: If `Some(ptr)`, `ptr` points to a valid, initialized `Event` that
    // remains live for as long as it is registered (until unregistered via
    // `set_aging_event(None)` or `PageQueues` is dropped).
    #[guarded_by(lock)]
    aging_event: Option<NonNull<Event>>,

    /// Externally supplied one-shot event signaled when the inactive reclaimable page count falls
    /// outside `[lower, upper]`. Checked lazily via `ACTIVE_INACTIVE_ERROR_MARGIN` as well as on
    /// aging and `enable_anonymous_reclaim`.
    // Safety invariant: If `Some(sig)`, `sig.event` is properly aligned, dereferenceable for
    // `size_of::<Event>()` bytes within a single live allocation, and points to an initialized,
    // pinned `Event` that stays pinned, live, and valid for shared `&Event` access from any thread
    // (no `&mut Event` created and no mutation outside `UnsafeCell`) until a call to
    // `clear_inactive_memory_signal` or `set_inactive_memory_signal` that happens after the
    // registering call returns completes, or `PageQueues`'s destructor completes. Firing the
    // one-shot signal alone does not end this obligation.
    #[guarded_by(lock)]
    inactive_memory_signal: Option<InactiveMemorySignal>,

    /// Records whether or not the active aging via the mru thread should be disabled or not.
    #[guarded_by(lock)]
    aging_disabled: bool,

    /// Time at which the `mru_gen` was last incremented.
    // TODO(https://fxbug.dev/549881466): This should be a InstantMono (which is just an i64), but
    // Rust does not yet support arbitrary atomic types like this, even when an
    // #[repr(transparent)]
    last_age_time: AtomicI64,

    /// Reason the last aging event happened, this is purely for informational/debugging purposes.
    /// Initialized to Timeout as a somewhat arbitrary choice.
    #[guarded_by(lock)]
    last_age_reason: AgeReason,

    /// Tracks whether the active ratio has been tripped and should contribute as an aging trigger.
    /// This is stored as a boolean so that it is sticky in the advent of a race with additional
    /// modifications to the page queues. Were this not sticky then, in the absence of a debounce
    /// threshold, we could repeatedly trigger the active ratio on and off, causing the aging
    /// thread to repeatedly wake up, miss the trigger, and do nothing.
    #[guarded_by(lock)]
    active_ratio_triggered: bool,

    /// Used to signal the mru thread that it should wake up and check if the mru generation needs
    /// incrementing. This must be signaled if `active_ratio_triggered` transitions false->true or
    /// if the `lru_gen` is incremented. Over signalling is safe, just less efficient. Only the mru
    /// thread is permitted to wait on this.
    #[pin]
    mru_event: AutounsignalEvent,

    /// Used to signal the lru thread that it should wake up and check if the lru queue needs
    /// processing. This must be signaled if the `mru_gen` is modified such that the lru queue
    /// needs processing. Over signalling is safe, just less efficient. Only the lru thread is
    /// permitted to wait on this.
    #[pin]
    lru_event: AutounsignalEvent,

    /// What to do with pages when processing the LRU queue.
    #[guarded_by(lock)]
    lru_action: LruAction,

    /// The page queues are placed into an array, indexed by page queue, for consistency and
    /// uniformity of access. This does mean that the list for PageQueueNone does not actually have
    /// any pages in it, and should always be empty.
    /// The reclaimable queues are the more complicated as, unlike the other categories, pages can
    /// be in one of the queues, and can move around. The reclaimable queues themselves store pages
    /// that are roughly grouped by their last access time. The relationship is not precise as
    /// pages are not moved between queues unless it becomes strictly necessary. This is in
    /// contrast to the queue counts that are always up to date.
    ///
    /// What this means is that the `VmPage::page_queue` index is always up to do date, and the
    /// `page_queue_counts` represent an accurate count of pages with that `VmPage::page_queue`
    /// index, but counting the pages actually in the linked list may not yield the correct number.
    ///
    /// New reclaimable pages are always placed into the queue associated with the MRU generation.
    /// If they get accessed the `VmPage::page_queue` gets updated along with the counts. At some
    /// point the LRU queue will get processed and this will cause pages to get relocated to their
    /// correct list.
    ///
    /// Consider the following example:
    ///
    /// ```text
    ///  LRU  MRU            LRU  MRU            LRU   MRU            LRU   MRU        MRU  LRU
    ///    |  |                |  |                |     |              |     |            |  |
    ///    |  |    Insert A    |  |    Age         |     |  Touch A     |     |  Age       |  |
    ///    V  v    Queue=2     v  v    Queue=2     v     v  Queue=3     v     v  Queue=3   v  v
    /// [][ ][ ][] -------> [][ ][a][] -------> [][ ][a][ ] -------> [][ ][a][ ] -------> [ ][ ][a][]
    /// ```
    ///
    /// At this point page A, in its `VmPage`, has its queue marked as 3, and the
    /// `page_queue_counts` are {0,0,1,0}, but the page itself remains in the linked list for queue
    /// 2. If the LRU queue is then processed to increment it we would do.
    ///
    /// ```text
    ///  MRU  LRU             MRU  LRU            MRU    LRU
    ///    |  |                 |    |              |      |
    ///    |  |       Move LRU  |    |    Move LRU  |      |
    ///    V  v       Queue=3   v    v    Queue=3   v      v
    ///   [ ][ ][a][] -------> [ ][][a][] -------> [][ ][][a]
    /// ```
    ///
    /// In the second processing of the LRU queue it gets noticed that the page, based on
    /// `VmPage::page_queue`, is in the wrong queue and gets moved into the correct one.
    ///
    /// For specifics on how LRU and MRU generations map to LRU and MRU queues, see comments on
    /// `lru_gen` and `mru_gen`.
    #[guarded_by(list_lock)]
    #[pin]
    page_queues: [VmPageDoublyLinkedList; PageQueue::NUM_QUEUES.0 as usize],

    /// When a page is in the PageQueueReclaimIsolate state, instead of being in the `page_queues`
    /// list it is in, potentially one of several different, `isolate_queues` lists. This is just
    /// an implementation simplification as there's no need to 'save' the memory of the unused
    /// list_node_t in the other `page_queues` array. Note that PageQueueReclaimIsolate state is
    /// not a queue index, i.e. a page will have the PageQueueReclaimIsolate state irrespective
    /// of which `isolate_queues` list it is in.
    /// Pages in the PageQueueReclaimIsolate state are always exactly in the `isolate_queues` list,
    /// and similarly any page in the `isolate_queues` list is exactly in the
    /// PageQueueReclaimIsolate state. In this way the `isolate_queues` are considered reclaimable,
    /// and are part of active/inactive tracking, but do not support the
    /// [`PageQueues::mark_accessed`] fastpath.
    #[guarded_by(list_lock)]
    #[pin]
    isolate_queues: [VmPageDoublyLinkedList; NUM_ISOLATE_QUEUES],

    /// The generation counts are monotonic increasing counters and used to represent the effective
    /// age of the oldest and newest reclaimable queues. The page queues themselves are treated as
    /// a fixed size circular buffer that the generations map onto. This means all pages in the
    /// system have an age somewhere in `[lru_gen, mru_gen]` and so the lru and mru generations
    /// cannot drift apart by more than [`PageQueues::NUM_RECLAIM`], otherwise there would not
    /// be enough queues.
    /// A pages age being between `[lru_gen, mru_gen]` is not an invariant as
    /// [`PageQueues::mark_accessed`] can race and mark pages as being in an invalid queue. This
    /// race will get noticed when the LRU queue is processed and the page will get updated at that
    /// point to have a valid queue. Importantly, whilst pages can think they are in a queue that
    /// is invalid, only valid linked lists in the `page_queues` will ever have pages in them.
    /// This invariant is easy to enforce as the `page_queues` are updated under a lock.
    /// These are atomic so they can be safely read without the lock held, however they are always
    /// modified with the lock hold.
    lru_gen: AtomicU64,
    mru_gen: AtomicU64,

    /// Tracks the counts of pages in each queue in O(1) time complexity. As pages are moved
    /// between queues, the corresponding source and destination counts are decremented and
    /// incremented, respectively.
    ///
    /// The first entry of the array is left special: it logically represents pages not in any
    /// queue. For simplicity, it is initialized to zero rather than the total number of pages in
    /// the system. Consequently, the value of this entry is a negative number with absolute value
    /// equal to the total number of pages in all queues. This approach avoids unnecessary branches
    /// when updating counts.
    page_queue_counts: [AtomicUsize; PageQueue::NUM_QUEUES.0 as usize],

    /// Monotonic wrapping count of pages that have moved queue, used to lazily trigger active-ratio
    /// recalculation and `inactive_memory_signal` checks once per [`ACTIVE_INACTIVE_ERROR_MARGIN`]
    /// pages. Updated solely via `fetch_add(..., Ordering::Release)` RMWs (never reset) so a
    /// preempted crossing thread cannot stall subsequent crossings, and paired with an
    /// `Ordering::Acquire` fence on each crossing so the crossing thread observes all preceding
    /// `page_queue_counts` updates via the release sequence while skipping lock acquisition on
    /// [`PageQueues::mark_accessed`] and other queue mutations between checks.
    lazy_active_ratio_aging_skips: AtomicU64,

    /// Tracks the number of consecutive LRU queue processing iterations that skipped sweeping due
    /// to active unloans.
    consecutive_skipped_sweeps: RelaxedAtomicU32,

    /// Track the mru and lru threads and have a signalling mechanism to shut them down.
    shutdown_threads: AtomicBool,
    /// Handle to the MRU aging background thread, if started.
    // Safety invariant: Either null or points to a live kernel `Thread` created by `start_threads`
    // via `thread::create_with_priority` that has not yet been swapped out and joined by
    // `stop_threads`. Modified only under `lock`.
    mru_thread: AtomicPtr<Thread>,
    /// Handle to the LRU processing background thread, if started.
    // Safety invariant: Either null or points to a live kernel `Thread` created by `start_threads`
    // via `thread::create_with_priority` that has not yet been swapped out and joined by
    // `stop_threads`. Modified only under `lock`.
    lru_thread: AtomicPtr<Thread>,

    /// Debug compressor is only available when debug asserts are also enabled. This ensures it can
    /// never have an impact on production builds.
    ///
    /// As the #[guarded] macro does not support #[cfg] members in #[guarded_by] annotates this is
    /// manually wrapped in an UnsafeCell and its access is controlled by list_lock.
    // Safety invariant: Reads and writes of the `Option` are synchronized by `list_lock`. Once
    // initialized from `None` to `Some` in `start_debug_compressor` (enforced by
    // `assert!(dc.is_none())`), the pinned `Box<DebugCompressor>` is never replaced or dropped
    // until `PageQueues` is destroyed, allowing shared `&DebugCompressor` references obtained
    // under `list_lock` to be used after releasing `list_lock`.
    #[cfg(debug_assertions)]
    debug_compressor:
        UnsafeCell<Option<Pin<kalloc::Box<super::debug_compressor::DebugCompressor>>>>,

    /// Queue rotation parameters. Set under `lock` in `start_threads` and read under `lock` in
    /// `get_age_reason_locked`.
    #[guarded_by(lock)]
    min_mru_rotate_time: DurationMono,
    /// Maximum duration before forcing MRU queue rotation.
    #[guarded_by(lock)]
    max_mru_rotate_time: DurationMono,

    /// Determines if anonymous zero page forks are placed in the zero fork queue or in the
    /// reclaimable queue.
    zero_fork_is_reclaimable: RelaxedAtomicBool,

    /// Determines if anonymous pages are placed in the reclaimable queues, or in their own non
    /// aging anonymous queues.
    anonymous_is_reclaimable: RelaxedAtomicBool,

    /// Current active ratio multiplier.
    #[guarded_by(lock)]
    active_ratio_multiplier: i64,

    phantom: PhantomData<PhantomPinned>,
}

const _: () = {
    const fn assert_sync<T: Sync>() {}
    assert_sync::<Event>();
};

// SAFETY: `PageQueues` is internally synchronized via `lock`, `list_lock`, and atomics. The
// registered `NonNull<Event>` pointers (`aging_event` and `inactive_memory_signal`) are accessed
// only under `lock`, dereferenced solely as shared `&Event` (sound across threads because
// `Event: Sync`, asserted above), and guaranteed by their field invariants to remain valid until
// unregistered (via a call acquiring `lock`) or `PageQueues`'s destructor completes. Other held
// pointers (`mru_thread`, `lru_thread`, and queued `VmPage`s) remain valid until joined/removed
// under their respective invariants.
unsafe impl Send for PageQueues {}
// SAFETY: `PageQueues` methods operate on shared references `&self` concurrently across threads,
// with all mutable state protected by its internal locks or held in atomics. In particular,
// `aging_event` and `inactive_memory_signal` are guarded by `lock` and only dereferenced as
// `&Event` while registered, which is safe across threads because `Event: Sync`.
unsafe impl Sync for PageQueues {}

#[pin_init::pinned_drop]
impl PinnedDrop for PageQueues {
    fn drop(self: Pin<&mut Self>) {
        // The remainder of the C++ destructor, i.e. tearing down the locks, the events and the
        // queues themselves, is performed by the drop glue of the individual members.
        //
        // Join any running background threads before inspecting the queues. Because `PageQueues`
        // is `!Unpin` and all fields accessed by `mru_thread` and `lru_thread` are behind
        // `UnsafeCell` (atomics, `KMutex`, `AutounsignalEvent`, or `#[guarded_by]`), holding
        // `Pin<&mut Self>` here while `stop_threads` joins the threads does not conflict with
        // their `&PageQueues` references.
        self.stop_threads();

        #[cfg(debug_assertions)]
        {
            // Explicitly drop `debug_compressor` (whose `PinnedDrop` stops and joins its
            // background thread before the storage is freed) prior to asserting queue invariants
            // and before compiler-generated drop glue drops `list_lock`, `lock`, `page_queues`,
            // and `isolate_queues` in declaration order.
            // SAFETY: We hold an exclusive reference (`Pin<&mut Self>`) during `drop`, and
            // `stop_threads()` has already joined `mru_thread` and `lru_thread`, so no other
            // references to `self.debug_compressor` exist.
            let _ = unsafe { (*self.debug_compressor.get()).take() };
        }

        // SAFETY: We hold an exclusive reference to `self` and, having just stopped the mru,
        // lru, and debug compressor threads, there can be no other references to the queues, so
        // the `list_lock` does not need to be acquired to inspect them.
        unsafe {
            let token = LockToken::new();
            for queue in self.page_queues.get(&token) {
                debug_assert!(queue.is_empty());
            }
        }
        for (i, count) in self.page_queue_counts.iter().enumerate() {
            // Relaxed: We hold an exclusive reference (`Pin<&mut Self>`) during `drop` with all
            // background threads stopped, so no concurrent modifications can occur.
            let count = count.load(Ordering::Relaxed);
            debug_assert_eq!(count, 0, "i={i} count={count}");
        }
    }
}

impl PageQueues {
    pub const NUM_RECLAIM: usize = NUM_RECLAIM;
    pub const NUM_ACTIVE_QUEUES: usize = NUM_ACTIVE_QUEUES;
    pub const ACTIVE_INACTIVE_ERROR_MARGIN: usize = ACTIVE_INACTIVE_ERROR_MARGIN;
    pub const NUM_OLDEST_QUEUES: usize = NUM_OLDEST_QUEUES;
    pub const ISOLATE_QUEUE_DONT_NEED: usize = ISOLATE_QUEUE_DONT_NEED;
    pub const ISOLATE_QUEUE_STANDARD: usize = ISOLATE_QUEUE_STANDARD;
    pub const NUM_ISOLATE_QUEUES: usize = NUM_ISOLATE_QUEUES;
    pub const OP_BATCH_SIZE: usize = OP_BATCH_SIZE;

    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            list_lock <- KMutex::init(),
            lock <- KMutex::init(),
            aging_event: None.into(),
            inactive_memory_signal: None.into(),
            aging_disabled: false.into(),
            last_age_time: AtomicI64::new(ZX_TIME_INFINITE_PAST),
            last_age_reason: AgeReason::Timeout.into(),
            active_ratio_triggered: false.into(),
            mru_event <- AutounsignalEvent::init_unsignaled(),
            lru_event <- AutounsignalEvent::init_unsignaled(),
            lru_action: LruAction::None.into(),
            page_queues <- kcell_init(pin_init_array_from_fn(|_| VmPageDoublyLinkedList::new())),
            isolate_queues <- kcell_init(pin_init_array_from_fn(|_| VmPageDoublyLinkedList::new())),
            lru_gen: AtomicU64::new(0),
            mru_gen: AtomicU64::new(NUM_RECLAIM as u64 - 1),
            page_queue_counts: core::array::from_fn(|_| AtomicUsize::new(0)),
            lazy_active_ratio_aging_skips: AtomicU64::new(0),
            consecutive_skipped_sweeps: RelaxedAtomicU32::new(0),
            shutdown_threads: AtomicBool::new(false),
            mru_thread: AtomicPtr::new(core::ptr::null_mut()),
            lru_thread: AtomicPtr::new(core::ptr::null_mut()),
            #[cfg(debug_assertions)]
            debug_compressor: UnsafeCell::new(None),
            min_mru_rotate_time: DEFAULT_MIN_MRU_ROTATE_TIME.into(),
            max_mru_rotate_time: DEFAULT_MAX_MRU_ROTATE_TIME.into(),
            zero_fork_is_reclaimable: RelaxedAtomicBool::new(false),
            anonymous_is_reclaimable: RelaxedAtomicBool::new(false),
            active_ratio_multiplier: (DEFAULT_ACTIVE_RATIO_MULTIPLIER as i64).into(),
            phantom: PhantomData,
        })
    }

    /// Provides access to the underlying lock, allowing _Locked variants to be called. Use of this
    /// is highly discouraged as the underlying lock is a CriticalMutex which disables preemption.
    /// Preferably *Array variations should be used, but this provides a higher performance
    /// mechanism when needed.
    #[inline]
    pub fn get_lock(&self) -> &KMutex<PageQueuesListLockClass, TrackedCriticalMutex> {
        &self.list_lock
    }

    // Converts free running generation to reclaim queue.
    #[inline]
    fn gen_to_queue(generation: u64) -> PageQueue {
        PageQueue(PageQueue::RECLAIM_BASE.0 + (generation % NUM_RECLAIM as u64) as u8)
    }

    // Validates that a given reclaim queue is valid in the inclusive range `[lru, mru]`. Both `lru`
    // and `mru` must be reclaimable queues.
    #[inline]
    fn queue_is_valid(queue: PageQueue, lru: PageQueue, mru: PageQueue) -> bool {
        debug_assert!(queue.0 >= PageQueue::RECLAIM_BASE.0);
        if lru.0 <= mru.0 {
            queue.0 >= lru.0 && queue.0 <= mru.0
        } else {
            queue.0 >= lru.0 || queue.0 <= mru.0
        }
    }

    // Returns whether this queue is reclaimable, and hence can be active or inactive. If this
    // returns false then it is guaranteed that both |queue_is_active| and |queue_is_inactive| would
    // return false.
    #[inline]
    fn queue_is_reclaim(queue: PageQueue) -> bool {
        // We check against the the Isolate queue and not the base queue so that accessing a page
        // can move it from the Isolate list into the LRU queues. To keep this case
        // efficient we require that the Isoalte queue be directly before the LRU queues.
        const _: () = assert!(PageQueue::RECLAIM_ISOLATE.0 + 1 == PageQueue::RECLAIM_BASE.0);

        // Ensure that the Dirty queue comes before the smallest queue that would return true for
        // this function. This function is used for computing active/inactive sets for the
        // purpose of eviction, and dirty pages cannot be evicted. The Dirty queue also
        // needs to come before the Isolate queue so that MarkAccessed does not try to move
        // the page to the MRU queue on access.
        const _: () = assert!(PageQueue::PAGER_BACKED_DIRTY.0 < PageQueue::RECLAIM_ISOLATE.0);
        queue.0 >= PageQueue::RECLAIM_ISOLATE.0
    }

    // Calculates the age of a queue against a given mru, with 0 meaning page_queue==mru.
    // This is only meaningful to call on reclaimable queues.
    #[inline]
    fn queue_age(page_queue: PageQueue, mru: PageQueue) -> u64 {
        debug_assert!(page_queue.0 >= PageQueue::RECLAIM_BASE.0);
        if page_queue.0 <= mru.0 {
            (mru.0 - page_queue.0) as u64
        } else {
            (NUM_RECLAIM as u32 + mru.0 as u32 - page_queue.0 as u32) as u64
        }
    }

    // Returns whether the given page queue would be considered active against a given mru.
    // This is valid to call on any page queue, not just reclaimable ones, and as such this
    // returning false does not imply the queue is inactive.
    #[inline]
    fn queue_is_active(page_queue: PageQueue, mru: PageQueue) -> bool {
        if page_queue.0 < PageQueue::RECLAIM_BASE.0 {
            return false;
        }
        Self::queue_age(page_queue, mru) < NUM_ACTIVE_QUEUES as u64
    }

    // Returns whether the given page queue would be considered inactive against a given mru.
    // This is valid to call on any page queue, not just reclaimable ones, and as such this
    // returning false does not imply the queue is active.
    #[inline]
    fn queue_is_inactive(page_queue: PageQueue, mru: PageQueue) -> bool {
        // The Isolate queue does not have an age, and so we cannot call queue_age on it, but it
        // should definitely be considered part of the inactive set.
        if page_queue == PageQueue::RECLAIM_ISOLATE {
            return true;
        }
        if page_queue.0 < PageQueue::RECLAIM_BASE.0 {
            return false;
        }
        Self::queue_age(page_queue, mru) >= NUM_ACTIVE_QUEUES as u64
    }

    #[inline]
    fn mru_gen_to_queue(&self) -> PageQueue {
        Self::gen_to_queue(self.mru_gen.load(Ordering::Relaxed))
    }

    #[inline]
    fn lru_gen_to_queue(&self) -> PageQueue {
        Self::gen_to_queue(self.lru_gen.load(Ordering::Relaxed))
    }

    // Returns whether or not it is permissible to increase the mru generation, or if the lru
    // generation would need incrementing first. This is marked as requiring lock as, even though
    // the annotation is not exercised, the return value of this method is only useful /
    // non-racy if the mru/lru generations cannot change, which requires holding the lock to
    // guarantee.
    #[inline]
    fn can_increment_mru_gen_locked(&self, _token: &LockToken<'_, PageQueuesLockClass>) -> bool {
        // `Ordering::Relaxed` is sufficient because `self.lock` is held and `mru_gen` / `lru_gen`
        // are only modified under `self.lock`.
        self.mru_gen.load(Ordering::Relaxed) - self.lru_gen.load(Ordering::Relaxed)
            < NUM_RECLAIM as u64 - 1
    }

    // Similar to |can_increment_mru_gen_locked|, but for the lru.
    #[inline]
    fn can_increment_lru_gen_locked(&self, _token: &LockToken<'_, PageQueuesLockClass>) -> bool {
        // `Ordering::Relaxed` is sufficient because `self.lock` is held and `mru_gen` / `lru_gen`
        // are only modified under `self.lock`.
        self.mru_gen.load(Ordering::Relaxed) - self.lru_gen.load(Ordering::Relaxed)
            > NUM_ACTIVE_QUEUES as u64
    }

    /// Records that `pages` have potentially changed queue impacting the active/inactive ratio or
    /// `inactive_memory_signal`, and returns `true` if checking them can be skipped.
    #[inline]
    fn record_active_ratio_skips(&self, pages: usize) -> bool {
        // Advance a monotonic wrapping counter and check whether this specific addition crossed a
        // multiple of `margin`. Only the crossing thread triggers a check (avoiding a thundering
        // herd), and because there is no reset step, a thread preempted after `fetch_add` cannot
        // block later threads from triggering on subsequent `margin` crossings.
        let margin = ACTIVE_INACTIVE_ERROR_MARGIN as u64;
        let old_count =
            self.lazy_active_ratio_aging_skips.fetch_add(pages as u64, Ordering::Release);
        if (old_count / margin) != (old_count.wrapping_add(pages as u64) / margin) {
            core::hint::cold_path();
            // Every modification to `lazy_active_ratio_aging_skips` is a `fetch_add(..., Release)`
            // RMW, so `old_count` reads from the release sequence headed by every prior
            // `fetch_add`. This acquire fence therefore synchronizes-with all preceding updates so
            // subsequent `page_queue_counts` reads under `lock` observe them.
            fence(Ordering::Acquire);
            return false;
        }
        true
    }

    /// Potentially calls `check_active_ratio_aging_locked` and
    /// `check_inactive_memory_signal_locked` based on `ACTIVE_INACTIVE_ERROR_MARGIN`. `pages`
    /// indicates how many pages might have changed queue, and hence how much the ratio or inactive
    /// count could have changed by.
    #[inline]
    fn maybe_check_active_ratio_aging(&self, pages: usize) {
        if !self.record_active_ratio_skips(pages) {
            #[cold]
            fn cold_path(pq: &PageQueues) {
                ksync::lock!(let mut guard = pq.lock_lock());
                pq.check_active_ratio_aging_locked(guard.as_mut());
                pq.check_inactive_memory_signal_locked(guard.as_mut());
            }
            cold_path(self);
        }
    }

    // Checks if the active ratio has exceeded the threshold to cause aging, and if so signals the
    // event.
    fn check_active_ratio_aging_locked(&self, mut guard: Pin<&mut PageQueuesLockGuard<'_>>) {
        if *guard.active_ratio_triggered() {
            // Already triggered, nothing more to do.
            return;
        }
        if self.is_active_ratio_triggering_aging(&guard) {
            *guard.as_mut().active_ratio_triggered_mut() = true;
            self.mru_event.signal();
        }
    }

    /// Checks whether `inactive_memory_signal` is armed and the inactive reclaimable page count
    /// has exited its inclusive bounds; if so, clears and signals it (one-shot).
    fn check_inactive_memory_signal_locked(&self, mut guard: Pin<&mut PageQueuesLockGuard<'_>>) {
        debug_assert!(core::ptr::eq(self, guard.parent()));
        let Some(signal) = *guard.as_ref().fields().inactive_memory_signal else {
            return;
        };
        let count = self.count_inactive_pages_locked(guard.token());
        if count < signal.lower || count > signal.upper {
            *guard.as_mut().fields_mut().inactive_memory_signal = None;
            // SAFETY: `signal` came from `guard.parent()`'s `inactive_memory_signal`, and
            // `fields_mut()` above verified `guard` still holds `guard.parent()`'s `lock` (which is
            // not released until after `signal()` returns). By the field's safety invariant,
            // `signal.event` is aligned, dereferenceable in a single live allocation, and points to
            // an initialized, pinned `Event` valid for shared `&Event` access (with no `&mut Event`
            // or non-`UnsafeCell` mutation) until a subsequent `clear_inactive_memory_signal` or
            // `set_inactive_memory_signal` returns or `guard.parent()`'s destructor completes;
            // clearing the slot to `None` above does not end that obligation. Both `clear` and
            // `set` unconditionally acquire `lock` (per their `# Safety-usable invariant`
            // contracts), so neither can return mid-`signal()`. `guard` borrows `guard.parent()`
            // (and `PinnedDrop::drop` joins worker threads via `stop_threads()`), so its
            // destructor cannot complete mid-`signal()`. `lock` synchronizes registration with this
            // read, `Event: Sync` permits forming `&Event` on this thread, and the `&Event` borrow
            // ends when `signal()` returns.
            unsafe { signal.event.as_ref() }.signal();
        }
    }

    // Helper method that calculates whether the current active ratio would trigger aging.
    fn is_active_ratio_triggering_aging(&self, guard: &PageQueuesLockGuard<'_>) -> bool {
        let counts = self.get_active_inactive_counts();
        counts.active.saturating_mul(*guard.active_ratio_multiplier() as usize) > counts.inactive
    }

    /// Checks if there is any pending age reason and either returns the reason, or a suggestion on
    /// how long to wait before checking again. This timeout does not take into account that other
    /// changes, namely the active ratio, could cause aging to be necessary before that timeout.
    fn get_age_reason_locked(
        &self,
        guard: &PageQueuesLockGuard<'_>,
    ) -> Result<AgeReason, InstantMono> {
        let current = current_mono_time();
        if *guard.active_ratio_triggered() {
            // Need to have passed the min time though.
            // `Ordering::Relaxed` is sufficient because `self.lock` is held, and `last_age_time`
            // is only modified under `self.lock` (or at `mru_thread` startup before acquiring
            // `self.lock`).
            let min_timeout = InstantMono::from_nanos(self.last_age_time.load(Ordering::Relaxed))
                + *guard.min_mru_rotate_time();
            if current < min_timeout {
                return Err(min_timeout);
            }
            // At least min time has elapsed, can age via active ratio.
            return Ok(AgeReason::ActiveRatio);
        }

        // Exceeding the maximum time forces aging.
        // `Ordering::Relaxed` is sufficient for the same reason as above.
        let max_timeout = InstantMono::from_nanos(self.last_age_time.load(Ordering::Relaxed))
            + *guard.max_mru_rotate_time();
        if max_timeout <= current {
            return Ok(AgeReason::Timeout);
        }
        // With no other reason, we will age once we hit the maximum timeout.
        Err(max_timeout)
    }

    fn maybe_trigger_lru_processing_locked(&self, token: &LockToken<'_, PageQueuesLockClass>) {
        let needs_lru_processing = self.needs_lru_processing_locked(token);
        if needs_lru_processing {
            self.lru_event.signal();
        }
    }

    /// Currently only reason to trigger lru processing is if the MRU needs space. This requires
    /// the lock since the typical use case wants an ordering of any changes to the generation
    /// counts with respect to this query. This works since the generation counts are also
    /// modified with the lock held.
    fn needs_lru_processing_locked(&self, _token: &LockToken<'_, PageQueuesLockClass>) -> bool {
        // `Ordering::Relaxed` is sufficient because `self.lock` is held.
        self.mru_gen.load(Ordering::Relaxed) - self.lru_gen.load(Ordering::Relaxed)
            == NUM_RECLAIM as u64 - 1
    }

    /// Synchronizes with any outstanding aging. This is intended to allow a reclamation process to
    /// ensure it is not racing with, and falsely failing to reclaim, the aging thread due to
    /// scheduling or other delays.
    fn synchronize_with_aging(&self) {
        let mut iterations = 1;
        loop {
            // Typically this loop should exit on its second iteration at most, since it might take
            // two calls to `try_aging_locked` before the MRU generation is incremented, at which
            // point the LRU gen can be incremented. The exception to this is if racing with
            // another concurrent modification to the isolate list, such as by another reclamation
            // thread. Still, it is incredibly unlikely to race such that other threads can
            // completely depopulate both the LRU queues and the isolate list so if we see many
            // instances of such an incredibly unlikely race then there's probably a bug and so
            // generate a warning message.
            if iterations % 20 == 0 {
                kprintln!("[pq]: Warning synchronize_with_aging iterated {iterations} times");
            }
            ksync::lock!(let mut guard = self.lock_lock());
            // If aging is disabled (for example under `AutoVmScannerDisable`), do not advance
            // `mru_gen` on behalf of an in-flight `peek_isolate` caller.
            if *guard.fields().aging_disabled {
                return;
            }
            // If the LRU queue can be processed, then aging already happened and there's no
            // need to wait for it.
            if self.can_increment_lru_gen_locked(guard.token()) {
                return;
            }
            // Check for races with LRU processing that might have already populated the
            // isolate list.
            // `Ordering::Relaxed` is sufficient for this count check under `self.lock`.
            let isolate_idx = PageQueue::RECLAIM_ISOLATE.0 as usize;
            if self.page_queue_counts[isolate_idx].load(Ordering::Relaxed) > 0 {
                return;
            }
            let reason = self.get_age_reason_locked(&guard);
            // If there's no pending age reason then we are not going to wait, so return.
            let age_reason = match reason {
                Ok(r) => r,
                Err(_) => return,
            };
            // Attempt to perform any aging, and then go around the loop to check if we
            // synchronized.
            self.try_aging_locked(age_reason, guard.as_mut());
            iterations += 1;
        }
    }

    /// Attempts to perform aging with the given `age_reason`. This will either perform aging, or
    /// make non-zero progress towards being able to successfully age. Must be called with `lock`
    /// held, and takes ownership of the lock acquisition and releases it.
    #[inline]
    fn try_aging_locked(
        &self,
        age_reason: AgeReason,
        mut guard: Pin<&mut PageQueuesLockGuard<'_>>,
    ) {
        vm_ktrace_duration!(2, "LruThread Aging");
        let last_age_time = InstantMono::from_nanos(self.last_age_time.load(Ordering::SeqCst));
        if scanner::needs_accessed_scan(last_age_time) {
            // Perform the accessed without our lock held to avoid unnecessary contention.
            guard.as_mut().release();
            let last_age_time = InstantMono::from_nanos(self.last_age_time.load(Ordering::SeqCst));
            scanner::wait_for_accessed_scan(last_age_time);
        } else {
            self.increment_mru_gen_locked(age_reason, guard.as_mut());
            guard.as_mut().release();
        }
    }

    /// Helper that performs an instance of aging recording the reason, increment the mru
    /// generation and performing any needed notifications / triggers.
    /// The caller is responsible for only calling this if aging is possible, i.e. if
    /// `can_increment_mru_gen_locked` is true.
    fn increment_mru_gen_locked(
        &self,
        age_reason: AgeReason,
        mut guard: Pin<&mut PageQueuesLockGuard<'_>>,
    ) {
        assert!(self.can_increment_mru_gen_locked(guard.token()));

        // Increment the mru generation and record the current age reason etc.
        // `Ordering::Relaxed` is sufficient for `mru_gen` because all modifications happen under
        // `self.lock` and lockless readers only require monotonic visibility.
        self.mru_gen.fetch_add(1, Ordering::Relaxed);
        self.last_age_time.store(current_mono_time().0, Ordering::SeqCst);
        {
            let fields = guard.as_mut().fields_mut();
            *fields.last_age_reason = age_reason;

            // As aging has happened we should consume any old active ratio trigger and
            // re-calculate it.
            *fields.active_ratio_triggered = false;
        }
        self.check_active_ratio_aging_locked(guard.as_mut());
        self.check_inactive_memory_signal_locked(guard.as_mut());

        // Signal any externally supplied aging event if one exists.
        if let Some(aging_event) = *guard.as_ref().fields().aging_event {
            // SAFETY: By the safety contract of `set_aging_event`, `aging_event` points to a valid
            // `Event` that remains live for as long as it is registered, and we hold `self.lock`
            // so it cannot be unregistered concurrently.
            unsafe { aging_event.as_ref() }.signal();
        }

        // Required to notify the LRU thread of mru generation changes.
        self.maybe_trigger_lru_processing_locked(guard.token());

        // Keep a count of the different reasons we have rotated.
        match age_reason {
            AgeReason::Timeout => PQ_AGING_REASON_TIMEOUT.add(1),
            AgeReason::ActiveRatio => PQ_AGING_REASON_ACTIVE_RATIO.add(1),
            AgeReason::Manual => PQ_AGING_REASON_MANUAL.add(1),
        }
    }

    // Helpers for adding and removing to the queues. All of the public Set/Move/Remove operations
    // are convenience wrappers around these.

    /// # Safety
    ///
    /// Caller must guarantee that `page` is owned by `cow` (in the `OBJECT` state) and not
    /// currently assigned to a `PageQueue`.
    #[inline]
    unsafe fn set_queue_backlink_locked_list(
        &self,
        page: VmPagePtr,
        cow: &VmCowPages,
        page_offset: u64,
        queue: PageQueue,
        list_guard: &mut Pin<&mut PageQueuesListLockGuard<'_>>,
    ) {
        debug_assert!(queue != PageQueue::RECLAIM_ISOLATE);
        let fields = list_guard.as_mut().fields_mut();
        // SAFETY: Caller guarantees `page` is attached to a VM object and not currently in a
        // container, `fields.page_queues` is pinned in memory, and `list_lock` is held.
        unsafe {
            let raw = page.as_ref();
            debug_assert_eq!(raw.state(), VmPageState::OBJECT);
            debug_assert!(!raw.is_free());
            debug_assert!(!raw.get_node().in_container());
            debug_assert!(raw.get_object().is_null());
            debug_assert_eq!(raw.get_page_offset(), 0);

            raw.set_object(cow.as_raw().cast());
            raw.set_page_offset(page_offset);

            let queue_ref = raw.get_page_queue_ref();
            debug_assert_eq!(queue_ref.load(Ordering::Relaxed), PageQueue::NONE.0);
            queue_ref.store(queue.0, Ordering::Relaxed);

            let page_queues = fields.page_queues.get_unchecked_mut();
            Pin::new_unchecked(&mut page_queues[queue.0 as usize])
                .push_front_raw(page.as_non_null());
        }
        debug_assert!(queue != PageQueue::FAILED_RECLAIM);
        self.page_queue_counts[queue.0 as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// # Safety
    ///
    /// Caller must guarantee that `page` is owned by a VMO and currently assigned to this
    /// `PageQueue`. `_token` proves the `list_lock` is held.
    #[inline]
    unsafe fn remove_locked_list(
        &self,
        page: VmPagePtr,
        _token: &LockToken<'_, PageQueuesListLockClass>,
    ) {
        // Directly exchange the old gen.
        // SAFETY: Caller guarantees `page` is attached to a VM object, currently in a queue of
        // `self`, and `list_lock` is held.
        unsafe {
            let raw = page.as_ref();
            let old_queue = raw.get_page_queue_ref().swap(PageQueue::NONE.0, Ordering::Relaxed);
            debug_assert_ne!(old_queue, PageQueue::NONE.0);
            self.page_queue_counts[old_queue as usize].fetch_sub(1, Ordering::Relaxed);
            if old_queue == PageQueue::FAILED_RECLAIM.0 {
                core::hint::cold_path();
                PQ_FAILED_RECLAIM_REMOVED.add(1);
            }
            raw.set_object(core::ptr::null_mut());
            raw.set_page_offset(0);
            remove_page_from_list_node(raw);
        }
    }

    /// # Safety
    ///
    /// Caller must guarantee that `page` is owned by a VMO and currently assigned to this
    /// `PageQueue`.
    #[inline]
    unsafe fn move_to_queue_locked_list(
        &self,
        page: VmPagePtr,
        queue: PageQueue,
        list_guard: &mut Pin<&mut PageQueuesListLockGuard<'_>>,
    ) {
        debug_assert!(queue != PageQueue::RECLAIM_ISOLATE);
        // SAFETY: Caller guarantees `page` is attached to a VM object and currently in a queue of
        // `self`, `fields.page_queues` is pinned in memory, and `list_lock` is held.
        unsafe {
            let raw = page.as_ref();
            debug_assert_eq!(raw.state(), VmPageState::OBJECT);
            debug_assert!(!raw.is_free());
            debug_assert!(raw.get_node().in_container());
            debug_assert!(!raw.get_object().is_null());

            let old_queue = raw.get_page_queue_ref().swap(queue.0, Ordering::Relaxed);
            debug_assert_ne!(old_queue, PageQueue::NONE.0);

            remove_page_from_list_node(raw);
            let fields = list_guard.as_mut().fields_mut();
            let page_queues = fields.page_queues.get_unchecked_mut();
            Pin::new_unchecked(&mut page_queues[queue.0 as usize])
                .push_front_raw(page.as_non_null());
            self.page_queue_counts
                .get_unchecked(old_queue as usize)
                .fetch_sub(1, Ordering::Relaxed);
            let new_count =
                self.page_queue_counts[queue.0 as usize].fetch_add(1, Ordering::Relaxed) + 1;
            if old_queue != queue.0 {
                if old_queue == PageQueue::FAILED_RECLAIM.0 {
                    core::hint::cold_path();
                    PQ_FAILED_RECLAIM_MOVED.add(1);
                } else if queue == PageQueue::FAILED_RECLAIM {
                    core::hint::cold_path();
                    PQ_FAILED_RECLAIM_ADDED.add(1);
                    PQ_FAILED_RECLAIM_MAX.max(new_count as i64);
                }
            }
        }
    }

    /// # Safety
    ///
    /// Caller must guarantee that `page` is owned by a VMO and currently assigned to this
    /// `PageQueue`.
    #[inline]
    unsafe fn move_to_isolate_locked_list(
        &self,
        page: VmPagePtr,
        isolate_queue_index: usize,
        list_guard: &mut Pin<&mut PageQueuesListLockGuard<'_>>,
    ) {
        debug_assert!(isolate_queue_index < NUM_ISOLATE_QUEUES);
        // SAFETY: Caller guarantees `page` is attached to a VM object and currently in a queue of
        // `self`, `fields.isolate_queues` is pinned in memory, and `list_lock` is held.
        unsafe {
            let raw = page.as_ref();
            debug_assert_eq!(raw.state(), VmPageState::OBJECT);
            debug_assert!(!raw.is_free());
            debug_assert!(raw.get_node().in_container());
            debug_assert!(!raw.get_object().is_null());

            let old_queue =
                raw.get_page_queue_ref().swap(PageQueue::RECLAIM_ISOLATE.0, Ordering::Relaxed);
            debug_assert_ne!(old_queue, PageQueue::NONE.0);

            remove_page_from_list_node(raw);
            let fields = list_guard.as_mut().fields_mut();
            let isolate_queues = fields.isolate_queues.get_unchecked_mut();
            Pin::new_unchecked(&mut isolate_queues[isolate_queue_index])
                .push_back_raw(page.as_non_null());
            self.page_queue_counts
                .get_unchecked(old_queue as usize)
                .fetch_sub(1, Ordering::Relaxed);
            if old_queue == PageQueue::FAILED_RECLAIM.0 {
                core::hint::cold_path();
                PQ_FAILED_RECLAIM_MOVED.add(1);
            }
            self.page_queue_counts[PageQueue::RECLAIM_ISOLATE.0 as usize]
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Internal helper for MarkAccessed that handles the case where the page might be in the
    /// Isolate queue. Pages in the isolate queue must actually be moved out of the list, and this
    /// requires taking the lock.
    /// # Safety
    ///
    /// Caller must guarantee that `page` is owned by a VMO for the duration of the operation.
    #[cold]
    #[inline(never)]
    unsafe fn mark_accessed_maybe_isolate(&self, page: VmPagePtr) {
        PQ_ACCESSED_ISOLATE.add(1);
        {
            ksync::lock!(let mut guard = self.lock_list_lock());
            // SAFETY: Caller guarantees `page` is attached to a VM object and `list_lock` is held.
            let queue_ref = unsafe { page.as_ref().get_page_queue_ref() };
            let old_gen = queue_ref.load(Ordering::Relaxed);
            // With the lock held check if the page is in a reclaim queue. Although it can move
            // between different reclaim queues, it cannot go from reclaim->non-reclaim without the
            // lock.
            if !Self::queue_is_reclaim(PageQueue(old_gen)) {
                PQ_ACCESSED_NOT_RECLAIM.add(1);
                return;
            }
            // SAFETY: `page` was verified to be in a reclaim queue of `self` under `list_lock`.
            unsafe { self.move_to_queue_locked_list(page, self.mru_gen_to_queue(), &mut guard) };
        }
        self.maybe_check_active_ratio_aging(1);
    }

    // Helper that checks if iterations is at a multiple of the OP_BATCH_SIZE, and if so whether or
    // not the lock is presently contested and hence should be yielded.
    #[inline]
    fn batch_op_should_drop_lock(&self, iterations: usize) -> bool {
        if iterations.is_multiple_of(OP_BATCH_SIZE) {
            return self.list_lock.raw_mutex().is_contested();
        }
        false
    }

    /// Peek the isolate lists and return the first page, or `None` if the lists are empty.
    fn peek_isolate_list(&self) -> Option<VmoBacklink> {
        ksync::lock!(let guard = self.lock_list_lock());
        Self::peek_isolate_list_locked(&guard)
    }

    /// Same as [`Self::peek_isolate_list`], with `list_lock` already held.
    #[inline]
    fn peek_isolate_list_locked(guard: &PageQueuesListLockGuard<'_>) -> Option<VmoBacklink> {
        let fields = guard.fields();
        for list in fields.isolate_queues.iter() {
            if !list.is_empty() {
                let head = list.front().unwrap();
                // SAFETY: `head` is in an isolate queue under `list_lock`, so it is in the OBJECT
                // state.
                // Relaxed: All writes to `page_queue` for pages in `isolate_queues` are serialized
                // by `list_lock`, which we hold here.
                let page_queue =
                    PageQueue(unsafe { head.get_page_queue_ref() }.load(Ordering::Relaxed));
                debug_assert_eq!(page_queue, PageQueue::RECLAIM_ISOLATE);
                // SAFETY: `head` is in the OBJECT state and `list_lock` is held.
                let cow_ptr = unsafe { head.get_object() };
                debug_assert!(!cow_ptr.is_null());
                // Upgrading to a refptr can never fail as all pages are removed from a VmCowPages,
                // and hence from the page queues here, prior to the last reference to a cow pages
                // being dropped.
                // SAFETY: `head` is in the OBJECT state in an isolate queue under `list_lock`, so
                // `cow_ptr` is non-null, properly aligned, and points to a live `VmCowPages` kept
                // alive by `head`'s residency in `PageQueues` under `list_lock`.
                let cow_pages = unsafe { VmCowPages::upgrade_from_raw(cow_ptr.cast()) };
                debug_assert!(cow_pages.is_some());
                // SAFETY: `head` is in the OBJECT state and `list_lock` is held.
                let offset = unsafe { head.get_page_offset() };
                let page = VmPagePtr::new(NonNull::from(head));
                return Some(VmoBacklink { cow: cow_pages, page, offset });
            }
        }
        None
    }

    /// This processes the LRU queue with the goal of increasing the lru_gen to the target_gen. It
    /// achieves this by walking all the pages in the queue and doing one of the following:
    /// 1. For pages that have a newest accessed time and are in the wrong queue, are moved into the
    ///    correct queue.
    /// 2. For pages that are in the correct queue, they are moved to the Isolate queue.
    ///
    /// An optional limit for the number of pages to Isolate can be provided and if reached this
    /// will return early even if target_gen has not been reached.
    fn process_lru_queue(&self, target_gen: u64, isolate: Option<usize>) {
        let _ = self.process_lru_queue_impl(target_gen, isolate, ProcessLruMode::ApplyAction);
    }

    /// Implementation of [`Self::process_lru_queue`].
    ///
    /// [`ProcessLruMode::Peek`] returns as soon as the isolate list is not empty. `list_lock` is
    /// held from isolating a page to peeking the list, so the list cannot be emptied in between.
    /// `None` means that `lru_gen` reached `target_gen`, unless `isolate` is `Some(0)`.
    ///
    /// [`ProcessLruMode::ApplyAction`] always returns `None`.
    fn process_lru_queue_impl(
        &self,
        target_gen: u64,
        isolate: Option<usize>,
        mode: ProcessLruMode,
    ) -> Option<VmoBacklink> {
        // This assertion is <=, and not strictly <, since to evict a some queue X, the target must
        // be X+1. Hence to preserve NUM_ACTIVE_QUEUES, we can allow target_gen to become equal to
        // the first active queue, as this will process all the non-active queues. Although we
        // might refresh our value for the mru_queue, since the mru_gen is monotonic increasing, if
        // this assert passes once it should continue to be true.
        assert!(
            target_gen <= self.mru_gen.load(Ordering::Relaxed) - (NUM_ACTIVE_QUEUES as u64 - 1)
        );

        // Calculate a truly worst case loop iteration count based on every page being in the LRU
        // queue and needing to iterate the LRU multiple steps to the target_gen. Instead of
        // reading the LRU and comparing the target_gen, just add a buffer of the maximum number of
        // page queues.
        let active_inactive = self.get_active_inactive_counts();
        let max_lru_iterations =
            (active_inactive.active + active_inactive.inactive + NUM_RECLAIM) as u64;
        // Loop iteration counting is just for diagnostic purposes.
        let mut loop_iterations: u64 = 0;

        // Pages in this list might be reclaimed or replaced with a loaned page, depending on the
        // action specified in deferred_action. Each of these actions must be done outside the
        // lock, so we accumulate pages and then act after lock is released. The number of items
        // collected per batch is limited to avoid excessive stack usage.
        // The deferred_list is declared here as it is expensive to construct/destruct and we would
        // like to reuse it between iterations.
        // SAFETY: `process_lru_queue` runs in blockable thread context with no `VmCowPages` lock,
        // spinlock, current-thread lock, or `ChainLockTransaction` held at `deferred_list.flush()`
        // or when `deferred_list` drops on function exit.
        let mut deferred_list = unsafe { LruIsolate::new() };

        // Only accumulate pages to try to replace with loaned pages if loaned pages are available
        // and we're allowed to borrow at this code location. We check is_borrowing_active()
        // instead of is_borrowing_on_mru_enabled() to temporarily suspend sweeping if an unloan is
        // currently in progress, avoiding lock contention on the borrowing VMOs' paged_vmo_lock
        // between the LRU thread and the unloaning thread.
        let has_loaned_pages = pmm::node().count_loaned_free_pages() != 0;
        let borrowing_config = PhysicalPageBorrowingConfig::get();
        let do_sweeping = has_loaned_pages && borrowing_config.is_borrowing_active();
        if do_sweeping {
            // Sweeping is active, reset the skipped sweeps counter.
            self.consecutive_skipped_sweeps.store(0);
        } else if borrowing_config.is_borrowing_on_mru_enabled() && has_loaned_pages {
            core::hint::cold_path();
            // Sweeping is enabled and there are loaned free pages to sweep, but we skipped
            // sweeping due to active unloans.
            PQ_LRU_SWEEPING_SKIPPED_UNLOAN.add(1);
            let count = self.consecutive_skipped_sweeps.fetch_add(1) + 1;
            // Log a diagnostic warning if sweeping is skipped for a large number of consecutive
            // iterations.
            if count >= 1000 && count.is_multiple_of(1000) {
                kprintln!(
                    "[pq]: WARNING: LRU page sweeping has been skipped for {count} consecutive \
                     iterations due to active unloans"
                );
            }
        } else {
            // Sweeping is not applicable at all, reset the skipped sweeps counter.
            self.consecutive_skipped_sweeps.store(0);
        }

        let mut isolate_remaining = isolate.unwrap_or(usize::MAX);

        vm_ktrace_duration!(2, "ProcessLruQueue");
        while isolate_remaining > 0 {
            if loop_iterations == max_lru_iterations {
                kernel_oops!(
                    "[pq]: WARNING: process_lru_queue exceeded expected max LRU loop iterations \
                     {}\n",
                    max_lru_iterations
                );
            }
            loop_iterations += 1;

            deferred_list.flush();
            let mut post = false;
            let mut isolated_from_active: usize = 0;
            let isolated = {
                // Need to hold the general lock, in addition to the list lock, so that the lru_gen
                // does not change while we are working.
                ksync::lock!(let guard = self.lock_lock());
                // Fill in the lru action now that the lock is held.
                deferred_list.set_lru_action(match mode {
                    ProcessLruMode::ApplyAction => *guard.fields().lru_action,
                    ProcessLruMode::Peek => LruAction::None,
                });

                ksync::lock!(let mut list_guard = self.lock_list_lock());
                let lru = self.lru_gen.load(Ordering::Relaxed);
                if lru >= target_gen {
                    break;
                }
                let mru_queue = self.mru_gen_to_queue();
                let lru_queue = Self::gen_to_queue(lru);

                let mut iterations: usize = 0;
                while !list_guard.fields().page_queues[lru_queue.0 as usize].is_empty()
                    && !deferred_list.is_full()
                    && isolate_remaining > 0
                {
                    // Newer pages accumulate at the head of the list, while older pages are at the
                    // tail. Pages are removed from the tail to ensure FIFO processing (oldest
                    // first).
                    let page_raw = {
                        let fields = list_guard.as_mut().fields_mut();
                        // SAFETY: `fields.page_queues` is pinned in place inside `PageQueues`; we
                        // only mutate the target `VmPageDoublyLinkedList` in place without moving
                        // the array or list head. `pop_back` returns `Some` because `!is_empty()`
                        // was verified above while holding `list_lock`.
                        unsafe {
                            let page_queues = fields.page_queues.get_unchecked_mut();
                            Pin::new_unchecked(&mut page_queues[lru_queue.0 as usize])
                                .pop_back()
                                .unwrap()
                        }
                    };
                    // SAFETY: `page_raw` is a valid non-null pointer to a `VmPage` in the PMM
                    // arena popped from `page_queues[lru_queue]`, and all mutated fields use
                    // interior mutability (`UnsafeCell`).
                    let page_ref = unsafe { page_raw.as_ref() };
                    let page = VmPagePtr::new(page_raw);
                    // SAFETY: `page_ref` is in the OBJECT state while in a reclaim queue under
                    // `list_lock`.
                    let raw_queue =
                        unsafe { page_ref.get_page_queue_ref() }.load(Ordering::Relaxed);
                    let page_queue = PageQueue(raw_queue);
                    debug_assert!(page_queue.0 >= PageQueue::RECLAIM_BASE.0);

                    // If the queue stored in the page does not match then we want to move it to
                    // its correct queue with the caveat that its queue could be invalid. The queue
                    // would be invalid if mark_accessed had raced. Should this happen we know that
                    // the page is actually *very* old, and so we will fall back to the case of
                    // forcibly changing its age to the new lru gen.
                    if page_queue != lru_queue
                        && Self::queue_is_valid(page_queue, lru_queue, mru_queue)
                    {
                        // Pages are added to the head because they are newer pages.
                        // SAFETY: `fields.page_queues` is pinned in place inside `PageQueues` and
                        // mutated in place without moving any list head. `page_raw` was just
                        // popped from `lru_queue` (so it is a valid `NonNull<VmPage>` not in any
                        // container) and remains valid for the duration of its residency in
                        // `page_queues` under `list_lock`.
                        unsafe {
                            let fields = list_guard.as_mut().fields_mut();
                            let page_queues = fields.page_queues.get_unchecked_mut();
                            Pin::new_unchecked(&mut page_queues[page_queue.0 as usize])
                                .push_front_raw(page_raw);
                        }

                        if do_sweeping
                            && !page_ref.is_loaned()
                            && Self::queue_is_active(page_queue, mru_queue)
                        {
                            // SAFETY: `!deferred_list.is_full()` holds from the loop condition,
                            // and `page` is in a reclaim queue in the `OBJECT` state under
                            // `list_lock`.
                            unsafe {
                                deferred_list.add_loan_replacement(page, list_guard.token());
                            }
                        }
                    } else {
                        // Force it the isolate list, don't care about races. If we happened to
                        // access it at the same time then too bad.
                        // Aged pages go to the standard priority isolate queue.
                        // SAFETY: `page_ref` is in the OBJECT state under `list_lock`.
                        let old_queue = PageQueue(
                            unsafe { page_ref.get_page_queue_ref() }
                                .swap(PageQueue::RECLAIM_ISOLATE.0, Ordering::SeqCst),
                        );
                        debug_assert!(old_queue.0 >= PageQueue::RECLAIM_BASE.0);
                        if Self::queue_is_active(old_queue, mru_queue) {
                            isolated_from_active += 1;
                        }

                        self.page_queue_counts[old_queue.0 as usize]
                            .fetch_sub(1, Ordering::Relaxed);
                        self.page_queue_counts[PageQueue::RECLAIM_ISOLATE.0 as usize]
                            .fetch_add(1, Ordering::Relaxed);
                        // peek_isolate peeks at the head. Pages are added to the tail of the
                        // isolate queue to preserve relative age (older pages at the head, newer
                        // at the tail).
                        // SAFETY: `fields.isolate_queues` is pinned in place inside `PageQueues`
                        // and mutated in place without moving any list head. `page_raw` was just
                        // popped from `lru_queue` (so it is a valid `NonNull<VmPage>` not in any
                        // container) and remains valid for the duration of its residency in
                        // `isolate_queues` under `list_lock`.
                        unsafe {
                            let fields = list_guard.as_mut().fields_mut();
                            let isolate_queues = fields.isolate_queues.get_unchecked_mut();
                            Pin::new_unchecked(&mut isolate_queues[ISOLATE_QUEUE_STANDARD])
                                .push_back_raw(page_raw);
                        }
                        // SAFETY: `!deferred_list.is_full()` holds from the loop condition, and
                        // `page` is in the isolate queue in the `OBJECT` state under `list_lock`.
                        unsafe {
                            deferred_list.add_reclaimable(page, list_guard.token());
                        }
                        isolate_remaining -= 1;
                    }
                    iterations += 1;
                    if self.batch_op_should_drop_lock(iterations) {
                        break;
                    }
                }
                let isolated = match mode {
                    ProcessLruMode::ApplyAction => None,
                    ProcessLruMode::Peek => Self::peek_isolate_list_locked(&list_guard),
                };
                if list_guard.fields().page_queues[lru_queue.0 as usize].is_empty() {
                    // Note that we held the lock the entire time, and lru_gen is always modified
                    // with the lock held, so this should always precisely set lru_gen to lru + 1.
                    let prev = self.lru_gen.fetch_add(1, Ordering::Relaxed);
                    debug_assert_eq!(prev, lru);
                    post = true;
                }
                isolated
            };
            if post {
                // The lru gen was changed and the MruThread might be waiting for space to
                // increment the mru gen, so kick the MruThread.
                self.mru_event.signal();
            }
            if isolated_from_active > 0 {
                core::hint::cold_path();
                self.maybe_check_active_ratio_aging(isolated_from_active);
            }
            if isolated.is_some() {
                return isolated;
            }
        }
        None
    }

    /// This runs the aging thread. Aging, unlike lru processing, scanning or eviction, requires
    /// very little work and is more about coordination. As such this thread is heavy on checks and
    /// signalling but generally only needs to hold any locks for the briefest of times.
    /// There is, currently, one exception to that, which is the calls to
    /// `scanner::wait_for_accessed_scan`. The scanner will, eventually, be a separate thread that
    /// is synchronized with, but presently a full scan may happen inline in that method call, and
    /// get attributed directly to this thread.
    ///
    /// Entry point for the thread that will perform aging and increment the mru generation.
    fn mru_thread(&self) {
        // Pretend that aging happens during startup to simplify the rest of the loop logic.
        self.last_age_time.store(current_mono_time().0, Ordering::SeqCst);

        // `Ordering::Relaxed` is sufficient for `shutdown_threads` because `stop_threads` sets it
        // under `self.lock` before signaling `mru_event`, and each iteration acquires `self.lock`
        // or synchronizes via `mru_event`.
        while !self.shutdown_threads.load(Ordering::Relaxed) {
            // Attempt to perform aging steps in a helper block that acquires the lock. Once there
            // is no more aging to be done returns a deadline to wait for.
            let wait_deadline = {
                let mut deadline = InstantMono::INFINITE_PAST;
                while !self.shutdown_threads.load(Ordering::Relaxed) {
                    ksync::lock!(let mut guard = self.lock_lock());
                    // If aging is disabled or we are unable to age if we wanted to then exit
                    // and wait to be signaled.
                    if *guard.fields().aging_disabled
                        || !self.can_increment_mru_gen_locked(guard.token())
                    {
                        deadline = InstantMono::INFINITE;
                        break;
                    }
                    let reason_or_deadline = self.get_age_reason_locked(&guard);
                    match reason_or_deadline {
                        Err(age_deadline) => {
                            // Cannot age yet, so wait till the provided deadline or we are
                            // otherwise signaled.
                            deadline = age_deadline;
                            break;
                        }
                        Ok(reason) => {
                            // We should age. Attempt to proceed with aging.
                            self.try_aging_locked(reason, guard.as_mut());
                        }
                    }
                }
                deadline
            };
            // The deadline returned is a suggestion on how long to wait before attempting to age
            // again. However, we additionally wait on `mru_event` instead of just sleeping as the
            // event will get signaled should anything material change that may cause us to be able
            // to age sooner than the original deadline.
            let _ = self.mru_event.wait_deadline(wait_deadline, thread::Interruptible::NO);
        }
    }

    /// This thread should, at some point, have some of its logic and signaling merged with the
    /// Evictor. Currently it might process the lru queue whilst the evictor is already trying to
    /// evict, which is not harmful but it's a bit wasteful as it doubles the work that happens.
    /// LRU processing, via `process_lru_queue`, is expensive and happens under `lock`. It is
    /// expected that `process_lru_queue` perform small units of work to avoid this thread causing
    /// excessive lock contention.
    fn lru_thread(&self) {
        const LRU_NEEDS_PROCESSING_POLL_SECONDS: u32 = 90;
        let mut pending_target_gen: u64 = u64::MAX;

        // `Ordering::Relaxed` is sufficient for `shutdown_threads` because `stop_threads` sets it
        // under `self.lock` before signaling `lru_event`, and each iteration synchronizes via
        // `lru_event` and `self.lock`.
        while !self.shutdown_threads.load(Ordering::Relaxed) {
            let deadline = Deadline::after_mono(
                DurationMono::from_seconds(LRU_NEEDS_PROCESSING_POLL_SECONDS as i64),
                TimerSlack::none(),
            );
            let wait_status = self.lru_event.wait(&deadline);

            let mut target_gen;
            let mut needs_processing;
            // Take the lock so we can calculate (race free) a target mru-gen.
            {
                ksync::lock!(let guard = self.lock_lock());
                needs_processing = self.needs_lru_processing_locked(guard.token());
                // If needs processing is false this will calculate an incorrect target_gen, but
                // that's fine as we'll just discard it and it's simpler to just do it here
                // unconditionally while the lock is already held.
                // `Ordering::Relaxed` is sufficient under `self.lock`.
                target_gen = self.lru_gen.load(Ordering::Relaxed) + 1;
            }
            if !needs_processing {
                PQ_LRU_SPURIOUS_WAKEUP.add(1);
                continue;
            }
            if wait_status == Err(zx_status::Status::TIMED_OUT) {
                // The queue needs processing, but we woke up due to a timeout on the event and not
                // a signal. This could happen due to a race where we woke up before `mru_thread`
                // could actually set the signal, in which case we want to record the target_gen
                // that we saw and then go back and wait for the signal.
                // In the case where we have timed out *and* the target_gen we want is the same as
                // the last target_gen we were looking for then this means that we have gone a full
                // poll interval with:
                //  * Processing needing to happen.
                //  * No event being signaled.
                //  * No other thread processing the queue for us.
                if pending_target_gen != target_gen {
                    pending_target_gen = target_gen;
                    continue;
                }
                kprintln!(
                    "ERROR LruThread signal was not seen after \
                     {LRU_NEEDS_PROCESSING_POLL_SECONDS} seconds and queue needs processing"
                );
                self.dump();
            }

            // Keep processing until we have caught up to what is required. This ensures we are
            // re-synchronized with the mru-thread and will not miss any signals on `lru_event`.
            while needs_processing {
                // With the lock dropped process the target. This is not racy as generations are
                // monotonic, so worst case someone else already processed this generation and this
                // call will be a no-op.
                self.process_lru_queue(target_gen, None);

                // Take the lock so we can calculate (race free) a target mru-gen.
                ksync::lock!(let guard = self.lock_lock());
                needs_processing = self.needs_lru_processing_locked(guard.token());
                // If needs processing is false this will calculate an incorrect target_gen, but
                // that's fine as we'll just discard it and it's simpler to just do it here
                // unconditionally while the lock is already held.
                // `Ordering::Relaxed` is sufficient under `self.lock`.
                target_gen = self.lru_gen.load(Ordering::Relaxed) + 1;
            }
        }
    }

    /// Helper for DebugPageIs* methods that checks if `page` is in any reclaim queue and passes
    /// `validator` on its owning `VmCowPages`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    unsafe fn debug_page_is_specific_reclaim<F>(
        &self,
        page: VmPagePtr,
        validator: F,
    ) -> Option<usize>
    where
        F: FnOnce(&VmCowPages) -> bool,
    {
        let cow_pages: Option<RefPtr<VmCowPages>>;
        let result;
        {
            ksync::lock!(let _guard = self.lock_list_lock());
            // SAFETY: Caller guarantees `page` is a valid VmPagePtr.
            let raw = unsafe { page.as_ref() };
            // SAFETY: `raw` is in the OBJECT state under `list_lock`.
            let q = PageQueue(unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed));
            if q.0 < PageQueue::RECLAIM_BASE.0 || q.0 > PageQueue::RECLAIM_LAST.0 {
                return None;
            }
            result = Self::queue_age(q, self.mru_gen_to_queue()) as usize;
            // SAFETY: `raw` is in a reclaim queue under `list_lock`.
            let cow = unsafe { raw.get_object() };
            debug_assert!(!cow.is_null());
            // SAFETY: `cow` is valid and list_lock is held.
            cow_pages = unsafe { VmCowPages::upgrade_from_raw(cow.cast()) };
        }
        if validator(&cow_pages.expect("page owner must be live")) { Some(result) } else { None }
    }

    /// Helper for DebugPageIs* methods that checks if `page` is in `queue` and passes `validator`
    /// on its owning `VmCowPages`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    unsafe fn debug_page_is_specific_queue<F>(
        &self,
        page: VmPagePtr,
        queue: PageQueue,
        validator: F,
    ) -> bool
    where
        F: FnOnce(&VmCowPages) -> bool,
    {
        let cow_pages;
        {
            ksync::lock!(let _guard = self.lock_list_lock());
            // SAFETY: Caller guarantees `page` is a valid VmPagePtr.
            let raw = unsafe { page.as_ref() };
            // SAFETY: `raw` is in the OBJECT state under `list_lock`.
            let q = PageQueue(unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed));
            if q != queue {
                return false;
            }
            // SAFETY: `raw` is in `queue` under `list_lock`.
            let cow = unsafe { raw.get_object() };
            debug_assert!(!cow.is_null());
            // SAFETY: `cow` is valid and list_lock is held.
            cow_pages = unsafe { VmCowPages::upgrade_from_raw(cow.cast()) };
        }
        validator(&cow_pages.expect("page owner must be live"))
    }

    // All Set operations places a page, which must not currently be in a page queue, into the
    // specified queue. The backlink information of |object| and |page_offset| must be specified and
    // valid. If the page is either removed from the referenced object, or moved to a different
    // offset, the backlink information must be updated either by calling ChangeObjectOffsetLocked,
    // or removing the page completely from the queues.

    /// Places `page` into the wired queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_wired(&self, page: VmPagePtr, cow: &VmCowPages, offset: u64) {
        ksync::lock!(let mut guard = self.lock_list_lock());
        // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a PageQueue.
        unsafe {
            self.set_queue_backlink_locked_list(page, cow, offset, PageQueue::WIRED, &mut guard);
        }
    }

    /// Places `page` into the anonymous queue.
    ///
    /// `skip_reclaim` controls whether reclaiming the page should be forcibly skipped regardless
    /// of whether anonymous pages are considered reclaimable in general.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_anonymous(
        &self,
        page: VmPagePtr,
        cow: &VmCowPages,
        offset: u64,
        skip_reclaim: bool,
    ) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a
            // PageQueue.
            unsafe {
                self.set_queue_backlink_locked_list(
                    page,
                    cow,
                    offset,
                    if self.anonymous_is_reclaimable.load() && !skip_reclaim {
                        self.mru_gen_to_queue()
                    } else {
                        PageQueue::ANONYMOUS
                    },
                    &mut guard,
                );
            }
            #[cfg(debug_assertions)]
            {
                // SAFETY: `list_lock` is held.
                let maybe_dc = unsafe { &*self.debug_compressor.get() };
                if let Some(dc) = maybe_dc.as_ref() {
                    dc.add(page, cow, offset);
                }
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Places `page` into the general reclaimable queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_reclaim(&self, page: VmPagePtr, cow: &VmCowPages, offset: u64) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a
            // PageQueue.
            unsafe {
                self.set_queue_backlink_locked_list(
                    page,
                    cow,
                    offset,
                    self.mru_gen_to_queue(),
                    &mut guard,
                );
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Places `page` into the pager backed dirty queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_pager_backed_dirty(&self, page: VmPagePtr, cow: &VmCowPages, offset: u64) {
        ksync::lock!(let mut guard = self.lock_list_lock());
        // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a PageQueue.
        unsafe {
            self.set_queue_backlink_locked_list(
                page,
                cow,
                offset,
                PageQueue::PAGER_BACKED_DIRTY,
                &mut guard,
            );
        }
    }

    /// Places `page` into the anonymous zero fork queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_anonymous_zero_fork(&self, page: VmPagePtr, cow: &VmCowPages, offset: u64) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a
            // PageQueue.
            unsafe {
                self.set_queue_backlink_locked_list(
                    page,
                    cow,
                    offset,
                    if self.zero_fork_is_reclaimable.load() {
                        self.mru_gen_to_queue()
                    } else {
                        PageQueue::ANONYMOUS_ZERO_FORK
                    },
                    &mut guard,
                );
            }
            #[cfg(debug_assertions)]
            {
                // SAFETY: `list_lock` is held.
                let maybe_dc = unsafe { &*self.debug_compressor.get() };
                if let Some(dc) = maybe_dc.as_ref() {
                    dc.add(page, cow, offset);
                }
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Places `page` into the high priority queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, but not yet assigned to a PageQueue.
    pub unsafe fn set_high_priority(&self, page: VmPagePtr, cow: &VmCowPages, offset: u64) {
        ksync::lock!(let mut guard = self.lock_list_lock());
        // SAFETY: Caller guarantees `page` is owned by `cow` and not yet assigned to a PageQueue.
        unsafe {
            self.set_queue_backlink_locked_list(
                page,
                cow,
                offset,
                PageQueue::HIGH_PRIORITY,
                &mut guard,
            );
        }
    }

    // All Move operations change the queue that a page is considered to be in, but do not change
    // the object or offset backlink information. The page must currently be in a valid page
    // queue.

    /// Moves `page` to the wired queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_wired(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe { self.move_to_queue_locked_list(page, PageQueue::WIRED, &mut guard) };
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Moves `page` to the anonymous queue.
    ///
    /// `skip_reclaim` controls whether reclaiming the page should be forcibly skipped regardless
    /// of whether anonymous pages are considered reclaimable in general.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_anonymous(&self, page: VmPagePtr, skip_reclaim: bool) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe {
                self.move_to_queue_locked_list(
                    page,
                    if self.anonymous_is_reclaimable.load() && !skip_reclaim {
                        self.mru_gen_to_queue()
                    } else {
                        PageQueue::ANONYMOUS
                    },
                    &mut guard,
                );
                #[cfg(debug_assertions)]
                if let Some(dc) = (*self.debug_compressor.get()).as_ref() {
                    dc.add(
                        page,
                        &*(page.as_ref().get_object() as *const VmCowPages),
                        page.as_ref().get_page_offset(),
                    );
                }
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Moves `page` to the general reclaimable queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_reclaim(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe {
                self.move_to_queue_locked_list(page, self.mru_gen_to_queue(), &mut guard);
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Moves `page` to the "Don't Need" reclaim queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_reclaim_dont_need(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe {
                self.move_to_isolate_locked_list(page, ISOLATE_QUEUE_DONT_NEED, &mut guard);
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Moves `page` to the pager backed dirty queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_pager_backed_dirty(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe {
                self.move_to_queue_locked_list(page, PageQueue::PAGER_BACKED_DIRTY, &mut guard);
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Moves `page` to the high priority queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    pub unsafe fn move_to_high_priority(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // SAFETY: Caller guarantees `page` is valid and in a page queue, and `list_lock` is
            // held.
            unsafe {
                self.move_to_queue_locked_list(page, PageQueue::HIGH_PRIORITY, &mut guard);
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// If a page is presently in the anonymous (or reclaim queue, depending if anonymous pages are
    /// reclaimable) moves it to the appropriate anonymous zero fork queue (exact queue depends on
    /// whether zero forks are reclaimable or not). If the page is not in the anonymous queue then
    /// it is not modified.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    #[inline]
    pub unsafe fn move_anonymous_to_anonymous_zero_fork(&self, page: VmPagePtr) {
        // First perform a common case short-circuit where the page is already in the anonymous
        // queue and both the anonymous and zero fork queues are the same reclaimable queue. In
        // this case the page is already in the correct queue, and nothing needs to be done.
        // SAFETY: Caller guarantees `page` is in the OBJECT state and resides in a page queue.
        if self.zero_fork_is_reclaimable.load()
            && self.anonymous_is_reclaimable.load()
            && Self::queue_is_reclaim(PageQueue(
                unsafe { page.as_ref().get_page_queue_ref() }.load(Ordering::Relaxed),
            ))
        {
            return;
        }
        {
            ksync::lock!(let mut guard = self.lock_list_lock());
            // First check if the page is presently in whatever counts as the anonymous queue. If
            // it isn't, then we don't move it.
            // SAFETY: Caller guarantees `page` is in the OBJECT state and resides in a page queue,
            // and `list_lock` is held.
            unsafe {
                let queue = PageQueue(page.as_ref().get_page_queue_ref().load(Ordering::Relaxed));
                if self.anonymous_is_reclaimable.load() && !Self::queue_is_reclaim(queue) {
                    return;
                }
                if !self.anonymous_is_reclaimable.load() && queue != PageQueue::ANONYMOUS {
                    return;
                }
                // In the anonymous queue, move to whatever counts as the anonymous zero fork queue.
                self.move_to_queue_locked_list(
                    page,
                    if self.zero_fork_is_reclaimable.load() {
                        self.mru_gen_to_queue()
                    } else {
                        PageQueue::ANONYMOUS_ZERO_FORK
                    },
                    &mut guard,
                );
                #[cfg(debug_assertions)]
                if let Some(dc) = (*self.debug_compressor.get()).as_ref() {
                    dc.add(
                        page,
                        &*(page.as_ref().get_object() as *const VmCowPages),
                        page.as_ref().get_page_offset(),
                    );
                }
            }
        }
        self.maybe_check_active_ratio_aging(1);
    }

    /// Indicates that page has failed a compression attempted, and moves it to a separate queue to
    /// prevent it from being considered part of the reclaim set, which makes it neither active nor
    /// inactive. The specified page must be in the page queues, but if not presently in a reclaim
    /// queue this method will do nothing.
    /// TODO(https://fxbug.dev/42138396): Determine whether/how pages are moved back into the
    /// reclaim pool and either further generalize this to support pager backed, or specialize
    /// FailedReclaim to be explicitly only anonymous.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO, and assigned to this PageQueue.
    #[inline]
    pub unsafe fn compress_failed(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            // Move the page if its currently in some kind of reclaimable queue.
            // SAFETY: Caller guarantees `page` is in the OBJECT state and resides in a page queue,
            // and `list_lock` is held.
            unsafe {
                if Self::queue_is_reclaim(PageQueue(
                    page.as_ref().get_page_queue_ref().load(Ordering::Relaxed),
                )) {
                    self.move_to_queue_locked_list(page, PageQueue::FAILED_RECLAIM, &mut guard);
                }
            }
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Changes the backlink information for a page and should only be called by the page owner
    /// under its lock (that is the VMO lock). The page must currently be in a valid page queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO (and that VMOs lock is held), and
    /// assigned to this PageQueue.
    #[inline]
    pub unsafe fn change_object_offset(
        &self,
        page: VmPagePtr,
        object: &VmCowPages,
        page_offset: u64,
    ) {
        ksync::lock!(let guard = self.lock_list_lock());
        // SAFETY: Caller guarantees `page` is owned by `object` (with its lock held) and `guard`
        // holds `list_lock`.
        unsafe { self.change_object_offset_locked_list(page, object, page_offset, guard.token()) };
    }

    /// Batched version of `change_object_offset`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `pages` are currently owned by a VMO whose lock is held,
    /// `object`'s lock is also held and remains held until `pages` are moved into `object`'s page
    /// list at `offsets`, all `pages` are assigned to this `PageQueues`, and `pages` and `offsets`
    /// have matching lengths.
    // Deliberately not `#[inline]`: this processes up to a full batch per call, so the call is
    // amortized, and inlining would duplicate the `list_lock` (`KMutex`) loop into every caller.
    pub unsafe fn change_object_offset_array(
        &self,
        pages: &[VmPagePtr],
        object: &VmCowPages,
        offsets: &[u64],
    ) {
        debug_assert_eq!(pages.len(), offsets.len());
        // Both slices are cut to the same length up front, so that indexing them in the loop below
        // needs no bounds check with `list_lock` held.
        let count = pages.len().min(offsets.len());
        let pages = &pages[..count];
        let offsets = &offsets[..count];
        let mut i = 0;
        while i < count {
            ksync::lock!(let guard = self.lock_list_lock());
            // Use a do/while structure for the inner loop to ensure we at least make some progress
            // before checking again for a lock drop.
            loop {
                // SAFETY: Caller guarantees each `pages[i]`'s current owner lock and `object`'s
                // lock are held while `object` takes ownership of `pages[i]`, and `guard` holds
                // `list_lock`.
                unsafe {
                    self.change_object_offset_locked_list(
                        pages[i],
                        object,
                        offsets[i],
                        guard.token(),
                    )
                };
                i += 1;
                if i >= count || self.batch_op_should_drop_lock(i) {
                    break;
                }
            }
        }
    }

    /// Externally locked variant of `change_object_offset` that can be used for more efficient
    /// batch operations. In addition to the annotated lock, the VMO lock of the owner is also
    /// required to be held.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO (and its lock is held) and assigned to
    /// this PageQueue.`_token` proves the page queues `list_lock` is held.
    #[inline]
    pub unsafe fn change_object_offset_locked_list(
        &self,
        page: VmPagePtr,
        object: &VmCowPages,
        page_offset: u64,
        _token: &LockToken<'_, PageQueuesListLockClass>,
    ) {
        // SAFETY: Caller guarantees `page` is in the OBJECT state, currently resides in a valid
        // page queue, and both the VMO lock and `list_lock` are held.
        unsafe {
            let raw = page.as_ref();
            debug_assert_eq!(raw.state(), VmPageState::OBJECT);
            debug_assert!(!raw.is_free());
            debug_assert!(raw.get_node().in_container());
            debug_assert!(!raw.get_object().is_null());
            raw.set_object(object.as_raw().cast());
            raw.set_page_offset(page_offset);
        }
    }

    /// Removes the page from any page list and returns ownership of the queue_node.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    #[inline]
    pub unsafe fn remove(&self, page: VmPagePtr) {
        ksync::with_lock(self.lock_list_lock(), |guard| {
            // SAFETY: Caller guarantees `page` is owned by a VMO and assigned to this PageQueue,
            // and `guard` holds `list_lock`.
            unsafe { self.remove_locked_list(page, guard.token()) };
        });
        self.maybe_check_active_ratio_aging(1);
    }

    /// Batched version of `remove` that also places all the pages in the specified list.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `pages` are owned by a VMO and assigned to this PageQueue.
    // Deliberately not `#[inline]`: this processes up to a full batch per call, so the call is
    // amortized, and inlining duplicated the `list_lock` (`KMutex`)/LRU body into every
    // `BatchPQRemove` user.
    pub unsafe fn remove_array_into_list(
        &self,
        pages: &[VmPagePtr],
        mut out_list: Pin<&mut VmPageDoublyLinkedList>,
    ) {
        let count = pages.len();
        let mut i = 0;
        while i < count {
            ksync::lock!(let guard = self.lock_list_lock());
            // Use a do/while structure for the inner loop to ensure we at least make some progress
            // before checking again for a lock drop.
            loop {
                // SAFETY: Caller guarantees `pages[i]` is assigned to this PageQueue, `guard`
                // holds `list_lock`, and `pages[i]` is removed from queues before being pushed
                // into `out_list`.
                unsafe {
                    self.remove_locked_list(pages[i], guard.token());
                    out_list.as_mut().push_back_raw(pages[i].as_non_null());
                }
                i += 1;
                if i >= count || self.batch_op_should_drop_lock(i) {
                    break;
                }
            }
        }
        self.maybe_check_active_ratio_aging(count);
    }

    /// Tells the page queue this page has been accessed, and it should have its position in the
    /// queues updated.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `page` is owned by a VMO for the duration of the operation.
    #[inline]
    pub unsafe fn mark_accessed(&self, page: VmPagePtr) {
        PQ_ACCESSED_NORMAL.add(1);
        // SAFETY: Caller guarantees `page` is owned by a VMO (in OBJECT state) for the duration of
        // this call.
        let queue_ref = unsafe { page.as_ref().get_page_queue_ref() };
        let mut old_gen = queue_ref.load(Ordering::Relaxed);
        let target_queue = self.mru_gen_to_queue();
        if old_gen == target_queue.0 {
            PQ_ACCESSED_NORMAL_SAME_QUEUE.add(1);
            return;
        }
        loop {
            // If we ever find old_gen to not be in the active/inactive range then this means the
            // page has either been racily removed from, or was never in, the reclaim queue. In
            // which case we can return as there's nothing to be marked accessed.
            if !Self::queue_is_reclaim(PageQueue(old_gen)) {
                PQ_ACCESSED_NOT_RECLAIM.add(1);
                return;
            }
            // The Isolate queue is a reclaim queue, but we cannot just change the queue in the
            // vm_page_t and must actually move it between the lists.
            if old_gen == PageQueue::RECLAIM_ISOLATE.0 {
                // SAFETY: Caller guarantees `page` is owned by a VMO for the duration of the
                // operation.
                unsafe { self.mark_accessed_maybe_isolate(page) };
                return;
            }
            // Between loading the mru_gen and finally storing it in the queue_ref it's possible for
            // our calculated target_queue to become invalid. This is extremely unlikely as it would
            // require us to stall for long enough for the lru_gen to pass this point, but if it
            // does happen then ProcessLruQueues will notice our queue is invalid and correct our
            // age to be that of lru_gen.
            if let Err(actual) = queue_ref.compare_exchange_weak(
                old_gen,
                target_queue.0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                old_gen = actual;
            } else {
                break;
            }
        }
        // Use get_unchecked to query the page_queue_counts when using old_gen, since the compiler
        // does not know that it is within the bounds and will otherwise emit a needless bounds
        // check. target_queue.0 is statically known to be within the bounds, so regular indexing
        // does not emit the bounds check.
        // SAFETY: `old_gen` is a valid page queue index (`< NUM_PAGE_QUEUES`).
        unsafe {
            self.page_queue_counts.get_unchecked(old_gen as usize).fetch_sub(1, Ordering::Relaxed);
        }
        self.page_queue_counts[target_queue.0 as usize].fetch_add(1, Ordering::Relaxed);
        self.maybe_check_active_ratio_aging(1);
    }

    /// Converts an `AgeReason` to a human-readable string.
    pub fn string_from_age_reason(reason: AgeReason) -> &'static CStr {
        match reason {
            AgeReason::ActiveRatio => c"Active ratio",
            AgeReason::Timeout => c"Timeout",
            AgeReason::Manual => c"Manual",
        }
    }

    /// Performs a manually requested aging event. This ignores usual aging triggers / restrictions
    /// and waits, if necessary, for aging to be possible and then performs it.
    /// Only for tests and debugging.
    pub fn rotate_reclaim_queues(&self) {
        ksync::lock!(let mut guard = self.lock_lock());
        // 'Force' aging to happen by processing the lru queue until we are able to increment the
        // mru gen. This directly manipulates the mru gen instead of using `try_aging_locked` as it
        // intentionally sidesteps certain updates.
        while !self.can_increment_mru_gen_locked(guard.token()) {
            // `Ordering::Relaxed` is sufficient because `self.lock` is held.
            let target_gen = self.lru_gen.load(Ordering::Relaxed) + 1;
            guard.as_mut().call_unlocked(|| {
                self.process_lru_queue(target_gen, None);
            });
        }
        self.increment_mru_gen_locked(AgeReason::Manual, guard.as_mut());
    }

    /// Moves a page from from the anonymous zero fork queue into the anonymous queue and returns
    /// the backlink information. If the zero fork queue is empty then a nullopt is returned,
    /// otherwise if it has_value the vmo field may be null to indicate that the vmo is running
    /// its destructor (see VmoBacklink for more details).
    pub fn pop_anonymous_zero_fork(&self) -> Option<VmoBacklink> {
        let ret = ksync::with_lock(self.lock_list_lock(), |mut guard| {
            let page_opt = guard.fields().page_queues[PageQueue::ANONYMOUS_ZERO_FORK.0 as usize]
                .back()
                .map(|raw| VmPagePtr::new(NonNull::from(raw)));
            if let Some(page) = page_opt {
                // SAFETY: `page` was just obtained from a `VmPageDoublyLinkedList` in `page_queues`
                // under `list_lock`, so it points to a live PMM `VmPage` in the OBJECT state.
                let raw = unsafe { page.as_ref() };
                // SAFETY: `raw` is in the OBJECT state under `list_lock`.
                let cow_ptr = unsafe { raw.get_object() };
                // SAFETY: `raw` is in the OBJECT state under `list_lock`.
                let offset = unsafe { raw.get_page_offset() };
                debug_assert!(!cow_ptr.is_null());
                // SAFETY: `page` is a live `VmPage` currently in `PageQueue::ANONYMOUS_ZERO_FORK`,
                // and `guard` holds `self.list_lock`.
                unsafe {
                    self.move_to_queue_locked_list(page, PageQueue::ANONYMOUS, &mut guard);
                }
                // SAFETY: `raw` is in `PageQueues` under `list_lock`, so `cow_ptr` is non-null,
                // properly aligned, and points to a live `VmCowPages` that cannot complete
                // destruction while any of its pages remain in `PageQueues`.
                let cow = unsafe { VmCowPages::upgrade_from_raw(cow_ptr.cast()) };
                Some(VmoBacklink { cow, page, offset })
            } else {
                None
            }
        });
        if ret.is_some() {
            self.maybe_check_active_ratio_aging(1);
        }
        ret
    }

    /// Looks at the isolate queues and returns backlink information of the first page found. If the
    /// isolate queue is empty then LRU queues up to |lowest_queue| epochs from the most recent will
    /// be processed to attempt to fill the isolate list. If no page was found a nullopt is
    /// returned, otherwise if it has_value the vmo field may be null to indicate that the vmo
    /// is running its destructor (see VmoBacklink for more details). If a page is returned its
    /// location in the reclaim queue is not modified.
    pub fn peek_isolate(&self, mut lowest_queue: usize) -> Option<VmoBacklink> {
        // Ignore any requests to evict from the active queues as this is never allowed.
        lowest_queue = lowest_queue.max(NUM_ACTIVE_QUEUES);
        // Whether we're allowed to peek from all but the active queues (for example, under OOM or
        // routine all-inactive reclamation).
        let peek_all_inactive = lowest_queue == NUM_ACTIVE_QUEUES;

        // TODO(adanis): Restructure this loop such that there is no question about its
        // termination, but for now be paranoid.
        const MAX_ITERATIONS: usize = NUM_RECLAIM * 2;
        let mut loop_iterations: usize = 0;

        loop {
            // Peek the Isolate queue in case anything is ready for us.
            let result = self.peek_isolate_list();
            if result.is_some() {
                return result;
            }
            let prev_iterations = loop_iterations;
            loop_iterations += 1;
            if prev_iterations > MAX_ITERATIONS {
                // Relaxed: Diagnostic logging only; no ordering with other state is required.
                kernel_oops!(
                    "[pq]: peek_isolate iterated more than {} times ({}). lru:{} mru:{}\n",
                    MAX_ITERATIONS,
                    loop_iterations,
                    self.lru_gen.load(Ordering::Relaxed),
                    self.mru_gen.load(Ordering::Relaxed),
                );
            }

            // Synchronize with any aging that was outstanding at the time of this call, and then
            // use that updated mru_gen to compute the lru_target. Only do this for the first
            // iteration of the loop, because we want to meet the termination condition to break
            // out of the loop, which might not happen if we update mru_gen every time.
            if loop_iterations == 1 {
                self.synchronize_with_aging();
                if peek_all_inactive {
                    PQ_PEEK_SYNC_AGING_ALL_INACTIVE.add(1);
                } else {
                    PQ_PEEK_SYNC_AGING.add(1);
                }
            }
            // The limit gen is 1 larger than the lowest queue because evicting from queue X is
            // done by attempting to make the lru queue be X+1.
            // Relaxed: `mru_gen` and `lru_gen` are monotonic generation counters;
            // `process_lru_queue` re-reads `lru_gen` under `self.lock`.
            let lru_limit = self.mru_gen.load(Ordering::Relaxed) - (lowest_queue as u64 - 1);
            // Attempt to process one generation at a time to limit the work done before we find a
            // reclaimable page.
            let lru_target = self.lru_gen.load(Ordering::Relaxed) + 1;
            if lru_target > lru_limit {
                return self.peek_isolate_list();
            }
            // Although we only need a single page in the Isolate queue to return for the peek
            // result, under the assumption that the caller is probably going to peek multiple
            // pages move a few pages for efficiency.
            // We do not want to process the entire LRU queue since it could contain tends to
            // hundreds of thousands of items and so the full processing is left to the LruThread.
            // If this returns `None` then `lru_gen` has advanced, so the loop makes progress.
            let isolated = self.process_lru_queue_impl(lru_target, Some(16), ProcessLruMode::Peek);
            if peek_all_inactive {
                PQ_PEEK_PROCESS_LRU_ALL_INACTIVE.add(1);
            } else {
                PQ_PEEK_PROCESS_LRU.add(1);
            }
            if isolated.is_some() {
                return isolated;
            }
        }
    }

    /// Can be called while the |page| is known to be in the loaned state. This method checks if it
    /// is in the page queues, and if so returns a reference to the cow pages that owns it.
    /// The page must be 'owned' by the caller, in so far as the page->state() is guaranteed to not
    /// be changing.
    ///
    /// # Safety
    ///
    /// Caller must guarantee `page` is valid and in the loaned state with `state()` not changing.
    ///
    /// # Safety-usable invariant
    ///
    /// If `Some(backlink)` is returned and `backlink.cow` is `Some(cow)`, then `cow.can_evict()`
    /// holds: loaned pages are only inserted via `VmCowPages::replace_page_locked`
    /// (`alloc_loaned_page`), which requires `can_borrow()` (implying `can_evict()`, immutable
    /// over the `VmCowPages`'s lifetime), and loaned pages reside only in that non-hidden root
    /// VMO.
    pub unsafe fn get_cow_for_loaned_page(&self, page: VmPagePtr) -> Option<VmoBacklink> {
        // SAFETY: Caller guarantees `page` is a valid loaned page with `state()` not changing.
        let raw = unsafe { page.as_ref() };
        debug_assert!(raw.is_loaned());
        let state = raw.state();
        match state {
            VmPageState::FREE_LOANED => {
                // Page is not owned by the page queues, so no cow pages to lookup.
                None
            }
            VmPageState::OBJECT => {
                // Delaying the lock acquisition and then reading the object field here is safe
                // since the caller has guaranteed that the page state is not changing, and then
                // the object field is only modified under `list_lock`, which we will be holding.
                ksync::lock!(let _guard = self.lock_list_lock());
                // SAFETY: `raw` is in the OBJECT state and `list_lock` is held.
                let cow_ptr = unsafe { raw.get_object() };
                if cow_ptr.is_null() {
                    // Our examination of the state was racy and this page may or may not be owned
                    // by a VMO, but it's not in the page queues. It is the responsibility of the
                    // caller to deal with scenario and the fact that once we drop our lock the
                    // page could get inserted into the page queues.
                    return None;
                }
                // There is a using/borrowing cow and we know it is still alive as we hold the
                // PageQueues lock, and the cow may not destruct while it still has pages.
                // SAFETY: `raw` is in the OBJECT state and `list_lock` is held.
                let offset = unsafe { raw.get_page_offset() };
                // SAFETY: `cow_ptr` is non-null while `raw` is in the OBJECT state under
                // `list_lock`, so `cow_ptr` points to a live `VmCowPages` kept alive by `raw`'s
                // residency in `PageQueues`.
                let cow = unsafe { VmCowPages::upgrade_from_raw(cow_ptr.cast()) };
                debug_assert!(cow.is_some());
                Some(VmoBacklink { cow, page, offset })
            }
            VmPageState::ALLOC => {
                // Page is moving between the PMM and a VMO in some direction, but is not in the
                // page queues.
                None
            }
            _ => {
                // A loaned page in any other state is invalid and represents a programming error
                // or bug.
                panic!("Unexpected page state {} for loaned page", page_state_to_string(state));
            }
        }
    }

    /// Returns the reclaim and high-priority (reclamation-disabled) queue counts under a single
    /// `list_lock` acquisition. Called from the `zx_object_get_info()` syscall.
    pub fn get_reclaim_queue_counts(&self) -> ReclaimCounts {
        let mut counts = ReclaimCounts::default();

        // Grab the lock to prevent LRU processing, this lets us get a slightly less racy snapshot
        // of the queue counts, although we may still double count pages that move after we
        // count them. Specifically any parallel callers of MarkAccessed could move a page
        // and change the counts, causing us to either double count or miss count that page.
        // As these counts are not load bearing we accept the very small chance of
        // potentially being off a few pages.
        ksync::lock!(let _guard = self.lock_list_lock());
        let lru = self.lru_gen.load(Ordering::Relaxed);
        let mru = self.mru_gen.load(Ordering::Relaxed);

        counts.total = 0;
        for index in lru..=mru {
            let count = self.page_queue_counts[Self::gen_to_queue(index).0 as usize]
                .load(Ordering::Relaxed);
            // Distance to the MRU, and not the LRU, determines the bucket the count goes into. This
            // is to match the logic in PeekPagerBacked, which is also based on distance
            // to MRU.
            if index > mru - NUM_ACTIVE_QUEUES as u64 {
                counts.newest += count;
            } else if index <= mru - (NUM_RECLAIM as u64 - NUM_OLDEST_QUEUES as u64) {
                counts.oldest += count;
            }
            counts.total += count;
        }
        // Account the Isolate queue length under |oldest|, since (Isolate + oldest LRU) pages are
        // eligible for reclamation first. |oldest| is meant to track pages eligible for eviction
        // first.
        let inactive_count =
            self.page_queue_counts[PageQueue::RECLAIM_ISOLATE.0 as usize].load(Ordering::Relaxed);
        counts.oldest += inactive_count;
        counts.total += inactive_count;
        // High-priority pages have reclamation disabled and are reported separately from `total`.
        counts.high_priority =
            self.page_queue_counts[PageQueue::HIGH_PRIORITY.0 as usize].load(Ordering::Relaxed);
        counts
    }

    /// Returns the length of all the queues. Lookups of the lengths are not synchronized and are
    /// only cohesive with respect to concurrent actions if the caller is otherwise guaranteeing
    /// that QueueOperations are not happening in parallel.
    pub fn queue_counts(&self) -> Counts {
        let mut counts = Counts::default();

        // Grab the lock to prevent LRU processing, this lets us get a slightly less racy snapshot
        // of the queue counts. We may still double count pages that move after we count
        // them.
        ksync::lock!(let _guard = self.lock_list_lock());
        let lru = self.lru_gen.load(Ordering::Relaxed);
        let mru = self.mru_gen.load(Ordering::Relaxed);

        for index in lru..=mru {
            counts.reclaim[(mru - index) as usize] = self.page_queue_counts
                [Self::gen_to_queue(index).0 as usize]
                .load(Ordering::Relaxed);
        }
        counts.reclaim_isolate =
            self.page_queue_counts[PageQueue::RECLAIM_ISOLATE.0 as usize].load(Ordering::Relaxed);
        counts.pager_backed_dirty = self.page_queue_counts
            [PageQueue::PAGER_BACKED_DIRTY.0 as usize]
            .load(Ordering::Relaxed);
        counts.anonymous =
            self.page_queue_counts[PageQueue::ANONYMOUS.0 as usize].load(Ordering::Relaxed);
        counts.wired = self.page_queue_counts[PageQueue::WIRED.0 as usize].load(Ordering::Relaxed);
        counts.anonymous_zero_fork = self.page_queue_counts
            [PageQueue::ANONYMOUS_ZERO_FORK.0 as usize]
            .load(Ordering::Relaxed);
        counts.failed_reclaim =
            self.page_queue_counts[PageQueue::FAILED_RECLAIM.0 as usize].load(Ordering::Relaxed);
        counts.high_priority =
            self.page_queue_counts[PageQueue::HIGH_PRIORITY.0 as usize].load(Ordering::Relaxed);
        counts
    }

    /// Returns an approximate count of inactive reclaimable pages across the queues.
    ///
    /// Acquires `self.lock` so `mru_gen` cannot rotate while classifying queues, but does not
    /// acquire `self.list_lock`, so the sum is a non-atomic snapshot across queues. Concurrent
    /// `list_lock`-only moves (such as [`Self::move_to_reclaim_dont_need`]) or lockless
    /// [`Self::mark_accessed`] updates can transiently skew the sum. Uses wrapping addition and
    /// clamps transient negative sums to zero so concurrent `mark_accessed` and `remove`
    /// reorderings cannot overflow or return a wrapped count.
    pub fn count_inactive_pages(&self) -> usize {
        ksync::lock!(let guard = self.lock_lock());
        self.count_inactive_pages_locked(guard.token())
    }

    /// Same as [`Self::count_inactive_pages`], for callers that already hold `self.lock`.
    fn count_inactive_pages_locked(&self, _token: &LockToken<'_, PageQueuesLockClass>) -> usize {
        // `self.lock` is held, so `mru_gen` cannot rotate while iterating `page_queue_counts`.
        self.get_active_inactive_counts().inactive
    }

    /// Retrieves the current number of active and inactive pages across the queues.
    ///
    /// Uses wrapping addition and clamps transient negative sums to zero so concurrent
    /// `mark_accessed` and `remove` or LRU-isolation reorderings cannot overflow or return a
    /// wrapped count.
    pub fn get_active_inactive_counts(&self) -> ActiveInactiveCounts {
        let mut active_count: usize = 0;
        let mut inactive_count: usize = 0;
        let mru = self.mru_gen_to_queue();
        // Queues below `RECLAIM_ISOLATE` are neither active nor inactive (see `queue_is_reclaim`).
        for queue in PageQueue::RECLAIM_ISOLATE.0..PageQueue::NUM_QUEUES.0 {
            // `Ordering::Relaxed` is sufficient because `page_queue_counts` are approximate
            // counters; synchronized callers establish happens-before via `self.lock` or
            // `lazy_active_ratio_aging_skips`.
            let count = self.page_queue_counts[queue as usize].load(Ordering::Relaxed);
            if Self::queue_is_active(PageQueue(queue), mru) {
                active_count = active_count.wrapping_add(count);
            }
            if Self::queue_is_inactive(PageQueue(queue), mru) {
                inactive_count = inactive_count.wrapping_add(count);
            }
        }
        ActiveInactiveCounts {
            active: (active_count as isize).max(0) as usize,
            inactive: (inactive_count as isize).max(0) as usize,
        }
    }

    /// Dumps page queue state to the debug console.
    pub fn dump(&self) {
        // Need to grab a copy of all the counts and generations. As the lock is needed to acquire
        // the active/inactive counts, also hold the lock over the copying of the counts to avoid
        // needless races.
        let mru_gen;
        let lru_gen;
        let mut counts = [0usize; NUM_RECLAIM];
        let inactive_count;
        let failed_reclaim;
        let dirty;
        let last_age_time;
        let last_age_reason;
        let activeinactive;
        {
            ksync::lock!(let guard = self.lock_lock());
            // Relaxed: `mru_gen`, `lru_gen`, and `last_age_time` are only modified under
            // `self.lock` (which is held here), and `page_queue_counts` are advisory diagnostic
            // counters that do not synchronize other memory accesses.
            mru_gen = self.mru_gen.load(Ordering::Relaxed);
            lru_gen = self.lru_gen.load(Ordering::Relaxed);
            failed_reclaim = self.page_queue_counts[PageQueue::FAILED_RECLAIM.0 as usize]
                .load(Ordering::Relaxed);
            inactive_count = self.page_queue_counts[PageQueue::RECLAIM_ISOLATE.0 as usize]
                .load(Ordering::Relaxed);
            dirty = self.page_queue_counts[PageQueue::PAGER_BACKED_DIRTY.0 as usize]
                .load(Ordering::Relaxed);
            for (i, count) in counts.iter_mut().enumerate() {
                *count = self.page_queue_counts[PageQueue::RECLAIM_BASE.0 as usize + i]
                    .load(Ordering::Relaxed);
            }
            activeinactive = self.get_active_inactive_counts();
            last_age_time = self.last_age_time.load(Ordering::Relaxed);
            last_age_reason = *guard.fields().last_age_reason;
        }

        // Small arbitrary number that should be more than large enough to hold the constructed
        // string without causing stack allocation pressure.
        const BUF_SIZE: usize = 50;
        let mut buf = [0u8; BUF_SIZE];
        let mut buf_len = 0;
        // This formats the counts of all buckets, not just those within the mru->lru range, even
        // though any buckets not in that range should always have a count of zero. The format this
        // generates is:
        // [active],[active],inactive,inactive,{last inactive},should-be-zero,should-be-zero
        // Although the inactive and should-be-zero use the same formatting, they are broken up by
        // the {last inactive}.
        for i in 0..NUM_RECLAIM as u64 {
            let queue = Self::gen_to_queue(mru_gen - i);
            let count = counts[(queue.0 - PageQueue::RECLAIM_BASE.0) as usize];
            assert!(buf_len < BUF_SIZE);
            let remain = &mut buf[buf_len..];
            let remain_len = remain.len();
            let write_len = if i < NUM_ACTIVE_QUEUES as u64 {
                kformat!(remain, "[{:u}],", count).len()
            } else if i == mru_gen - lru_gen {
                kformat!(remain, "{{{:u}}},", count).len()
            } else {
                kformat!(remain, "{:u},", count).len()
            };
            if write_len + 1 >= remain_len {
                // Buffer too small, just use whatever we have constructed so far.
                buf_len += write_len;
                break;
            }
            buf_len += write_len;
        }

        let current = current_mono_time();
        let age_time_diff = current.0.saturating_sub(last_age_time);
        const NANOS_PER_SEC: i64 = DurationMono::from_seconds(1).into_nanos();
        let tv_sec = age_time_diff / NANOS_PER_SEC;
        let tv_nsec = age_time_diff % NANOS_PER_SEC;

        kprintln!(
            concat!(
                "pq: MRU:{mru_gen:u} ({tv_sec}.{tv_nsec}s ago, {:cs}) ",
                "LRU:{lru_gen:u} Act/Inact:{:u}/{:u}"
            ),
            Self::string_from_age_reason(last_age_reason),
            activeinactive.active,
            activeinactive.inactive,
        );
        kprintln!(
            "pq: {:s} Isolate:{inactive_count:u} Dirty:{dirty:u} Fail:{failed_reclaim:u}",
            &buf[..buf_len],
        );
    }

    /// Returns a global count of all pages compressed at the point of LRU change. This is a global
    /// method and will include stats from every `PageQueues` that has been instantiated.
    pub fn get_lru_pages_compressed() -> u64 {
        PQ_LRU_PAGES_COMPRESSED.sum_across_all_cpus() as u64
    }

    /// Enables reclamation of anonymous pages by causing them to be placed into the reclaimable
    /// queue instead of the dedicated anonymous queue. The |zero_forks| parameter controls
    /// whether the anonymous zero forks should also go into the general reclaimable queue or
    /// not. Any pages already placed into the anonymous queues will be moved over, and there is
    /// no way to disable this once enabled.
    pub fn enable_anonymous_reclaim(&self, zero_forks: bool) {
        ksync::with_lock(self.lock_list_lock(), |mut guard| {
            self.anonymous_is_reclaimable.store(true);
            self.zero_fork_is_reclaimable.store(zero_forks);

            let mru_queue = self.mru_gen_to_queue();

            // Migrate any existing pages into the reclaimable queues.
            while !guard.fields().page_queues[PageQueue::ANONYMOUS.0 as usize].is_empty() {
                let page = VmPagePtr::new(NonNull::from(
                    guard.fields().page_queues[PageQueue::ANONYMOUS.0 as usize].front().unwrap(),
                ));
                // SAFETY: `page` is at the front of `page_queues[ANONYMOUS]` under `list_lock`.
                unsafe { self.move_to_queue_locked_list(page, mru_queue, &mut guard) };
            }
            while zero_forks
                && !guard.fields().page_queues[PageQueue::ANONYMOUS_ZERO_FORK.0 as usize].is_empty()
            {
                let page = VmPagePtr::new(NonNull::from(
                    guard.fields().page_queues[PageQueue::ANONYMOUS_ZERO_FORK.0 as usize]
                        .front()
                        .unwrap(),
                ));
                // SAFETY: `page` is at the front of `page_queues[ANONYMOUS_ZERO_FORK]` under
                // `list_lock`.
                unsafe { self.move_to_queue_locked_list(page, mru_queue, &mut guard) };
            }
        });
        ksync::lock!(let mut guard = self.lock_lock());
        self.check_active_ratio_aging_locked(guard.as_mut());
        self.check_inactive_memory_signal_locked(guard.as_mut());
    }

    /// Returns whether or not the reclaim queues only include pager backed pages or not.
    #[inline]
    pub fn reclaim_is_only_pager_backed(&self) -> bool {
        !self.anonymous_is_reclaimable.load()
    }

    /// Returns whether or not anonymous zero-fork pages are placed into the reclaim queues rather
    /// than the dedicated anonymous zero-fork queue.
    #[inline]
    pub fn zero_fork_is_reclaimable(&self) -> bool {
        self.zero_fork_is_reclaimable.load()
    }

    /// Returns true if the page is in an isolate queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    #[inline]
    pub unsafe fn is_page_reclaimable(page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` is attached to a VM object.
        let raw = unsafe { page.as_ref() };
        // SAFETY: `raw` is in the OBJECT state.
        unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed) == PageQueue::RECLAIM_ISOLATE.0
    }

    // These query functions are marked debug as it is generally a racy way to determine a pages
    // state and these are exposed for the purpose of writing tests or asserts against the
    // PageQueues.

    /// Checks if a page is in a reclaim queue.
    ///
    /// This returns an optional value that, if the page is in a reclaim queue, will contain the
    /// index of the queue that the page was in.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_reclaim(&self, page: VmPagePtr) -> Option<usize> {
        // SAFETY: validity of page asserted by caller.
        unsafe { self.debug_page_is_specific_reclaim(page, |_| true) }
    }

    /// Checks if a page is in the reclaim isolate queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_reclaim_isolate(&self, page: VmPagePtr) -> bool {
        // SAFETY: validity of page asserted by caller.
        unsafe {
            self.debug_page_is_specific_queue(page, PageQueue::RECLAIM_ISOLATE, |cow| {
                cow.can_evict()
            })
        }
    }

    /// Checks if a page is in the failed reclaim queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue for the
    /// duration of the call.
    #[cfg(ktest)]
    pub unsafe fn debug_page_is_failed_reclaim(&self, page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` remains a live `VmPage` owned by a VMO for the duration
        // of the call.
        let raw = unsafe { page.as_ref() };
        // SAFETY: Caller guarantees `raw` remains in the `OBJECT` state (so the `object` union arm
        // is active) across the atomic load.
        unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed) == PageQueue::FAILED_RECLAIM.0
    }

    /// Checks if a page is in the pager backed dirty queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_pager_backed_dirty(&self, page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` is attached to a VM object.
        let raw = unsafe { page.as_ref() };
        // SAFETY: `raw` is in the OBJECT state.
        unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed)
            == PageQueue::PAGER_BACKED_DIRTY.0
    }

    /// Checks if a page is in the anonymous queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_anonymous(&self, page: VmPagePtr) -> bool {
        if self.reclaim_is_only_pager_backed() {
            // SAFETY: Caller guarantees `page` is attached to a VM object.
            let raw = unsafe { page.as_ref() };
            // SAFETY: `raw` is in the OBJECT state.
            return unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed)
                == PageQueue::ANONYMOUS.0;
        }
        // SAFETY: validity of page asserted by caller.
        unsafe { self.debug_page_is_specific_reclaim(page, |cow| !cow.can_evict()).is_some() }
    }

    /// Checks if a page is in the wired queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_wired(&self, page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` is attached to a VM object.
        let raw = unsafe { page.as_ref() };
        // SAFETY: `raw` is in the OBJECT state.
        unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed) == PageQueue::WIRED.0
    }

    /// Checks if a page is in the high priority queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_high_priority(&self, page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` is attached to a VM object.
        let raw = unsafe { page.as_ref() };
        // SAFETY: `raw` is in the OBJECT state.
        unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed) == PageQueue::HIGH_PRIORITY.0
    }

    /// Checks if a page is in the anonymous zero fork queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_anonymous_zero_fork(&self, page: VmPagePtr) -> bool {
        if !self.zero_fork_is_reclaimable() {
            // SAFETY: Caller guarantees `page` is attached to a VM object.
            let raw = unsafe { page.as_ref() };
            // SAFETY: `raw` is in the OBJECT state.
            return unsafe { raw.get_page_queue_ref() }.load(Ordering::Relaxed)
                == PageQueue::ANONYMOUS_ZERO_FORK.0;
        }
        // SAFETY: validity of page asserted by caller.
        unsafe { self.debug_page_is_specific_reclaim(page, |cow| !cow.can_evict()).is_some() }
    }

    /// Checks if a page is in any anonymous queue.
    ///
    /// # Safety
    ///
    /// The caller must guarantee `page` is owned by a VMO and assigned to this PageQueue.
    pub unsafe fn debug_page_is_any_anonymous(&self, page: VmPagePtr) -> bool {
        // SAFETY: Caller guarantees `page` is owned by a VMO and assigned to this PageQueue.
        unsafe {
            self.debug_page_is_anonymous(page) || self.debug_page_is_anonymous_zero_fork(page)
        }
    }

    // These methods are public so that the scanner can call. Once the scanner is an object that can
    // be friended, and not a collection of anonymous functions, these can be made private.

    /// Creates any threads for queue management. This needs to be done separately to construction
    /// as there is a recursive dependency where creating threads will need to manipulate pages,
    /// which will call back into the page queues.
    ///
    /// Delaying thread creation is fine as these threads are purely for aging and eviction
    /// management, which is not needed during early kernel boot.
    ///
    /// Failure to start the threads may cause operations such as `rotate_reclaim_queues` to block
    /// indefinitely as they might attempt to offload work to a nonexistent thread. This issue is
    /// only relevant for unittests that may wish to avoid starting the threads for some tests.
    ///
    /// It is the responsibility of the caller to only call this once, otherwise it will panic.
    ///
    /// # Safety
    ///
    /// - The caller must ensure this method is called at most once on `self`, and that `self.lock`
    ///   is not held by the current thread.
    /// - The caller must ensure `self` remains pinned and valid at its address until
    ///   `stop_threads` or `PinnedDrop` completes.
    pub unsafe fn start_threads(
        &self,
        min_mru_rotate_time: DurationMono,
        max_mru_rotate_time: DurationMono,
    ) {
        extern "C" fn mru_thread_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `start_threads` passes `core::ptr::from_ref(self).cast_mut().cast()` as
            // `arg`, and the caller of `start_threads` guarantees `self` remains pinned and valid
            // until `stop_threads` or `PinnedDrop` joins this thread. Because `PageQueues` is
            // `!Unpin` and every field accessed by the thread is behind `UnsafeCell` (atomics,
            // `KMutex`, `AutounsignalEvent`, or `#[guarded_by]`), shared access (`&PageQueues`) is
            // sound even when `PinnedDrop` receives `Pin<&mut PageQueues>` before calling
            // `stop_threads`.
            let pq = unsafe { &*arg.cast::<PageQueues>().cast_const() };
            pq.mru_thread();
            0
        }

        extern "C" fn lru_thread_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `start_threads` passes `core::ptr::from_ref(self).cast_mut().cast()` as
            // `arg`, and the caller of `start_threads` guarantees `self` remains pinned and valid
            // until `stop_threads` or `PinnedDrop` joins this thread. Because `PageQueues` is
            // `!Unpin` and every field accessed by the thread is behind `UnsafeCell` (atomics,
            // `KMutex`, `AutounsignalEvent`, or `#[guarded_by]`), shared access (`&PageQueues`) is
            // sound even when `PinnedDrop` receives `Pin<&mut PageQueues>` before calling
            // `stop_threads`.
            let pq = unsafe { &*arg.cast::<PageQueues>().cast_const() };
            pq.lru_thread();
            0
        }

        // Clamp the max rotate to the minimum.
        let max_mru_rotate_time = max_mru_rotate_time.max(min_mru_rotate_time);
        // Prevent a rotation rate that is too small.
        let max_mru_rotate_time = max_mru_rotate_time.max(DurationMono::from_seconds(1));

        // Cannot perform all of thread creation under the lock as thread creation requires
        // allocations so we create in temporaries first and then stash.
        // SAFETY: `c"page-queue-mru-thread"` is a valid NUL-terminated C string, and the caller
        // guarantees `self` outlives the thread (joined in `stop_threads` / `PinnedDrop`).
        let mru = unsafe {
            thread::create_with_priority(
                c"page-queue-mru-thread".as_ptr(),
                mru_thread_entry,
                core::ptr::from_ref(self).cast_mut().cast(),
                thread::LOW_PRIORITY,
            )
        }
        .expect("failed to create mru thread");

        // SAFETY: `c"page-queue-lru-thread"` is a valid NUL-terminated C string, and the caller
        // guarantees `self` outlives the thread (joined in `stop_threads` / `PinnedDrop`).
        let lru = unsafe {
            thread::create_with_priority(
                c"page-queue-lru-thread".as_ptr(),
                lru_thread_entry,
                core::ptr::from_ref(self).cast_mut().cast(),
                thread::LOW_PRIORITY,
            )
        }
        .expect("failed to create lru thread");

        ksync::with_lock(self.lock_lock(), |mut guard| {
            assert!(!self.shutdown_threads.load(Ordering::Relaxed));
            assert!(self.mru_thread.load(Ordering::Relaxed).is_null());
            assert!(self.lru_thread.load(Ordering::Relaxed).is_null());
            let fields = guard.as_mut().fields_mut();
            *fields.min_mru_rotate_time = min_mru_rotate_time;
            *fields.max_mru_rotate_time = max_mru_rotate_time;
            self.mru_thread.store(mru.as_raw(), Ordering::Relaxed);
            self.lru_thread.store(lru.as_raw(), Ordering::Relaxed);
            // Kick start any LRU processing that might be pending to ensure it doesn't spuriously
            // timeout.
            self.maybe_trigger_lru_processing_locked(guard.token());
        });

        // SAFETY: `mru` and `lru` were just created and have not been resumed yet.
        unsafe {
            mru.resume();
            lru.resume();
        }
    }

    /// Initializes and starts the debug compression, which attempts to immediately compress a
    /// random subset of pages added to the page queues. It is an error to call this if there is
    /// no compressor or if not running in debug mode.
    #[cold]
    #[inline(never)]
    pub fn start_debug_compressor(&self) {
        // The debug compressor should not be enabled without debug asserts as we guard all usages
        // of the debug compressor with compile time checks so that it cannot impact the
        // performance of release versions.
        #[cfg(not(debug_assertions))]
        unreachable!("The debug compressor should not be enabled without debug asserts");
        #[cfg(debug_assertions)]
        {
            let compressor =
                kalloc::Box::try_pin_init(super::debug_compressor::DebugCompressor::init())
                    .expect("Failed to allocate VmDebugCompressor");
            compressor.init_thread().expect("Failed to initialize debug compressor thread");
            ksync::lock!(let _guard = self.lock_list_lock());
            // SAFETY: `list_lock` is held, providing exclusive access to `self.debug_compressor`,
            // and the `assert!(dc.is_none())` below upholds the `debug_compressor` field invariant
            // that it transitions from `None` to `Some` at most once under `list_lock`.
            let dc = unsafe { &mut *self.debug_compressor.get() };
            // We should only be initializing the debug compressor once.
            assert!(dc.is_none());
            *dc = Some(compressor);
        }
    }

    /// Sets the active ratio multiplier.
    pub fn set_active_ratio_multiplier(&self, multiplier: u32) {
        ksync::lock!(let mut guard = self.lock_lock());
        *guard.as_mut().active_ratio_multiplier_mut() = multiplier as i64;
        // The change in multiplier might have caused us to need to age.
        self.check_active_ratio_aging_locked(guard.as_mut());
    }

    /// Sets the LRU action.
    pub fn set_lru_action(&self, action: LruAction) {
        ksync::lock!(let mut guard = self.lock_lock());
        *guard.as_mut().fields_mut().lru_action = action;
    }

    /// Controls to enable and disable the active aging system. These must be called alternately and
    /// not in parallel. That is, it is an error to call `disable_aging` twice without calling
    /// `enable_aging` in between. Similar for `enable_aging`.
    pub fn disable_aging(&self) {
        // Take `lock` over disabling aging to ensure `mru_thread` is not presently aging and
        // will therefore observe the `aging_disabled` flag next time it runs.
        ksync::with_lock(self.lock_lock(), |mut guard| {
            // Validate a double `disable_aging` is not happening.
            if *guard.fields().aging_disabled {
                panic!("Mismatched disable/enable pair");
            }
            *guard.as_mut().fields_mut().aging_disabled = true;
            // Drop `lock` before pausing `debug_compressor` below which might trigger VMO
            // destruction and acquire the heap lock.
        });

        #[cfg(debug_assertions)]
        {
            // Pause might drop the last reference to a VMO and trigger VMO destruction, which
            // would then call back into the page queues, so we must not hold `list_lock` over the
            // operation. We can utilize the fact that once `debug_compressor` is set it is never
            // destroyed, so can take a raw pointer to it.
            let dc = ksync::with_lock(self.lock_list_lock(), |_guard| {
                // SAFETY: `self.debug_compressor` is only modified in `start_debug_compressor`
                // while holding `list_lock`, which we hold here.
                let dc = unsafe { &*self.debug_compressor.get() };
                dc.as_ref().map(|b| &**b as *const super::debug_compressor::DebugCompressor)
            });
            if let Some(dc_ptr) = dc {
                // SAFETY: Once initialized, the `Pin<Box<DebugCompressor>>` inside
                // `debug_compressor` is never replaced or dropped until `PageQueues` is dropped,
                // and `pause` only requires `&DebugCompressor`.
                unsafe { &*dc_ptr }.pause();
            }
        }
    }

    /// Controls to enable and disable the active aging system. These must be called alternately and
    /// not in parallel. That is, it is an error to call `disable_aging` twice without calling
    /// `enable_aging` in between. Similar for `enable_aging`.
    pub fn enable_aging(&self) {
        ksync::with_lock(self.lock_lock(), |mut guard| {
            // Validate a double `enable_aging` is not happening.
            if !*guard.fields().aging_disabled {
                panic!("Mismatched disable/enable pair");
            }
            *guard.as_mut().fields_mut().aging_disabled = false;

            // Notify the threads, allowing them to proceed with any pending actions if they had
            // been waiting.
            self.mru_event.signal();
            self.lru_event.signal();
        });

        #[cfg(debug_assertions)]
        {
            ksync::lock!(let _guard = self.lock_list_lock());
            // SAFETY: `self.debug_compressor` is only modified in `start_debug_compressor` while
            // holding `list_lock`, which we hold here.
            let dc = unsafe { &*self.debug_compressor.get() };
            if let Some(dc) = dc.as_ref() {
                dc.resume();
            }
        }
    }

    /// Register an Event that will be signalled every time aging occurs. This can be used to know
    /// if PeekReclaim might now return items (due to aging having occurred) where it had
    /// previously ceased.
    ///
    /// Only a single Event may be registered at a time and the Event is assumed to live as long as
    /// the PageQueues object. `None` can be passed in to unregister an Event, otherwise it is an
    /// error to attempt to register over the top of an existing event.
    ///
    /// # Safety
    ///
    /// If `event` is `Some(ptr)`, the caller must ensure `ptr` is properly aligned, points to a
    /// valid, initialized `Event`, and remains live and valid for shared access (`&Event`) until
    /// it is unregistered via `set_aging_event(None)` or `self` is dropped.
    pub unsafe fn set_aging_event(&self, event: Option<NonNull<Event>>) {
        ksync::lock!(let mut guard = self.lock_lock());
        let fields = guard.as_mut().fields_mut();
        assert!(event.is_none() || fields.aging_event.is_none());
        // SAFETY: Maintains the safety invariant on `aging_event`: the caller guarantees that if
        // `event` is `Some`, it points to a valid initialized `Event` that remains live while
        // registered.
        *fields.aging_event = event;
    }

    /// Clears any registered one-shot inactive memory signal.
    ///
    /// # Safety-usable invariant
    ///
    /// Unconditionally acquires `self.lock` before returning, synchronizing with any in-flight
    /// inactive-memory signal check and `Event::signal` call. Once this returns, any previously
    /// registered `Event` will no longer be accessed by `self`.
    pub fn clear_inactive_memory_signal(&self) {
        ksync::lock!(let mut guard = self.lock_lock());
        *guard.as_mut().fields_mut().inactive_memory_signal = None;
    }

    /// Configures a one-shot signal fired once the inactive reclaimable page count falls outside
    /// the inclusive range `[lower_bound, upper_bound]`.
    ///
    /// Queue mutations are checked lazily via [`ACTIVE_INACTIVE_ERROR_MARGIN`], so crossings
    /// smaller than that margin may not be observed until enough subsequent queue updates
    /// accumulate, or until aging or [`Self::enable_anonymous_reclaim`] runs. Because the count
    /// is an approximate, non-atomic snapshot across queues (see [`Self::count_inactive_pages`]),
    /// callers must tolerate spurious `false` returns and spurious wakeups from concurrent queue
    /// moves. Overwrites any previously registered signal without error.
    ///
    /// If the current inactive page count is already outside `[lower_bound, upper_bound]`, clears
    /// any previously registered signal and returns `false` without arming `event`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `lower_bound > upper_bound`. In release builds, inverted bounds
    /// clear any previously registered signal and return `false` without arming `event`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `event` is properly aligned, dereferenceable for
    /// `size_of::<Event>()` bytes within a single live allocation, and points to an initialized,
    /// pinned `Event` that stays pinned, live, and valid for shared `&Event` access from any
    /// thread (no `&mut Event` created and no mutation outside `UnsafeCell`) until a call to
    /// [`Self::clear_inactive_memory_signal`] or [`Self::set_inactive_memory_signal`] that happens
    /// after this call returns completes, or `self`'s destructor completes. If this call returns
    /// `false`, `event` is not retained and the obligation ends immediately. Firing the one-shot
    /// signal alone does not release this obligation because `Event::signal(&self)` keeps `&Event`
    /// live until it returns under `self.lock`.
    ///
    /// # Safety-usable invariant
    ///
    /// Unconditionally acquires `self.lock` on every return path (both `true` and `false`),
    /// synchronizing with any in-flight inactive-memory signal check and `Event::signal` call.
    /// Once this returns, any previously registered `Event` will no longer be accessed by `self`
    /// (unless the same `event` was re-armed and `true` is returned). When `false` is returned,
    /// `event` is neither dereferenced nor retained.
    #[must_use]
    pub unsafe fn set_inactive_memory_signal(
        &self,
        lower_bound: usize,
        upper_bound: usize,
        event: NonNull<Event>,
    ) -> bool {
        debug_assert!(lower_bound <= upper_bound);
        ksync::lock!(let mut guard = self.lock_lock());
        let count = self.count_inactive_pages_locked(guard.token());
        if count < lower_bound || count > upper_bound {
            *guard.as_mut().fields_mut().inactive_memory_signal = None;
            return false;
        }
        // Invariant: Maintains `inactive_memory_signal`'s safety invariant; the caller guarantees
        // `event` is aligned, dereferenceable in a single live allocation, and points to an
        // initialized, pinned `Event` that stays pinned, live, and valid for shared `&Event`
        // access from any thread until a happens-after `clear_inactive_memory_signal` or
        // `set_inactive_memory_signal` returns or `self`'s destructor completes.
        *guard.as_mut().fields_mut().inactive_memory_signal =
            Some(InactiveMemorySignal { lower: lower_bound, upper: upper_bound, event });
        true
    }

    /// Debug method to retrieve a reference to any lru thread. Intended for use during tests /
    /// debugging and hence bypasses the lock normally needed to read this member. It is up to the
    /// caller to know if this object is alive or not.
    ///
    /// # Safety
    ///
    /// The caller must ensure this method is not called concurrently with `stop_threads`, and that
    /// any returned `ThreadPtr` is not used after `stop_threads` or `PinnedDrop` is called.
    #[inline]
    pub unsafe fn debug_get_lru_thread(&self) -> Option<ThreadPtr> {
        // SAFETY: By the `lru_thread` field invariant and the caller's guarantee of no concurrent
        // `stop_threads` call, if non-null the pointer references a live kernel `Thread`.
        unsafe { ThreadPtr::from_raw(self.lru_thread.load(Ordering::Relaxed)) }
    }

    /// Debug method to retrieve a reference to any mru thread. Intended for use during tests /
    /// debugging and hence bypasses the lock normally needed to read this member. It is up to the
    /// caller to know if this object is alive or not.
    ///
    /// # Safety
    ///
    /// The caller must ensure this method is not called concurrently with `stop_threads`, and that
    /// any returned `ThreadPtr` is not used after `stop_threads` or `PinnedDrop` is called.
    #[inline]
    pub unsafe fn debug_get_mru_thread(&self) -> Option<ThreadPtr> {
        // SAFETY: By the `mru_thread` field invariant and the caller's guarantee of no concurrent
        // `stop_threads` call, if non-null the pointer references a live kernel `Thread`.
        unsafe { ThreadPtr::from_raw(self.mru_thread.load(Ordering::Relaxed)) }
    }

    /// Internal helper for shutting down any threads created in `start_threads`.
    fn stop_threads(&self) {
        // Cannot wait for threads to complete with the lock held, so update state and then perform
        // any joins outside the lock.
        let (mru, lru) = ksync::with_lock(self.lock_lock(), |_guard| {
            self.shutdown_threads.store(true, Ordering::SeqCst);
            // Swap the thread pointers to null (unlike C++ which only read them) so `stop_threads`
            // is idempotent and `debug_get_*_thread` cannot hand out a joined `Thread`.
            // SAFETY: By the safety invariant on `mru_thread` and `lru_thread`, a non-null pointer
            // swapped out under `self.lock` is a live kernel `Thread` created in `start_threads`
            // that has not yet been joined.
            let mru = unsafe {
                ThreadPtr::from_raw(self.mru_thread.swap(core::ptr::null_mut(), Ordering::Relaxed))
            };
            // SAFETY: Same as `mru` above.
            let lru = unsafe {
                ThreadPtr::from_raw(self.lru_thread.swap(core::ptr::null_mut(), Ordering::Relaxed))
            };
            self.mru_event.signal();
            self.lru_event.signal();
            (mru, lru)
        });

        if let Some(thread) = mru {
            // SAFETY: `thread` was resumed in `start_threads` and is joined at most once after
            // `swap`.
            let status = unsafe { thread.join(InstantMono::INFINITE) };
            assert!(status.is_ok());
        }
        if let Some(thread) = lru {
            // SAFETY: `thread` was resumed in `start_threads` and is joined at most once after
            // `swap`.
            let status = unsafe { thread.join(InstantMono::INFINITE) };
            assert!(status.is_ok());
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------------

#[cfg(ktest)]
#[unittest::suite(name = "page_queues_rust")]
/// PageQueues unit tests.
mod tests {
    use super::{
        ACTIVE_INACTIVE_ERROR_MARGIN, ActiveInactiveCounts, Counts, NUM_ACTIVE_QUEUES,
        NUM_OLDEST_QUEUES, NUM_RECLAIM, PageQueue, PageQueues, ProcessLruMode, ReclaimCounts,
    };
    use crate::arch_rs::InterruptDisableGuard;
    use crate::kernel::event::Event;
    use crate::kernel::percpu::PerCpu;
    use crate::platform_rs::timer::DurationMono;
    use crate::vm::page::{VmPage, VmPageObjectState, VmPagePtr, VmPageUnion};
    use crate::vm::page_state::VmPageState;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use crate::vm_unittests::test_helper::make_uncommitted_pager_vmo;
    use core::mem::DropGuard;
    use core::ptr::NonNull;
    use core::sync::atomic::Ordering;
    use fbl::DoublyLinkedListContainable;
    use page::SIZE as PAGE_SIZE_USIZE;
    use unittest::{
        assert_true, expect_eq, expect_false, expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_types::ZX_TIME_INFINITE;

    const PAGE_SIZE: u64 = PAGE_SIZE_USIZE as u64;

    /// Initializes a synthetic, uncounted `FREE` test page in `OBJECT` state without touching
    /// global per-CPU `vm_page_counts`. Callers must only pass pages not registered via
    /// `add_to_initial_count`, and must not pass the returned page to counted `VmPage::set_state*`
    /// transitions or free it to the PMM.
    fn initialize_test_page(page: &mut VmPage) -> VmPagePtr {
        debug_assert!(!page.get_node().in_container());
        // Pages are constructed in the FREE state.
        debug_assert!(page.is_free());
        // SAFETY: We hold `&mut VmPage`, so `page` is valid, non-null, and exclusively accessed.
        // `state_union` is initialized to the matching `OBJECT` variant immediately below before
        // any code inspects `page.state()`.
        unsafe {
            page.set_state_uncounted(VmPageState::OBJECT);
            *page.state_union.get() =
                VmPageUnion { object: core::mem::ManuallyDrop::new(VmPageObjectState::default()) };
            VmPagePtr::from_raw(core::ptr::from_ref(page).cast_mut()).unwrap()
        }
    }

    /// Tests that `initialize_test_page` leaves global per-CPU `vm_page_counts` unchanged.
    #[test]
    fn pq_initialize_test_page_uncounted() {
        let snapshot = || -> [i64; VmPageState::COUNT] {
            let counts = &PerCpu::get_current().vm_page_counts;
            core::array::from_fn(|i| counts.by_state[i].load())
        };

        let mut test_page = VmPage::default();
        let (before, after) = {
            let _irqd = InterruptDisableGuard::new();
            let before = snapshot();
            let _ptr = initialize_test_page(&mut test_page);
            let after = snapshot();
            (before, after)
        };

        expect_true!(test_page.state() == VmPageState::OBJECT);
        expect_true!(before == after);
    }

    /// Tests adding and removing pages from page queues.
    #[test]
    fn pq_add_remove() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        // Pretend we have an allocated page
        let mut test_page = VmPage::default();
        let test_page_ptr = initialize_test_page(&mut test_page);

        // Need a VMO to claim our pages are in
        let vmo = unwrap_ok!(VmObjectPaged::create(0, 0, PAGE_SIZE));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Put the page in each queue and make sure it shows up
        // SAFETY: `test_page_ptr` is a valid test page and `cow` is valid.
        unsafe { pq.set_wired(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { wired: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in the wired queue.
        unsafe { pq.remove(test_page_ptr) };
        // SAFETY: `test_page_ptr` is an initialized test page in OBJECT state.
        expect_false!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        // SAFETY: `test_page_ptr` is an initialized test page in OBJECT state.
        expect_false!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts::default());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_anonymous(test_page_ptr, &cow, 0, false) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        if pq.reclaim_is_only_pager_backed() {
            expect_true!(pq.queue_counts() == Counts { anonymous: 1, ..Default::default() });
        } else {
            let mut reclaim = [0; NUM_RECLAIM];
            reclaim[0] = 1;
            expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        }

        // SAFETY: `test_page_ptr` is in an anonymous queue.
        unsafe { pq.remove(test_page_ptr) };
        // SAFETY: `test_page_ptr` is an initialized test page in OBJECT state.
        expect_false!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts::default());

        // Need a pager VMO to claim our page is in.
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: `test_page_ptr` is in the reclaim queue.
        unsafe { pq.remove(test_page_ptr) };
        // SAFETY: `test_page_ptr` is an initialized test page in OBJECT state.
        expect_false!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        expect_true!(pq.queue_counts() == Counts::default());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_pager_backed_dirty(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { pager_backed_dirty: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in the pager backed dirty queue.
        unsafe { pq.remove(test_page_ptr) };
        // SAFETY: `test_page_ptr` is an initialized test page in OBJECT state.
        expect_false!(unsafe { pq.debug_page_is_pager_backed_dirty(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts::default());
    }

    /// Tests moving pages between different page queues.
    #[test]
    fn pq_move_queues() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        // Pretend we have an allocated page
        let mut test_page = VmPage::default();
        let test_page_ptr = initialize_test_page(&mut test_page);

        // Need a VMO to claim our pages are in
        let vmo = unwrap_ok!(VmObjectPaged::create(0, 0, PAGE_SIZE));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Move the page between queues.
        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_wired(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { wired: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_anonymous(test_page_ptr, false) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        if pq.reclaim_is_only_pager_backed() {
            expect_true!(pq.queue_counts() == Counts { anonymous: 1, ..Default::default() });
        } else {
            let mut reclaim = [0; NUM_RECLAIM];
            reclaim[0] = 1;
            expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        }
        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.remove(test_page_ptr) };

        // Now try some pager backed queues.
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_pager_backed_dirty(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { pager_backed_dirty: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim_dont_need(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { reclaim_isolate: 1, ..Default::default() });

        // Verify that the DontNeed page is first in line for eviction.
        let backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        expect_true!(backlink.as_ref().is_some_and(|b| b.page == test_page_ptr));

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_wired(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { pq.debug_page_is_reclaim_isolate(test_page_ptr) });
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { wired: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in the wired queue.
        unsafe { pq.remove(test_page_ptr) };
        expect_true!(pq.queue_counts() == Counts::default());
    }

    /// Tests moving a page to the queue it is already in.
    #[test]
    fn pq_move_self_queue() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        // Pretend we have an allocated page
        let mut test_page = VmPage::default();
        let test_page_ptr = initialize_test_page(&mut test_page);

        // Need a VMO to claim our pages are in
        let vmo = unwrap_ok!(VmObjectPaged::create(0, 0, PAGE_SIZE));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Move the page into the queue it is already in.
        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_wired(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { wired: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_wired(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { wired: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in the wired queue.
        unsafe { pq.remove(test_page_ptr) };
        expect_true!(pq.queue_counts() == Counts::default());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_anonymous(test_page_ptr, &cow, 0, false) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        if pq.reclaim_is_only_pager_backed() {
            expect_true!(pq.queue_counts() == Counts { anonymous: 1, ..Default::default() });
        } else {
            let mut reclaim = [0; NUM_RECLAIM];
            reclaim[0] = 1;
            expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        }

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_anonymous(test_page_ptr, false) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_anonymous(test_page_ptr) });
        if pq.reclaim_is_only_pager_backed() {
            expect_true!(pq.queue_counts() == Counts { anonymous: 1, ..Default::default() });
        } else {
            let mut reclaim = [0; NUM_RECLAIM];
            reclaim[0] = 1;
            expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        }

        // SAFETY: `test_page_ptr` is in an anonymous queue.
        unsafe { pq.remove(test_page_ptr) };
        expect_true!(pq.queue_counts() == Counts::default());

        // Now try some pager backed queues.
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(test_page_ptr) }.is_some());
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.remove(test_page_ptr) };
        expect_true!(pq.queue_counts() == Counts::default());

        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_pager_backed_dirty(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { pager_backed_dirty: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_pager_backed_dirty(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(test_page_ptr) });
        expect_true!(pq.queue_counts() == Counts { pager_backed_dirty: 1, ..Default::default() });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.remove(test_page_ptr) };
        expect_true!(pq.queue_counts() == Counts::default());
    }

    /// Tests gradual rotation and aging of reclaim queues.
    #[test]
    fn pq_rotate_queue() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        pq.set_active_ratio_multiplier(0);
        // SAFETY: `start_threads` is only called once on `pq`, and `pq` remains pinned until
        // `PinnedDrop` joins the threads.
        unsafe {
            pq.start_threads(
                DurationMono::from_nanos(0),
                DurationMono::from_nanos(ZX_TIME_INFINITE),
            );
        }

        // Pretend we have a few allocated pages.
        let mut wired_page = VmPage::default();
        let wired_page_ptr = initialize_test_page(&mut wired_page);
        let mut clean_pager_page = VmPage::default();
        let clean_pager_page_ptr = initialize_test_page(&mut clean_pager_page);
        let mut dirty_pager_page = VmPage::default();
        let dirty_pager_page_ptr = initialize_test_page(&mut dirty_pager_page);

        // Need a VMO to claim our pages are in.
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Put the pages in and validate initial state.
        // SAFETY: test pages are valid and not in a queue.
        unsafe {
            pq.set_wired(wired_page_ptr, &cow, 0);
            pq.set_reclaim(clean_pager_page_ptr, &cow, 0);
            pq.set_pager_backed_dirty(dirty_pager_page_ptr, &cow, 0);
        }
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(wired_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(dirty_pager_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(clean_pager_page_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 0);
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 0 }
        );

        // Gradually rotate the queue.
        pq.rotate_reclaim_queues();
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(wired_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(dirty_pager_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(clean_pager_page_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 1);
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[1] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 0 }
        );

        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[2] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 1 }
        );

        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[3] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 1 }
        );

        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[4] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );

        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[5] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );

        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[6] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );

        pq.rotate_reclaim_queues();
        // Further rotations might cause the page to be visible in the same queue, or the isolate,
        // depending on whether the lru processing already ran in preparation of the next aging
        // event.
        let mut counts_last = Counts { pager_backed_dirty: 1, wired: 1, ..Default::default() };
        counts_last.reclaim[NUM_RECLAIM - 1] = 1;
        let counts_isolate =
            Counts { reclaim_isolate: 1, pager_backed_dirty: 1, wired: 1, ..Default::default() };
        let counts = pq.queue_counts();
        expect_true!(counts == counts_last || counts == counts_isolate);

        // Further rotations should not move the page.
        pq.rotate_reclaim_queues();
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(wired_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(dirty_pager_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(clean_pager_page_ptr) });
        let counts = pq.queue_counts();
        expect_true!(counts == counts_isolate);
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 1 }
        );

        // Moving the page should bring it back to the first queue.
        // SAFETY: `clean_pager_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim(clean_pager_page_ptr) };
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_wired(wired_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_pager_backed_dirty(dirty_pager_page_ptr) });
        // SAFETY: test pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(clean_pager_page_ptr) }.is_some());
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 0 }
        );

        // Just double check two rotations.
        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[1] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 0 }
        );
        pq.rotate_reclaim_queues();
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[2] = 1;
        expect_true!(
            pq.queue_counts()
                == Counts { reclaim, pager_backed_dirty: 1, wired: 1, ..Default::default() }
        );
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 1 }
        );

        // SAFETY: pages are in page queues.
        unsafe {
            pq.remove(wired_page_ptr);
            pq.remove(clean_pager_page_ptr);
            pq.remove(dirty_pager_page_ptr);
        }
    }

    /// Tests moving pages to the don't need queue and access reactivation.
    #[test]
    fn pq_toggle_dont_need_queue() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        pq.set_active_ratio_multiplier(0);
        // SAFETY: `start_threads` is only called once on `pq`, and `pq` remains pinned until
        // `PinnedDrop` joins the threads.
        unsafe {
            pq.start_threads(
                DurationMono::from_nanos(0),
                DurationMono::from_nanos(ZX_TIME_INFINITE),
            );
        }

        // Pretend we have a couple of allocated pager-backed pages.
        let mut page1 = VmPage::default();
        let page1_ptr = initialize_test_page(&mut page1);
        let mut page2 = VmPage::default();
        let page2_ptr = initialize_test_page(&mut page2);

        // Need a VMO to claim our pager backed pages are in.
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Put the pages in and validate initial state.
        // SAFETY: `page1_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(page1_ptr, &cow, 0) };
        // SAFETY: `page1_ptr` is attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(page1_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 0);
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 0 }
        );
        // SAFETY: `page2_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(page2_ptr, &cow, 0) };
        // SAFETY: `page2_ptr` is attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(page2_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 0);
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 2;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 2, inactive: 0 }
        );

        // Move the pages to the DontNeed queue.
        // SAFETY: pages are in a page queue.
        unsafe {
            pq.move_to_reclaim_dont_need(page1_ptr);
            pq.move_to_reclaim_dont_need(page2_ptr);
        }
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page1_ptr) });
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page2_ptr) });
        expect_true!(pq.queue_counts() == Counts { reclaim_isolate: 2, ..Default::default() });
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 2 }
        );

        // Rotate the queues. This should also process the DontNeed queue.
        pq.rotate_reclaim_queues();
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page1_ptr) });
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page2_ptr) });
        expect_true!(pq.queue_counts() == Counts { reclaim_isolate: 2, ..Default::default() });
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 2 }
        );

        // Simulate access for one of the pages. Then rotate the queues again. This should move the
        // accessed page1 out of the DontNeed queue to MRU+1 (as we've rotated the queues after
        // access). SAFETY: pages are in a paqe queue
        unsafe {
            pq.mark_accessed(page1_ptr);
        }
        pq.rotate_reclaim_queues();
        // SAFETY: pages are attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(page1_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 1);
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page2_ptr) });
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[1] = 1;
        expect_true!(
            pq.queue_counts() == Counts { reclaim, reclaim_isolate: 1, ..Default::default() }
        );
        // Two active queues by default, so page1 is still considered active.
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 1 }
        );

        // Rotate the queues again. The page accessed above should move to the next pager-backed
        // queue.
        pq.rotate_reclaim_queues();
        // SAFETY: pages are attached to a VM object.
        let queue = unsafe { pq.debug_page_is_reclaim(page1_ptr) };
        expect_true!(queue.is_some());
        expect_eq!(queue.unwrap(), 2);
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(page2_ptr) });
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[2] = 1;
        expect_true!(
            pq.queue_counts() == Counts { reclaim, reclaim_isolate: 1, ..Default::default() }
        );
        // page1 has now moved on past the two active queues, so it now counts as inactive.
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 2 }
        );

        // SAFETY: pages are in page queues.
        unsafe {
            pq.remove(page1_ptr);
            pq.remove(page2_ptr);
        }
    }

    /// Tests FIFO ordering of pages aged in the same generation.
    #[test]
    fn pq_single_queue_fifo_order() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        let mut old_page = VmPage::default();
        let old_page_ptr = initialize_test_page(&mut old_page);
        let mut new_page = VmPage::default();
        let new_page_ptr = initialize_test_page(&mut new_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: pages are valid and not in a queue.
        unsafe {
            pq.set_reclaim(old_page_ptr, &cow, 0);
            pq.set_reclaim(new_page_ptr, &cow, 1);
        }

        // SAFETY: pages are attached to a VM object.
        let (queue_a, queue_b) = unsafe {
            (pq.debug_page_is_reclaim(old_page_ptr), pq.debug_page_is_reclaim(new_page_ptr))
        };
        expect_true!(queue_a.is_some());
        expect_true!(queue_b.is_some());
        // Verify they are in the same queue (same generation).
        expect_eq!(queue_a.unwrap(), queue_b.unwrap());

        // Age pages until they reach the LRU queue.
        for _ in 0..NUM_RECLAIM - 1 {
            pq.rotate_reclaim_queues();
        }

        // Peek the isolate list using the public peek_isolate method.
        // We expect pages to be processed in age order (oldest first, i.e., old_page before
        // new_page). Since they are added to the tail of the isolate list, the oldest page
        // (old_page) should be at the head of the isolate list.
        let backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(backlink.is_some());
        expect_eq!(backlink.as_ref().unwrap().page.as_raw(), old_page_ptr.as_raw());

        // SAFETY: `old_page_ptr` is in a page queue.
        unsafe { pq.remove(old_page_ptr) };
        let next_backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(next_backlink.is_some());
        expect_eq!(next_backlink.as_ref().unwrap().page.as_raw(), new_page_ptr.as_raw());

        // SAFETY: `new_page_ptr` is in a page queue.
        unsafe { pq.remove(new_page_ptr) };
    }

    /// Tests FIFO ordering of pages aged across multiple generations.
    #[test]
    fn pq_multiple_queues_fifo_order() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        pq.set_active_ratio_multiplier(0);
        // SAFETY: `start_threads` is only called once on `pq`, and `pq` remains pinned until
        // `PinnedDrop` joins the threads.
        unsafe {
            pq.start_threads(
                DurationMono::from_nanos(0),
                DurationMono::from_nanos(ZX_TIME_INFINITE),
            );
        }

        let mut old_page = VmPage::default();
        let old_page_ptr = initialize_test_page(&mut old_page);
        let mut new_page = VmPage::default();
        let new_page_ptr = initialize_test_page(&mut new_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Set up old_page and rotate once to push it to the next queue.
        // SAFETY: `old_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(old_page_ptr, &cow, 0) };
        // SAFETY: `old_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(old_page_ptr) }.is_some());
        pq.rotate_reclaim_queues();

        // Set up new_page.
        // SAFETY: `new_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(new_page_ptr, &cow, 1) };
        // SAFETY: `new_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(new_page_ptr) }.is_some());

        // Rotate queues until both pages reach the isolate queue. Since new_page is one
        // generation behind old_page, waiting for new_page ensures old_page is already there.
        let mut rotations = 0;
        // SAFETY: `new_page_ptr` is attached to a VM object.
        while unsafe { !pq.debug_page_is_reclaim_isolate(new_page_ptr) } && rotations < 20 {
            pq.rotate_reclaim_queues();
            rotations += 1;
        }
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(old_page_ptr) });
        // SAFETY: pages are attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(new_page_ptr) });

        // Peek the isolate queue. Since old_page was aged first (older bucket), it should
        // be peeked first (FIFO ordering at the bucket level).
        let backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(backlink.is_some());
        expect_eq!(backlink.as_ref().unwrap().page.as_raw(), old_page_ptr.as_raw());

        // Remove old_page to verify that the next page peeked is new_page.
        // SAFETY: `old_page_ptr` is in a page queue.
        unsafe { pq.remove(old_page_ptr) };
        let next_backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(next_backlink.is_some());
        expect_eq!(next_backlink.as_ref().unwrap().page.as_raw(), new_page_ptr.as_raw());

        // SAFETY: `new_page_ptr` is in a page queue.
        unsafe { pq.remove(new_page_ptr) };
    }

    /// Tests FIFO ordering of pages marked don't need in the isolate queue.
    #[test]
    fn pq_isolate_dont_need_fifo_order() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        let mut old_page = VmPage::default();
        let old_page_ptr = initialize_test_page(&mut old_page);
        let mut new_page = VmPage::default();
        let new_page_ptr = initialize_test_page(&mut new_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Set up both pages and mark them "Don't Need".
        // old_page is marked first, then new_page. Use different offsets to represent distinct
        // pages. SAFETY: `old_page_ptr` is valid and not in a queue.
        unsafe {
            pq.set_reclaim(old_page_ptr, &cow, 0);
            pq.move_to_reclaim_dont_need(old_page_ptr);
        }
        // SAFETY: `old_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(old_page_ptr) });

        // SAFETY: `new_page_ptr` is valid and not in a queue.
        unsafe {
            pq.set_reclaim(new_page_ptr, &cow, 1);
            pq.move_to_reclaim_dont_need(new_page_ptr);
        }
        // SAFETY: `new_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(new_page_ptr) });

        // Peek the isolate queue. It should return old_page first (FIFO for Don't Need).
        let backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(backlink.is_some());
        expect_eq!(backlink.as_ref().unwrap().page.as_raw(), old_page_ptr.as_raw());

        // Remove old_page to verify that the next page peeked is new_page.
        // SAFETY: `old_page_ptr` is in a page queue.
        unsafe { pq.remove(old_page_ptr) };
        let next_backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(next_backlink.is_some());
        expect_eq!(next_backlink.as_ref().unwrap().page.as_raw(), new_page_ptr.as_raw());

        // SAFETY: `new_page_ptr` is in a page queue.
        unsafe { pq.remove(new_page_ptr) };
    }

    /// Tests eviction priority of don't need pages over standard aged pages.
    #[test]
    fn pq_isolate_queues_priority() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        pq.set_active_ratio_multiplier(0);
        // SAFETY: `start_threads` is only called once on `pq`, and `pq` remains pinned until
        // `PinnedDrop` joins the threads.
        unsafe {
            pq.start_threads(
                DurationMono::from_nanos(0),
                DurationMono::from_nanos(ZX_TIME_INFINITE),
            );
        }

        let mut aged_page = VmPage::default();
        let aged_page_ptr = initialize_test_page(&mut aged_page);
        let mut dont_need_page = VmPage::default();
        let dont_need_page_ptr = initialize_test_page(&mut dont_need_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Set up the first page and rotate queues until it reaches the isolate queue.
        // Aged pages are placed in the standard isolate queue (isolate_queues[1]).
        // SAFETY: `aged_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(aged_page_ptr, &cow, 0) };
        // SAFETY: `aged_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim(aged_page_ptr) }.is_some());

        let mut rotations = 0;
        // SAFETY: `aged_page_ptr` is attached to a VM object.
        while unsafe { !pq.debug_page_is_reclaim_isolate(aged_page_ptr) } && rotations < 20 {
            pq.rotate_reclaim_queues();
            rotations += 1;
        }
        // SAFETY: `aged_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(aged_page_ptr) });

        // Set up the second page and mark it "Don't Need".
        // "Don't Need" pages are placed in the high-priority isolate queue (isolate_queues[0]).
        // SAFETY: `dont_need_page_ptr` is valid and not in a queue.
        unsafe {
            pq.set_reclaim(dont_need_page_ptr, &cow, 0);
            pq.move_to_reclaim_dont_need(dont_need_page_ptr);
        }
        // SAFETY: `dont_need_page_ptr` is attached to a VM object.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(dont_need_page_ptr) });

        // Peek the isolate queue. peek_isolate checks the high-priority queue (index 0)
        // before the standard queue (index 1). Thus, the "Don't Need" page is returned first,
        // verifying it is prioritized for eviction over the aged page.
        let backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(backlink.is_some());
        expect_eq!(backlink.as_ref().unwrap().page.as_raw(), dont_need_page_ptr.as_raw());

        // Remove the high-priority "Don't Need" page to verify that the next page
        // peeked from the isolate queue is the standard aged page.
        // SAFETY: `dont_need_page_ptr` is in a page queue.
        unsafe { pq.remove(dont_need_page_ptr) };
        let next_backlink = pq.peek_isolate(NUM_RECLAIM - 1);
        assert_true!(next_backlink.is_some());
        expect_eq!(next_backlink.as_ref().unwrap().page.as_raw(), aged_page_ptr.as_raw());

        // SAFETY: `aged_page_ptr` is in a page queue.
        unsafe { pq.remove(aged_page_ptr) };
    }

    /// Tests whether a page is considered reclaimable in different queues.
    #[test]
    fn pq_is_page_reclaimable() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        let mut test_page = VmPage::default();
        let test_page_ptr = initialize_test_page(&mut test_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Only pages in the isolate queue should be considered reclaimable.
        // SAFETY: `test_page_ptr` is valid and not in a queue.
        unsafe { pq.set_reclaim(test_page_ptr, &cow, 0) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { PageQueues::is_page_reclaimable(test_page_ptr) });

        // Moving the page to the "Don't Need" queue should move to isolate.
        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim_dont_need(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_true!(unsafe { PageQueues::is_page_reclaimable(test_page_ptr) });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.move_to_reclaim(test_page_ptr) };
        // SAFETY: `test_page_ptr` is attached to a VM object.
        expect_false!(unsafe { PageQueues::is_page_reclaimable(test_page_ptr) });

        // SAFETY: `test_page_ptr` is in a page queue.
        unsafe { pq.remove(test_page_ptr) };
    }

    /// Tests anonymous and zero-fork debug queries across all anonymous/zero-fork reclaim modes.
    #[test]
    fn pq_anonymous_zero_fork_debug_queries() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        let mut anon_page = VmPage::default();
        let anon_page_ptr = initialize_test_page(&mut anon_page);
        let mut zero_fork_page = VmPage::default();
        let zero_fork_page_ptr = initialize_test_page(&mut zero_fork_page);

        let vmo = unwrap_ok!(VmObjectPaged::create(0, 0, PAGE_SIZE));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Mode 1: (reclaim_anonymous=false, reclaim_zero_forks=false).
        expect_true!(pq.reclaim_is_only_pager_backed());
        expect_false!(pq.zero_fork_is_reclaimable());

        // SAFETY: Both test pages are initialized in `OBJECT` state, owned by this test, not in
        // any queue, and `cow` remains live for the duration of the test.
        unsafe {
            pq.set_anonymous(anon_page_ptr, &cow, 0, false);
            pq.set_anonymous_zero_fork(zero_fork_page_ptr, &cow, 0);
        }
        // SAFETY: Both test pages are in `OBJECT` state, assigned to `pq`, and `cow` is live.
        unsafe {
            expect_true!(pq.debug_page_is_anonymous(anon_page_ptr));
            expect_false!(pq.debug_page_is_anonymous_zero_fork(anon_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(anon_page_ptr));

            expect_false!(pq.debug_page_is_anonymous(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_anonymous_zero_fork(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(zero_fork_page_ptr));
        }
        expect_true!(
            pq.queue_counts()
                == Counts { anonymous: 1, anonymous_zero_fork: 1, ..Default::default() }
        );

        // Mode 2: (reclaim_anonymous=true, reclaim_zero_forks=false).
        // `anon_page` migrates to `RECLAIM_*`, while `zero_fork_page` stays in
        // `ANONYMOUS_ZERO_FORK`.
        pq.enable_anonymous_reclaim(false);
        expect_false!(pq.reclaim_is_only_pager_backed());
        expect_false!(pq.zero_fork_is_reclaimable());

        // SAFETY: Both test pages are in `OBJECT` state, assigned to `pq`, and `cow` is live.
        unsafe {
            expect_true!(pq.debug_page_is_anonymous(anon_page_ptr));
            expect_false!(pq.debug_page_is_anonymous_zero_fork(anon_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(anon_page_ptr));

            expect_false!(pq.debug_page_is_anonymous(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_anonymous_zero_fork(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(zero_fork_page_ptr));
        }
        let mut reclaim = [0; NUM_RECLAIM];
        reclaim[0] = 1;
        expect_true!(
            pq.queue_counts() == Counts { reclaim, anonymous_zero_fork: 1, ..Default::default() }
        );

        // Moving a page from anonymous (`RECLAIM_*`) to anonymous zero-fork under (true, false)
        // must move it into `ANONYMOUS_ZERO_FORK` and report it accordingly.
        // SAFETY: `zero_fork_page_ptr` is in `OBJECT` state, assigned to `pq`, and `cow` is live.
        unsafe {
            pq.move_to_anonymous(zero_fork_page_ptr, false);
            expect_true!(pq.debug_page_is_anonymous(zero_fork_page_ptr));
            expect_false!(pq.debug_page_is_anonymous_zero_fork(zero_fork_page_ptr));

            pq.move_anonymous_to_anonymous_zero_fork(zero_fork_page_ptr);
            expect_false!(pq.debug_page_is_anonymous(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_anonymous_zero_fork(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(zero_fork_page_ptr));
        }

        // Mode 3: (reclaim_anonymous=true, reclaim_zero_forks=true).
        // Both pages now reside in `RECLAIM_*`.
        pq.enable_anonymous_reclaim(true);
        expect_false!(pq.reclaim_is_only_pager_backed());
        expect_true!(pq.zero_fork_is_reclaimable());

        // SAFETY: Both test pages are in `OBJECT` state, assigned to `pq`, and `cow` is live.
        unsafe {
            expect_true!(pq.debug_page_is_reclaim(anon_page_ptr).is_some());
            expect_true!(pq.debug_page_is_reclaim(zero_fork_page_ptr).is_some());
            expect_true!(pq.debug_page_is_anonymous_zero_fork(zero_fork_page_ptr));
            expect_true!(pq.debug_page_is_any_anonymous(zero_fork_page_ptr));
        }
        reclaim[0] = 2;
        expect_true!(pq.queue_counts() == Counts { reclaim, ..Default::default() });

        // SAFETY: Both test pages are assigned to `pq`.
        unsafe {
            pq.remove(anon_page_ptr);
            pq.remove(zero_fork_page_ptr);
        }
        expect_true!(pq.queue_counts() == Counts::default());
    }

    /// Tests that `get_reclaim_queue_counts` buckets reclaim queues and high-priority pages.
    #[test]
    fn page_queues_reclaim_queue_counts() {
        pin_init::stack_pin_init!(let page_queues = PageQueues::init());
        expect_true!(page_queues.get_reclaim_queue_counts() == ReclaimCounts::default());

        let mut oldest_page = VmPage::default();
        let oldest_page_pointer = initialize_test_page(&mut oldest_page);
        let mut middle_page = VmPage::default();
        let middle_page_pointer = initialize_test_page(&mut middle_page);
        let mut newest_page = VmPage::default();
        let newest_page_pointer = initialize_test_page(&mut newest_page);
        let mut isolate_page = VmPage::default();
        let isolate_page_pointer = initialize_test_page(&mut isolate_page);
        let mut high_priority_page = VmPage::default();
        let high_priority_page_pointer = initialize_test_page(&mut high_priority_page);

        let pager_vmo = unwrap_ok!(make_uncommitted_pager_vmo(5, false, false));
        let cow_pages = unwrap_some!(pager_vmo.debug_get_cow_pages());

        // Insert `oldest_page` and rotate it to the oldest reclaim bucket, inserting
        // `middle_page` along the way so it lands in a non-active, non-oldest middle queue.
        // SAFETY: `oldest_page_pointer` is in `OBJECT` state, not yet in a queue, and `cow_pages`
        // is live.
        unsafe { page_queues.set_reclaim(oldest_page_pointer, &cow_pages, 0) };
        expect_true!(
            page_queues.get_reclaim_queue_counts()
                == ReclaimCounts { total: 1, newest: 1, oldest: 0, high_priority: 0 }
        );

        let rotations_before_middle = NUM_RECLAIM - NUM_OLDEST_QUEUES - NUM_ACTIVE_QUEUES;
        for _ in 0..rotations_before_middle {
            page_queues.rotate_reclaim_queues();
        }
        // SAFETY: `middle_page_pointer` is in `OBJECT` state, not yet in a queue, and `cow_pages`
        // is live.
        unsafe { page_queues.set_reclaim(middle_page_pointer, &cow_pages, PAGE_SIZE) };
        for _ in 0..NUM_ACTIVE_QUEUES {
            page_queues.rotate_reclaim_queues();
        }

        // Populate the newest reclaim queue, the isolate queue, and the high-priority queue.
        // SAFETY: All three test pages are in `OBJECT` state, not yet in a queue, and `cow_pages`
        // is live.
        unsafe {
            page_queues.set_reclaim(newest_page_pointer, &cow_pages, 2 * PAGE_SIZE);
            page_queues.set_reclaim(isolate_page_pointer, &cow_pages, 3 * PAGE_SIZE);
            page_queues.set_high_priority(high_priority_page_pointer, &cow_pages, 4 * PAGE_SIZE);
        }
        // SAFETY: `isolate_page_pointer` is in `OBJECT` state and assigned to `page_queues`.
        unsafe { page_queues.move_to_reclaim_dont_need(isolate_page_pointer) };

        // `oldest_page` (oldest reclaim) and `isolate_page` (isolate) count toward `oldest`;
        // `newest_page` counts toward `newest`; `middle_page` counts toward `total` only;
        // `high_priority_page` is tracked separately in `high_priority` and excluded from `total`.
        expect_true!(
            page_queues.get_reclaim_queue_counts()
                == ReclaimCounts { total: 4, newest: 1, oldest: 2, high_priority: 1 }
        );

        // Moving `newest_page` to high priority shifts it out of `total`/`newest` and into
        // `high_priority`.
        // SAFETY: `newest_page_pointer` is in `OBJECT` state and assigned to `page_queues`.
        unsafe { page_queues.move_to_high_priority(newest_page_pointer) };
        expect_true!(
            page_queues.get_reclaim_queue_counts()
                == ReclaimCounts { total: 3, newest: 0, oldest: 2, high_priority: 2 }
        );

        // SAFETY: All five test pages are assigned to `page_queues`.
        unsafe {
            page_queues.remove(oldest_page_pointer);
            page_queues.remove(middle_page_pointer);
            page_queues.remove(newest_page_pointer);
            page_queues.remove(isolate_page_pointer);
            page_queues.remove(high_priority_page_pointer);
        }
        expect_true!(page_queues.get_reclaim_queue_counts() == ReclaimCounts::default());
    }

    /// Tests that `synchronize_with_aging` does not advance `mru_gen` while aging is disabled.
    #[test]
    fn pq_synchronize_with_aging_disabled() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        // Drain `lru_gen` down to `NUM_ACTIVE_QUEUES` behind `mru_gen` so `synchronize_with_aging`
        // cannot exit early via `can_increment_lru_gen_locked`. `PageQueues::init` initializes
        // `last_age_time` to `ZX_TIME_INFINITE_PAST`, so timeout aging is immediately pending and
        // `scanner::needs_accessed_scan` is false without triggering an accessed scan.
        let mru_before = pq.mru_gen.load(Ordering::Relaxed);
        pq.process_lru_queue(mru_before - NUM_ACTIVE_QUEUES as u64, None);
        assert_true!(pq.lru_gen.load(Ordering::Relaxed) == mru_before - NUM_ACTIVE_QUEUES as u64);

        pq.disable_aging();
        pq.synchronize_with_aging();
        expect_eq!(pq.mru_gen.load(Ordering::Relaxed), mru_before);
        expect_true!(pq.peek_isolate(NUM_ACTIVE_QUEUES).is_none());
        expect_eq!(pq.mru_gen.load(Ordering::Relaxed), mru_before);

        // Once re-enabled, the same pending timeout advances `mru_gen` by one generation.
        pq.enable_aging();
        pq.synchronize_with_aging();
        expect_eq!(pq.mru_gen.load(Ordering::Relaxed), mru_before + 1);
    }

    /// Tests that [`ProcessLruMode::Peek`] returns the oldest isolated page.
    #[test]
    fn pq_process_lru_queue_peek() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());

        let mut old_page = VmPage::default();
        let old_page_ptr = initialize_test_page(&mut old_page);
        let mut new_page = VmPage::default();
        let new_page_ptr = initialize_test_page(&mut new_page);

        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: Both pages are in the `OBJECT` state and not in a page queue. `cow` outlives
        // `_cleanup`, which removes them from `pq`.
        unsafe {
            pq.set_reclaim(old_page_ptr, &cow, 0);
            pq.set_reclaim(new_page_ptr, &cow, 1);
        }
        let _cleanup = DropGuard::new((), |()| {
            // SAFETY: Both pages are in `pq` and `cow` is live.
            unsafe {
                pq.remove(old_page_ptr);
                pq.remove(new_page_ptr);
            }
        });
        // Age the pages into the LRU queue.
        for _ in 0..NUM_RECLAIM - 1 {
            pq.rotate_reclaim_queues();
        }
        // SAFETY: `old_page_ptr` is in `pq` and `cow` is live.
        expect_false!(unsafe { pq.debug_page_is_reclaim_isolate(old_page_ptr) });

        let target = pq.lru_gen.load(Ordering::Relaxed) + 1;
        let isolated = pq.process_lru_queue_impl(target, Some(16), ProcessLruMode::Peek);

        let backlink = unwrap_some!(isolated);
        expect_eq!(backlink.page.as_raw(), old_page_ptr.as_raw());
        // SAFETY: `old_page_ptr` is in `pq` and `cow` is live.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(old_page_ptr) });
        // SAFETY: `new_page_ptr` is in `pq` and `cow` is live.
        expect_true!(unsafe { pq.debug_page_is_reclaim_isolate(new_page_ptr) });
    }

    /// Tests `set_inactive_memory_signal` validation, aging trigger, overwrite, and disarming.
    #[test]
    fn page_queues_inactive_memory_signal_bounds_and_aging() {
        assert_true!(NUM_ACTIVE_QUEUES >= 2);
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let event = event.into_ref();
        pin_init::stack_pin_init!(let event2 = Event::init_unsignaled());
        let event2 = event2.into_ref();
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        let event_ptr = NonNull::from(&*event);
        let event2_ptr = NonNull::from(&*event2);

        let mut page1 = VmPage::default();
        let page1_ptr = initialize_test_page(&mut page1);
        let mut page2 = VmPage::default();
        let page2_ptr = initialize_test_page(&mut page2);
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Initially 0 inactive pages: out-of-range fails, exact [0, 0] succeeds.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_false!(unsafe { pq.set_inactive_memory_signal(1, 5, event_ptr) });
        expect_false!(event.is_signaled());
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(0, 0, event_ptr) });
        expect_false!(event.is_signaled());
        // SAFETY: `page1_ptr` is an `OBJECT`-state test page not in a queue, and `cow` stays live
        // until `pq.remove` (no background threads or debug compressor; `LruAction::None`).
        unsafe { pq.set_reclaim(page1_ptr, &cow, 0) };

        // Still active (not inactive), so rotating once leaves inactive == 0.
        pq.rotate_reclaim_queues();
        expect_eq!(pq.count_inactive_pages(), 0);
        expect_false!(event.is_signaled());

        // Rotating out of active queues pushes inactive to 1 > 0 and fires the one-shot event.
        for _ in 1..NUM_ACTIVE_QUEUES {
            pq.rotate_reclaim_queues();
        }
        expect_eq!(pq.count_inactive_pages(), 1);
        expect_true!(event.is_signaled());
        expect_ok!(event.unsignal());

        // One-shot: subsequent rotations do not re-signal without re-arming.
        pq.rotate_reclaim_queues();
        expect_false!(event.is_signaled());

        // Boundary checks.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_false!(unsafe { pq.set_inactive_memory_signal(0, 0, event_ptr) });
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_false!(unsafe { pq.set_inactive_memory_signal(2, 5, event_ptr) });

        // Overwriting `[1, 1]` with `[0, 2]` replaces the bounds so growing to 2 stays quiet.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(1, 1, event_ptr) });
        // SAFETY: `event2_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(0, 2, event2_ptr) });
        // SAFETY: `page2_ptr` is an `OBJECT`-state test page not in a queue, and `cow` stays live
        // until `pq.remove`.
        unsafe { pq.set_reclaim(page2_ptr, &cow, PAGE_SIZE) };
        for _ in 0..NUM_ACTIVE_QUEUES {
            pq.rotate_reclaim_queues();
        }
        expect_eq!(pq.count_inactive_pages(), 2);
        expect_false!(event.is_signaled());
        expect_false!(event2.is_signaled());

        // Overwriting with a replacement event fires only the replacement when exiting `[2, 2]`.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(2, 2, event_ptr) });
        // SAFETY: `event2_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(2, 2, event2_ptr) });
        // SAFETY: `page2_ptr` is in `pq` and `cow` stays live until `pq.remove`.
        unsafe { pq.mark_accessed(page2_ptr) };
        // One rotation leaves `page2` active (`NUM_ACTIVE_QUEUES >= 2`) and triggers the check.
        pq.rotate_reclaim_queues();
        expect_eq!(pq.count_inactive_pages(), 1);
        expect_false!(event.is_signaled());
        expect_true!(event2.is_signaled());
        expect_ok!(event2.unsignal());

        // Disarming suppresses signaling when `page2` ages back out and inactive grows to 2.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(1, 1, event_ptr) });
        pq.clear_inactive_memory_signal();
        for _ in 1..NUM_ACTIVE_QUEUES {
            pq.rotate_reclaim_queues();
        }
        expect_eq!(pq.count_inactive_pages(), 2);
        expect_false!(event.is_signaled());
        expect_false!(event2.is_signaled());

        // SAFETY: `page1_ptr` is in `pq` and `cow` is live.
        unsafe { pq.remove(page1_ptr) };
        // SAFETY: `page2_ptr` is in `pq` and `cow` is live.
        unsafe { pq.remove(page2_ptr) };
    }

    /// Tests batched inactive memory signaling across updates, access marks, and failed re-arms.
    #[test]
    fn page_queues_inactive_memory_signal_batched() {
        assert_true!(ACTIVE_INACTIVE_ERROR_MARGIN > 4);
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let event = event.into_ref();
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        let event_ptr = NonNull::from(&*event);

        let mut page1 = VmPage::default();
        let page1_ptr = initialize_test_page(&mut page1);
        let mut churn = VmPage::default();
        let churn_ptr = initialize_test_page(&mut churn);
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(2, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        let flush_skips = |pq: &PageQueues| {
            for _ in 0..ACTIVE_INACTIVE_ERROR_MARGIN {
                // SAFETY: `churn_ptr` is an `OBJECT`-state test page not in a queue at loop entry,
                // and `cow` stays live until the `remove` below.
                unsafe { pq.set_reclaim(churn_ptr, &cow, PAGE_SIZE) };
                // SAFETY: `churn_ptr` was just assigned to `pq` and `cow` is live; removing it
                // restores the not-in-a-queue state for the next iteration.
                unsafe { pq.remove(churn_ptr) };
            }
        };

        // Configure a nonzero multiplier so step 2's active `page1` sets `active_ratio_triggered`,
        // letting step 3 verify `inactive_memory_signal` runs despite that early return.
        pq.set_active_ratio_multiplier(10);

        // SAFETY: `page1_ptr` is an `OBJECT`-state test page not in a queue, and `cow` stays live
        // until `pq.remove`.
        unsafe { pq.set_reclaim(page1_ptr, &cow, 0) };
        // SAFETY: `page1_ptr` was just assigned to `pq` and `cow` is live.
        unsafe { pq.move_to_reclaim_dont_need(page1_ptr) };
        expect_eq!(pq.count_inactive_pages(), 1);

        // 1. Staying within bounds does not signal even after flushing skips.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(1, 1, event_ptr) });
        flush_skips(&pq);
        expect_false!(event.is_signaled());

        // 2. Dropping below lower via `mark_accessed` (isolate -> active) stays deferred until
        //    the skip bucket crosses, then signals after flush.
        // SAFETY: `page1_ptr` is in `pq` and `cow` is live.
        unsafe { pq.mark_accessed(page1_ptr) };
        expect_eq!(pq.count_inactive_pages(), 0);
        expect_false!(event.is_signaled());
        flush_skips(&pq);
        expect_true!(event.is_signaled());
        expect_ok!(event.unsignal());

        // One-shot: further churn does not re-signal.
        flush_skips(&pq);
        expect_false!(event.is_signaled());

        // 3. Rising above upper via `move_to_reclaim_dont_need` signals after flush (with
        //    `active_ratio_triggered` already set by the active `page1` above).
        {
            ksync::lock!(let guard = pq.lock_lock());
            expect_true!(*guard.active_ratio_triggered());
        }
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(0, 0, event_ptr) });
        // SAFETY: `page1_ptr` is in `pq` and `cow` is live.
        unsafe { pq.move_to_reclaim_dont_need(page1_ptr) };
        expect_eq!(pq.count_inactive_pages(), 1);
        expect_false!(event.is_signaled());
        flush_skips(&pq);
        expect_true!(event.is_signaled());
        expect_ok!(event.unsignal());

        // 4. A failed `set_inactive_memory_signal` clears any previously armed signal.
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(1, 1, event_ptr) });
        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_false!(unsafe { pq.set_inactive_memory_signal(2, 2, event_ptr) });
        // SAFETY: `page1_ptr` is in `pq` and `cow` is live.
        unsafe { pq.remove(page1_ptr) };
        expect_eq!(pq.count_inactive_pages(), 0);
        flush_skips(&pq);
        expect_false!(event.is_signaled());

        pq.clear_inactive_memory_signal();
    }

    /// Tests that `enable_anonymous_reclaim` checks an armed inactive memory signal immediately.
    #[test]
    fn page_queues_inactive_memory_signal_enable_anonymous_reclaim() {
        assert_true!(ACTIVE_INACTIVE_ERROR_MARGIN > 2);
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let event = event.into_ref();
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        let event_ptr = NonNull::from(&*event);

        let mut page1 = VmPage::default();
        let page1_ptr = initialize_test_page(&mut page1);
        let vmo = unwrap_ok!(make_uncommitted_pager_vmo(1, false, false));
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // SAFETY: `event_ptr` comes from a shared pinned `&Event` that stays live and shared-only
        // until `pq`'s destructor completes.
        expect_true!(unsafe { pq.set_inactive_memory_signal(0, 0, event_ptr) });
        // SAFETY: `page1_ptr` is an `OBJECT`-state test page not in a queue, and `cow` stays live
        // until `pq.remove`.
        unsafe { pq.set_reclaim(page1_ptr, &cow, 0) };
        // SAFETY: `page1_ptr` was just assigned to `pq` and `cow` is live.
        unsafe { pq.move_to_reclaim_dont_need(page1_ptr) };
        expect_eq!(pq.count_inactive_pages(), 1);
        // Only 2 skips elapsed, so the signal remains deferred until `enable_anonymous_reclaim`.
        expect_false!(event.is_signaled());

        pq.enable_anonymous_reclaim(false);
        expect_true!(event.is_signaled());

        // SAFETY: `page1_ptr` is in `pq` and `cow` is live.
        unsafe { pq.remove(page1_ptr) };
        pq.clear_inactive_memory_signal();
    }

    /// Tests wrapping addition and zero clamping for transiently negative queue counts.
    #[test]
    fn page_queues_count_inactive_pages_wrapping_and_clamp() {
        assert_true!(NUM_ACTIVE_QUEUES >= 2);
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        let isolate = PageQueue::RECLAIM_ISOLATE.0 as usize;
        // At init, `lru_gen == 0` and `mru_gen == NUM_RECLAIM - 1`, so `RECLAIM_BASE` is inactive
        // and `RECLAIM_LAST` / `RECLAIM_LAST - 1` are active.
        let inactive_slot = PageQueue::RECLAIM_BASE.0 as usize;
        let mru_slot = PageQueue::RECLAIM_LAST.0 as usize;
        let prev_active_slot = mru_slot - 1;
        let _reset = DropGuard::new((), |()| {
            // `PinnedDrop` asserts all queue counts are zero on drop.
            for slot in [isolate, inactive_slot, mru_slot, prev_active_slot] {
                pq.page_queue_counts[slot].store(0, Ordering::Relaxed);
            }
        });

        // A single wrapped `-1` entry clamps to 0 instead of returning `usize::MAX`.
        pq.page_queue_counts[isolate].store(usize::MAX, Ordering::Relaxed);
        pq.page_queue_counts[mru_slot].store(usize::MAX, Ordering::Relaxed);
        expect_eq!(pq.count_inactive_pages(), 0);
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 0, inactive: 0 }
        );

        // A sibling count of 2 cancels the wrapped `-1` to 1 without overflowing or per-slot clamp.
        pq.page_queue_counts[inactive_slot].store(2, Ordering::Relaxed);
        pq.page_queue_counts[prev_active_slot].store(2, Ordering::Relaxed);
        expect_eq!(pq.count_inactive_pages(), 1);
        expect_true!(
            pq.get_active_inactive_counts() == ActiveInactiveCounts { active: 1, inactive: 1 }
        );
    }

    /// Tests monotonic `record_active_ratio_skips` crossings and `u64` wraparound.
    #[test]
    fn page_queues_record_active_ratio_skips_monotonic_and_wrap() {
        pin_init::stack_pin_init!(let pq = PageQueues::init());
        let margin = ACTIVE_INACTIVE_ERROR_MARGIN;
        assert_true!(margin >= 2);

        // Zero-page updates and updates within the initial bucket are skipped.
        expect_true!(pq.record_active_ratio_skips(0));
        expect_true!(pq.record_active_ratio_skips(margin - 1));
        expect_true!(pq.record_active_ratio_skips(0));
        // Crossing `margin` triggers a check without resetting the counter.
        expect_false!(pq.record_active_ratio_skips(1));
        expect_eq!(pq.lazy_active_ratio_aging_skips.load(Ordering::Relaxed), margin as u64);

        // Even if the thread that crossed `margin` has not completed its check (no reset), later
        // callers still trigger on the next `margin` boundary.
        expect_true!(pq.record_active_ratio_skips(margin - 1));
        expect_false!(pq.record_active_ratio_skips(1));
        expect_eq!(pq.lazy_active_ratio_aging_skips.load(Ordering::Relaxed), (2 * margin) as u64);

        // A single batch spanning more than one bucket triggers and keeps the remainder.
        expect_false!(pq.record_active_ratio_skips(2 * margin + 1));
        expect_true!(pq.record_active_ratio_skips(margin - 2));
        expect_false!(pq.record_active_ratio_skips(1));

        // Wraparound across `u64::MAX` keeps an exact `margin`-sized top bucket because `margin`
        // is a power of two.
        let top_bucket_start = u64::MAX - (margin as u64 - 1);
        pq.lazy_active_ratio_aging_skips.store(top_bucket_start, Ordering::Relaxed);
        expect_true!(pq.record_active_ratio_skips(margin - 1));
        expect_eq!(pq.lazy_active_ratio_aging_skips.load(Ordering::Relaxed), u64::MAX);
        expect_false!(pq.record_active_ratio_skips(1));
        expect_eq!(pq.lazy_active_ratio_aging_skips.load(Ordering::Relaxed), 0);
        expect_true!(pq.record_active_ratio_skips(margin - 1));
        expect_false!(pq.record_active_ratio_skips(1));
    }
}
