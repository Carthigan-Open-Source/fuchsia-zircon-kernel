// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::page_state::{VmPageCounts, VmPageState};
use crate::kernel::percpu::PerCpu;
use crate::kernel::types::PAddr;
use bitflags::bitflags;
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU8, Ordering};
use page_bindings as bindings;

#[cfg(console_enabled)]
use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};

pub mod object {
    use page_bindings as bindings;

    pub const PIN_COUNT_BITS: u32 = bindings::VM_PAGE_OBJECT_PIN_COUNT_BITS;
    pub const MAX_PIN_COUNT: u32 = bindings::VM_PAGE_OBJECT_MAX_PIN_COUNT;
    pub const DIRTY_STATE_BITS: u32 = bindings::VM_PAGE_OBJECT_DIRTY_STATE_BITS;
    pub const MAX_DIRTY_STATES: u32 = bindings::VM_PAGE_OBJECT_MAX_DIRTY_STATES;
    pub const DIRTY_STATES_MASK: u32 = bindings::VM_PAGE_OBJECT_DIRTY_STATES_MASK;
}

bitflags! {
    /// Flags packed into a single byte within `VmPageObjectState`.
    ///
    /// The byte is partitioned as:
    /// - bits 0..=4: `pin_count` (5 bits, max 31)
    /// - bit 5: `ALWAYS_NEED` (1 bit)
    /// - bits 6..=7: `dirty_state` (2 bits, max 3)
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct VmPageObjectFlags: u8 {
        /// Hint for whether the page is always needed and should not be considered for reclamation
        /// under memory pressure (unless the kernel decides to override hints for some reason).
        const ALWAYS_NEED = 1 << 5;
    }
}

impl VmPageObjectFlags {
    pub const PIN_COUNT_SHIFT: u32 = 0;
    pub const PIN_COUNT_MASK: u8 = ((1 << object::PIN_COUNT_BITS) - 1) as u8;

    pub const ALWAYS_NEED_SHIFT: u32 = 5;

    pub const DIRTY_STATE_SHIFT: u32 = 6;
    pub const DIRTY_STATE_MASK: u8 = (object::DIRTY_STATES_MASK as u8) << Self::DIRTY_STATE_SHIFT;

    /// Returns the pin count (0..=31).
    #[inline]
    pub const fn pin_count(self) -> u8 {
        (self.bits() >> Self::PIN_COUNT_SHIFT) & Self::PIN_COUNT_MASK
    }

    /// Sets the pin count, returning the updated flags.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `count > object::MAX_PIN_COUNT`.
    #[inline]
    pub fn with_pin_count(self, count: u8) -> Self {
        debug_assert!((count as u32) <= object::MAX_PIN_COUNT);
        let cleared = self.bits() & !Self::PIN_COUNT_MASK;
        Self::from_bits_retain(cleared | (count & Self::PIN_COUNT_MASK))
    }

    /// Returns whether the page is marked as always needed.
    #[inline]
    pub const fn always_need(self) -> bool {
        self.contains(Self::ALWAYS_NEED)
    }

    /// Sets or clears the `ALWAYS_NEED` flag.
    #[inline]
    pub fn with_always_need(mut self, needed: bool) -> Self {
        self.set(Self::ALWAYS_NEED, needed);
        self
    }

    /// Returns the raw dirty state value (0..=3).
    #[inline]
    pub const fn dirty_state(self) -> u8 {
        (self.bits() >> Self::DIRTY_STATE_SHIFT) & (object::DIRTY_STATES_MASK as u8)
    }

    /// Sets the dirty state, returning the updated flags.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `state >= object::MAX_DIRTY_STATES`.
    #[inline]
    pub fn with_dirty_state(self, state: u8) -> Self {
        debug_assert!((state as u32) < object::MAX_DIRTY_STATES);
        let cleared = self.bits() & !Self::DIRTY_STATE_MASK;
        let shifted = (state & (object::DIRTY_STATES_MASK as u8)) << Self::DIRTY_STATE_SHIFT;
        Self::from_bits_retain(cleared | shifted)
    }
}

zr::static_assert!(core::mem::size_of::<VmPageObjectFlags>() == 1);
zr::static_assert!(core::mem::align_of::<VmPageObjectFlags>() == 1);

/// Metadata stored in `VmPage` when the page is attached to a VM object.
#[repr(C, packed)]
#[derive(Default)]
pub struct VmPageObjectState {
    /// This is a back pointer to the vm object this page is currently contained in.  It is
    /// implicitly valid when the page is in a VmCowPages (which is a superset of intervals
    /// during which the page is in a page queue), and nullptr (or logically nullptr) otherwise.
    /// This should not be modified (except under the page queue lock) whilst a page is in a
    /// VmCowPages.
    /// Field should be modified by the setters and getters to allow for future encoding changes.
    pub object_priv: *mut core::ffi::c_void,
    /// When object_or_event_priv is pointing to a VmCowPages, this is the offset in the VmCowPages
    /// that contains this page.
    ///
    /// Else this field is 0.
    ///
    /// Field should be modified by the setters and getters to allow for future encoding changes.
    pub page_offset_priv: u64,
    /// Identifies how many objects can access this page when it doesn't have a unique owner. A
    /// page with a unique owner may still have multiple objects able to access it, just the count
    /// is not tracked.
    pub share_count: u32,
    /// Queue ID identifying which page queue this page is in.
    pub page_queue_priv: AtomicU8,
    /// Packed bitfield flags containing pin_count (5 bits), always_need (1 bit), dirty_state (2 bits).
    pub flags: VmPageObjectFlags,
}

/// Metadata stored in `VmPage` for the ZRAM tri-page storage allocator.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct VmPageZramTriPage {
    // Tracks user-provided metadata for the item in each of the possible buckets.
    pub left_metadata: u32,
    pub mid_metadata: u32,
    pub right_metadata: u32,
    // Used by the VmTriPageStorage allocator to record the size of the item in each of the
    // possible buckets. See it for more details.
    pub left_compress_size: u16,
    pub mid_compress_size: u16,
    pub right_compress_size: u16,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmPageFreeState {
    pub _private: [u8; 0],
}

/// Used by the VmSlotPageStorage allocator to record free block information in the page.
/// See it for more details.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct VmPageZramSlot {
    pub free_block_mask: u64,
}

/// Metadata stored in `VmPage` when the page is in the ZRAM state.
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub union VmPageZramState {
    pub tri_page: VmPageZramTriPage,
    pub slot: VmPageZramSlot,
}

/// Metadata stored in `VmPage` when the page is in the MMU state.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct VmPageMmuState {
    /// Optionally used by mmu code to count the number of valid mappings in this page if it is a
    /// page table.
    pub num_mappings: u32,
}

/// Metadata stored in `VmPage` when the page is in the ALLOC state.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct VmPageAllocState {
    /// Loaned pages maintain an optional backlink while in the alloc state to their holder object.
    pub owner: *mut core::ffi::c_void,
}

/// Metadata stored in `VmPage` when the page is in the SLAB state.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct VmPageSlabState {
    pub id: u32,
    pub free_slot: u32,
    pub peak_allocated: u32,
    pub allocated: u32,
    pub profile_cookie: u32,
}

/// Union of all possible state-dependent metadata in `VmPage`.
#[repr(C, packed)]
pub union VmPageUnion {
    // Pages in the free state have no extra state right now. This branch of the union is declared
    // in order to mark it as the default constructed one to match the default initial state.
    pub free: VmPageFreeState,
    pub object: core::mem::ManuallyDrop<VmPageObjectState>,
    pub zram: VmPageZramState,
    pub mmu: VmPageMmuState,
    pub alloc: VmPageAllocState,
    pub slab: VmPageSlabState,
}

impl Default for VmPageUnion {
    fn default() -> Self {
        Self { free: VmPageFreeState::default() }
    }
}

/// Core per-page bookkeeping structure allocated at PMM arena creation time.
///
/// # Page Ownership vs. Rust Ownership
///
/// In the Zircon VM subsystem, there is a fundamental distinction between
/// **conceptual ownership of the page** (the physical memory allocation and its
/// lifecycle) and **Rust ownership of the `VmPage` data structure**:
///
/// - **Conceptual Page Ownership**: Subsystems such as `PmmNode`, `VmCowPages`,
///   or page queues obtain conceptual ownership over a page when allocating,
///   managing, or transferring it. This conceptual ownership governs the page's
///   physical memory allocation and lifecycle (e.g. committing, pinning, loaning,
///   or freeing the physical frame). Conceptual ownership also confers ownership
///   over *specific subfields* of the `VmPage` at specific phases of the page's
///   lifecycle. For example:
///   - When a page is held in a `VmCowPages`, that VM container possesses
///     ownership of the active union subfields (`object`, `page_offset`) in
///     `state_union`, subject to synchronization rules (e.g. modifications
///     occurring under the page queue lock).
///   - When a page is in a page queue or a PMM free list, the queue or list
///     owns the `queue_node` subfield for intrusive list linkage.
///   - Transitioning the page lifecycle state (`set_state`) requires conceptual
///     ownership of the page or holding the relevant subsystem lock.
///
/// - **Rust Ownership of the `VmPage` Data Structure**: All `VmPage` instances
///   are statically allocated at boot time as contiguous arrays of bookkeeping
///   memory inside PMM arenas. They remain permanently resident in memory and
///   are referenced by physical addresses, arenas, page queues, and raw pointers
///   across both C++ and Rust. Consequently, having conceptual ownership of a
///   page and the physical allocation it represents does **not** grant full,
///   exclusive Rust ownership (`VmPage` value ownership or `&mut VmPage`) over
///   the `VmPage` data structure. Multiple subsystems or threads may concurrently
///   hold shared references (`&VmPage`) or perform atomic queries on fields such
///   as `state_priv` and `loaned_state_priv`.
///
/// Because exclusive Rust ownership over `VmPage` can almost never be soundly
/// obtained, `&mut VmPage` or mutable borrows are fundamentally inappropriate.
/// Instead:
/// - Subfields that are mutated under subfield-level ownership or lock protection
///   (`queue_node` and `state_union`) are wrapped in [`UnsafeCell`].
/// - Fields subject to concurrent or lock-free inspection use atomics ([`AtomicU8`]).
/// - Fields that are immutable after arena initialization remain regular values
///   ([`usize`] for `paddr_priv`).
/// - All methods on `VmPage` take a shared reference (`&self`), requiring callers
///   to satisfy safety preconditions (holding conceptual ownership of the relevant
///   subfield or the appropriate subsystem locks) to access or mutate interior
///   state.
#[repr(C)]
pub struct VmPage {
    /// Intrusive doubly linked list node for page queues or free lists.
    ///
    /// Wrapped in an [`UnsafeCell`] because ownership of this linkage node is
    /// transferred between page queues and free lists while the underlying
    /// `VmPage` is shared.
    pub queue_node: UnsafeCell<fbl::DoublyLinkedListNode<VmPage>>,

    /// Physical address of the page (read-only after setup).
    pub paddr_priv: usize,

    /// State-dependent metadata union.
    ///
    /// Wrapped in an [`UnsafeCell`] because conceptual ownership of the page
    /// grants ownership over specific active union variants/fields without
    /// granting exclusive Rust ownership of the `VmPage` struct.
    pub state_union: UnsafeCell<VmPageUnion>,

    /// logically private; use |state()| and |set_state()|
    pub state_priv: AtomicU8,

    /// logically private, use loaned getters and setters below.
    /// The loaned state is packed into a single byte here to reduce memory usage, but due to the
    /// allowable access patterns this means the getters and setters must perform atomic loads and
    /// stores to prevent UB.
    pub loaned_state_priv: AtomicU8,
}

// Compile-time layout assertions matching C++ vm_page_t via bindgen. Also assert that the page
// structure isn't growing uncontrollably, and that its size and alignment are kept in sync with
// the arena selection algorithm.
zr::static_assert!(core::mem::size_of::<VmPage>() == core::mem::size_of::<bindings::vm_page_t>());
zr::static_assert!(core::mem::align_of::<VmPage>() == core::mem::align_of::<bindings::vm_page_t>());
zr::static_assert!(core::mem::size_of::<VmPage>() == arena::BOOKKEEPING_BYTES_PER_PAGE as usize);
zr::static_assert!(core::mem::align_of::<VmPage>() == arena::BOOKKEEPING_ALIGNMENT as usize);
zr::static_assert!(core::mem::offset_of!(VmPage, queue_node) == 0);
zr::static_assert!(core::mem::offset_of!(VmPage, paddr_priv) == 16);
zr::static_assert!(core::mem::offset_of!(VmPage, state_union) == 24);
zr::static_assert!(core::mem::offset_of!(VmPage, state_priv) == 46);
zr::static_assert!(core::mem::offset_of!(VmPage, loaned_state_priv) == 47);

impl VmPage {
    pub const LOANED_STATE_IS_LOANED: u8 = 1;
    pub const LOANED_STATE_IS_LOAN_CANCELLED: u8 = 2;

    /// Returns whether this page is in the FREE state. When in the FREE state the page is assumed to
    /// be conceptually owned by the relevant PmmNode, and hence unless its lock is held this query
    /// must be assumed to be racy.
    #[inline]
    pub fn is_free(&self) -> bool {
        self.state() == VmPageState(bindings::vm_page_state::FREE)
    }

    /// Returns whether this page is in the FREE_LOANED state. Similar to the FREE state the page is
    /// assumed to be conceptually owned by the relevant PmmNode, however this distinguishes whether the
    /// page is part of the general purpose free list, versus the more narrowly usable set of loaned pages.
    #[inline]
    pub fn is_free_loaned(&self) -> bool {
        self.state() == VmPageState(bindings::vm_page_state::FREE_LOANED)
    }

    /// If true, this page is "loaned" in the sense of being loaned from a contiguous VMO (via
    /// decommit) to Zircon.  If the original contiguous VMO is deleted, this page will no longer be
    /// loaned.  A loaned page cannot be pinned.  Instead a different physical page (non-loaned) is
    /// used for the pin.  A loaned page can be (re-)committed back into its original contiguous VMO,
    /// which causes the data in the loaned page to be moved into a different physical page (which
    /// itself can be non-loaned or loaned).  A loaned page cannot be used to allocate a new contiguous
    /// VMO.
    /// May be queried by anyone who either has conceptual ownership of the page, or has sufficient
    /// knowledge that the loaned state cannot be being altered in parallel.
    #[inline]
    pub fn is_loaned(&self) -> bool {
        (self.loaned_state_priv.load(Ordering::Relaxed) & Self::LOANED_STATE_IS_LOANED) != 0
    }

    /// If true, the original contiguous VMO wants the page back.  Such pages won't be reused until
    /// the page is no longer loaned, either via commit of the page back into the contiguous VMO that
    /// loaned the page, or via deletion of the contiguous VMO that loaned the page.  Such pages are
    /// not in the free_loaned_list_ in pmm, which is how reuse is prevented.
    /// Should only be called by the PmmNode under its lock.
    #[inline]
    pub fn is_loan_cancelled(&self) -> bool {
        (self.loaned_state_priv.load(Ordering::Relaxed) & Self::LOANED_STATE_IS_LOAN_CANCELLED) != 0
    }

    /// Sets the loaned flag on the page.
    /// Manipulation of 'loaned' should only be done by the PmmNode under the loaned pages lock whilst
    /// it has conceptual ownership of the page.
    #[inline]
    pub fn set_is_loaned(&self) {
        self.loaned_state_priv.fetch_or(Self::LOANED_STATE_IS_LOANED, Ordering::Relaxed);
    }

    /// Clears the loaned flag on the page.
    /// Manipulation of 'loaned' should only be done by the PmmNode under the loaned pages lock whilst
    /// it has conceptual ownership of the page.
    #[inline]
    pub fn clear_is_loaned(&self) {
        self.loaned_state_priv.fetch_and(!Self::LOANED_STATE_IS_LOANED, Ordering::Relaxed);
    }

    /// Sets the loan_cancelled flag on the page.
    /// Manipulation of 'loan_cancelled' should only be done by the PmmNode under its lock, but may be
    /// done when the PmmNode does not have conceptual ownership of the page.
    #[inline]
    pub fn set_is_loan_cancelled(&self) {
        self.loaned_state_priv.fetch_or(Self::LOANED_STATE_IS_LOAN_CANCELLED, Ordering::Relaxed);
    }

    /// Clears the loan_cancelled flag on the page.
    /// Manipulation of 'loan_cancelled' should only be done by the PmmNode under its lock, but may be
    /// done when the PmmNode does not have conceptual ownership of the page.
    #[inline]
    pub fn clear_is_loan_cancelled(&self) {
        self.loaned_state_priv.fetch_and(!Self::LOANED_STATE_IS_LOAN_CANCELLED, Ordering::Relaxed);
    }

    /// Dumps information about the page to the debuglog.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it is safe to inspect the page state and union metadata
    /// (e.g. by holding conceptual ownership of the page or the appropriate subsystem locks).
    pub unsafe fn dump(&self) {
        let page_state = self.state();
        kprint::kprint!(
            "page {:p}: address {:#x} state {:s}",
            self as *const VmPage,
            self.paddr().0,
            super::page_state::page_state_to_string(page_state)
        );
        if page_state == VmPageState(bindings::vm_page_state::OBJECT) {
            // SAFETY: `object` is the active union variant and the caller guarantees that reading
            // these subfields does not race with concurrent writes.
            let (pin_count, share_count) =
                unsafe { (self.get_pin_count(), self.get_share_count()) };
            kprint::kprintln!(" pin_count {:d} share_count {:u}", pin_count as i32, share_count);
        } else {
            kprint::kprintln!("");
        }
    }

    /// Return the physical address of the page.
    // future plan to store in a compressed form
    #[inline]
    pub const fn paddr(&self) -> PAddr {
        PAddr(self.paddr_priv)
    }

    /// Return the current VmPageState of this page.
    #[inline]
    pub fn state(&self) -> VmPageState {
        // SAFETY: state_priv is only set to valid vm_page_state values.
        VmPageState(unsafe {
            core::mem::transmute::<u8, page_bindings::vm_page_state>(
                self.state_priv.load(Ordering::Relaxed),
            )
        })
    }

    /// Sets the `VmPageState` of this page. Although the implementation of this method is just
    /// modifying an atomic, the state value is assumed to be 'correct' elsewhere in the code and
    /// so incorrect modifications will result in memory safety errors.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it owns the page or holds the necessary locks to modify its
    /// state.
    #[inline]
    pub unsafe fn set_state(&self, new_state: VmPageState) {
        let old_state = self.state();
        // SAFETY: The caller guarantees ownership or holding the necessary locks, and `old_state`
        // was just observed from `self`.
        unsafe { self.set_state_from_unchecked(old_state, new_state) };
    }

    /// Sets the `VmPageState` of this page from a known `old_state` to `new_state`.
    ///
    /// Prefer this over [`Self::set_state`] when `old_state` is already known so release builds
    /// avoid an extra load of `state_priv` and can constant-fold the counter indices.
    ///
    /// # Safety
    ///
    /// - The caller must ensure that it owns the page or holds the necessary locks to modify its
    ///   state.
    /// - The page must currently be in `old_state`. A mismatch will cause per-CPU `vm_page_counts`
    ///   to drift and, when `old_state == new_state`, skips storing `state_priv` entirely (leaving
    ///   a stale state/union discriminant).
    #[inline]
    pub unsafe fn set_state_from(&self, old_state: VmPageState, new_state: VmPageState) {
        debug_assert!(self.state() == old_state);
        // SAFETY: The caller guarantees ownership or holding the necessary locks and that `self`
        // is currently in `old_state`.
        unsafe { self.set_state_from_unchecked(old_state, new_state) };
    }

    /// Shared implementation for [`Self::set_state`] and [`Self::set_state_from`] that avoids
    /// re-reading `self.state()` in debug builds when `old_state` was just loaded by `set_state`.
    ///
    /// # Safety
    ///
    /// - The caller must own the page or hold the necessary locks to modify its state.
    /// - `old_state` must match `self.state()`.
    #[inline]
    unsafe fn set_state_from_unchecked(&self, old_state: VmPageState, new_state: VmPageState) {
        // SAFETY: The caller guarantees ownership or holding the necessary locks and that
        // `old_state` matches `self.state()`.
        unsafe {
            self.set_state_from_to_counts(
                old_state,
                new_state,
                &PerCpu::get_current().vm_page_counts,
            );
        }
    }

    /// Internal helper updating `self.state_priv` and `counts` for a known `old_state -> new_state`
    /// transition. Factored out so unit tests can verify exact counter deltas deterministically
    /// against a stack-local [`VmPageCounts`].
    ///
    /// # Safety
    ///
    /// - The caller must own the page or hold the necessary locks to modify its state.
    /// - `old_state` must match `self.state()`.
    #[inline]
    unsafe fn set_state_from_to_counts(
        &self,
        old_state: VmPageState,
        new_state: VmPageState,
        counts: &VmPageCounts,
    ) {
        assert!(old_state.index() < VmPageState::COUNT);
        assert!(new_state.index() < VmPageState::COUNT);
        if old_state == new_state {
            core::hint::cold_path();
            return;
        }
        self.state_priv.store(new_state.as_raw(), Ordering::Relaxed);

        // See comment at `percpu::vm_page_counts`.
        counts.by_state[old_state.index()].fetch_sub(1);
        counts.by_state[new_state.index()].fetch_add(1);
    }

    /// Sets the `VmPageState` of every page yielded by `pages` to `new_state`, batching the
    /// per-CPU `vm_page_counts` atomic RMW updates across the entire sequence.
    ///
    /// Returns the number of pages visited.
    ///
    /// Prefer [`Self::set_states_from`] when every page in `pages` is known to share the same
    /// initial state.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it owns every page yielded by `pages` or holds the necessary
    /// locks to modify their states.
    #[inline]
    pub unsafe fn set_states<'a>(
        pages: impl IntoIterator<Item = &'a VmPage>,
        new_state: VmPageState,
    ) -> usize {
        let mut batch = Self::batch_set_state(new_state);
        for page in pages {
            // SAFETY: The caller guarantees ownership or locks for every page in `pages`.
            unsafe { batch.set_state(page) };
        }
        batch.flush()
    }

    /// Sets the `VmPageState` of every page yielded by `pages` from a known `old_state` to
    /// `new_state`, batching the per-CPU `vm_page_counts` atomic RMW updates into a single pair
    /// of operations.
    ///
    /// Returns the number of pages visited.
    ///
    /// # Safety
    ///
    /// - The caller must ensure that it owns every page yielded by `pages` or holds the necessary
    ///   locks to modify their states.
    /// - Every page yielded by `pages` must currently be in `old_state` (otherwise per-CPU
    ///   `vm_page_counts` will drift).
    /// - When `old_state != new_state`, `pages` must not yield the same [`VmPage`] more than once
    ///   (a duplicate entry would observe `new_state` rather than `old_state`).
    #[inline]
    pub unsafe fn set_states_from<'a>(
        pages: impl IntoIterator<Item = &'a VmPage>,
        old_state: VmPageState,
        new_state: VmPageState,
    ) -> usize {
        let mut batch = Self::batch_set_state_from(old_state, new_state);
        for page in pages {
            // SAFETY: The caller guarantees ownership or locks and that every distinct page is
            // currently in `old_state`.
            unsafe { batch.set_state(page) };
        }
        batch.flush()
    }

    /// Creates a [`VmPageStateBatch`] that transitions pages from arbitrary states to `new_state`
    /// and flushes the per-CPU `vm_page_counts` atomic RMW updates once when flushed or dropped.
    ///
    /// Use this in single-pass loops that perform additional per-page work alongside the state
    /// transition; for pure state transitions, prefer [`Self::set_states`].
    #[inline]
    pub fn batch_set_state(new_state: VmPageState) -> VmPageStateBatch {
        VmPageStateBatch::new(new_state)
    }

    /// Creates a [`VmPageStateTransition`] that transitions pages from a known `old_state` to
    /// `new_state` and flushes the per-CPU `vm_page_counts` atomic RMW updates in a single pair
    /// of operations when flushed or dropped.
    ///
    /// Use this in single-pass loops that perform additional per-page work alongside the state
    /// transition; for pure state transitions, prefer [`Self::set_states_from`].
    #[inline]
    pub fn batch_set_state_from(
        old_state: VmPageState,
        new_state: VmPageState,
    ) -> VmPageStateTransition {
        VmPageStateTransition::new(old_state, new_state)
    }

    /// Returns a raw pointer to the `object` union variant.
    ///
    /// Accessors project individual fields from this pointer with `&raw const` / `&raw mut` and
    /// `read` / `write` them instead of dereferencing it into a `&VmPageObjectState` /
    /// `&mut VmPageObjectState`. Such a reference would span `page_queue_priv`, which other CPUs
    /// access atomically without holding any VMO lock, and `object_priv` / `page_offset_priv`,
    /// which `PageQueues` writes under its own `list_lock`, so materialising it would be an
    /// aliasing violation even when the one field actually being accessed is properly
    /// synchronised.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant.
    #[inline]
    unsafe fn object_ptr(&self) -> *mut VmPageObjectState {
        // SAFETY: Projecting a raw pointer through the `UnsafeCell` to the active union variant
        // creates no reference; `ManuallyDrop<T>` is `repr(transparent)` over `T`.
        unsafe { (&raw mut (*self.state_union.get()).object).cast::<VmPageObjectState>() }
    }

    /// Returns the backlink object pointer for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that reading
    /// this subfield is safe (e.g. by possessing conceptual ownership of this subfield or holding
    /// the page queue lock).
    #[inline]
    pub unsafe fn get_object(&self) -> *mut core::ffi::c_void {
        // SAFETY: The caller guarantees `object` is active and that reading `object_priv` does not
        // race with concurrent writes; the field is read through a raw projection (see
        // `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).object_priv).read_unaligned() }
    }

    /// Sets the backlink object pointer for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that it has
    /// ownership of this subfield or holds the page queue lock to modify it safely without data races.
    #[inline]
    pub unsafe fn set_object(&self, object: *mut core::ffi::c_void) {
        // SAFETY: The caller guarantees `object` is active and ownership of `object_priv` or the
        // page queue lock; the field is written through a raw projection (see `object_ptr`).
        unsafe { (&raw mut (*self.object_ptr()).object_priv).write_unaligned(object) };
    }

    /// Returns the page offset in the backlink object for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that reading
    /// this subfield is safe (e.g. by possessing conceptual ownership of this subfield or holding
    /// the page queue lock).
    #[inline]
    pub unsafe fn get_page_offset(&self) -> u64 {
        // SAFETY: The caller guarantees `object` is active and that reading `page_offset_priv`
        // does not race with concurrent writes; the field is read through a raw projection (see
        // `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).page_offset_priv).read_unaligned() }
    }

    /// Sets the page offset in the backlink object for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that it has
    /// ownership of this subfield or holds the page queue lock to modify it safely without data races.
    #[inline]
    pub unsafe fn set_page_offset(&self, offset: u64) {
        // SAFETY: The caller guarantees `object` is active and ownership of `page_offset_priv` or
        // the page queue lock; the field is written through a raw projection (see `object_ptr`).
        unsafe { (&raw mut (*self.object_ptr()).page_offset_priv).write_unaligned(offset) };
    }

    /// Gets the pin count.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that reading
    /// this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_pin_count(&self) -> u8 {
        // SAFETY: The caller guarantees `object` is active and that reading `flags` does not race
        // with concurrent writes; the byte is read through a raw projection (see `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).flags).read().pin_count() }
    }

    /// Sets the pin count.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that no
    /// other writer of the packed `flags` byte (shared with `always_need` and `dirty_state`) can
    /// run concurrently: either the page has not yet been inserted into a `VmCowPages` and the
    /// caller has exclusive ownership of it, or the owning `VmCowPages` lock is held, which
    /// serialises every writer of `flags`.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `count > object::MAX_PIN_COUNT`.
    #[inline]
    pub unsafe fn set_pin_count(&self, count: u8) {
        // SAFETY: Per the `# Safety` contract `object` is the active union variant and the caller
        // excludes all concurrent writers of `flags`, so this read-modify-write of the byte cannot
        // race; it goes through a raw projection (see `object_ptr`).
        unsafe {
            let flags_ptr = &raw mut (*self.object_ptr()).flags;
            flags_ptr.write(flags_ptr.read().with_pin_count(count));
        }
    }

    /// Returns the share count.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that the
    /// owning `VmCowPages` lock is held (or the caller otherwise has exclusive access) so reading
    /// this subfield does not race with concurrent writes.
    #[inline]
    pub unsafe fn get_share_count(&self) -> u32 {
        // SAFETY: The caller guarantees `object` is active and that reading `share_count` does not
        // race with concurrent writes; the field is read through a raw projection (see
        // `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).share_count).read_unaligned() }
    }

    /// Sets the share count.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that no
    /// other thread can access `share_count` for the duration of the call: either the caller
    /// exclusively owns the page (it is not yet reachable through any page list or page queue), or
    /// the caller holds the lock of the `VmCowPages` that owns the page.
    #[inline]
    pub unsafe fn set_share_count(&self, count: u32) {
        // SAFETY: The caller guarantees `object` is active and exclusive access to `share_count`;
        // the field is written through a raw projection (see `object_ptr`).
        unsafe { (&raw mut (*self.object_ptr()).share_count).write_unaligned(count) };
    }

    /// Returns the raw dirty state bits.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that reading
    /// this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_dirty_state(&self) -> u8 {
        // SAFETY: The caller guarantees `object` is active and that reading `flags` does not race
        // with concurrent writes; the byte is read through a raw projection (see `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).flags).read().dirty_state() }
    }

    /// Sets the dirty state.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that no
    /// other writer of the packed `flags` byte (shared with `pin_count` and `always_need`) can
    /// run concurrently: either the page has not yet been inserted into a `VmCowPages` and the
    /// caller has exclusive ownership of it, or the owning `VmCowPages` lock is held, which
    /// serialises every writer of `flags`.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `state >= object::MAX_DIRTY_STATES`.
    #[inline]
    pub unsafe fn set_dirty_state(&self, state: u8) {
        // SAFETY: Per the `# Safety` contract `object` is the active union variant and the caller
        // excludes all concurrent writers of `flags`, so this read-modify-write of the byte cannot
        // race; it goes through a raw projection (see `object_ptr`).
        unsafe {
            let flags_ptr = &raw mut (*self.object_ptr()).flags;
            flags_ptr.write(flags_ptr.read().with_dirty_state(state));
        }
    }

    /// Returns whether the page is marked as always needed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that reading
    /// this subfield is safe without data races.
    #[inline]
    pub unsafe fn is_always_need(&self) -> bool {
        // SAFETY: The caller guarantees `object` is active and that reading `flags` does not race
        // with concurrent writes; the byte is read through a raw projection (see `object_ptr`).
        unsafe { (&raw const (*self.object_ptr()).flags).read().always_need() }
    }

    /// Sets whether the page is marked as always needed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is the currently active union variant, and that no
    /// other thread can read or write the packed `flags` byte (shared with `pin_count` and
    /// `dirty_state`) for the duration of the call: either the page has not yet been inserted into
    /// a `VmCowPages` and the caller has exclusive ownership of it, or the owning `VmCowPages` lock
    /// is held, which serialises every access to `flags`.
    #[inline]
    pub unsafe fn set_always_need(&self, needed: bool) {
        // SAFETY: Per the `# Safety` contract `object` is the active union variant and the caller
        // excludes all concurrent reads and writes of `flags`, so this read-modify-write of the
        // byte cannot race; it goes through a raw projection (see `object_ptr`).
        unsafe {
            let flags_ptr = &raw mut (*self.object_ptr()).flags;
            flags_ptr.write(flags_ptr.read().with_always_need(needed));
        }
    }

    /// Get a reference to the page queue atomic.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is and remains the active union variant for the
    /// lifetime of the returned reference.
    #[inline]
    pub unsafe fn get_page_queue_ref(&self) -> &AtomicU8 {
        // SAFETY: The caller guarantees `object` is active for the lifetime of the returned
        // reference. Borrowing a field of the raw place `*object_ptr()` references only the
        // `AtomicU8` itself (see `object_ptr`), and atomic operations through a shared reference
        // are thread-safe.
        unsafe { &(*self.object_ptr()).page_queue_priv }
    }

    /// Returns a raw pointer to the `mmu` union variant.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `mmu` is the currently active union variant (the page is in
    /// [`VmPageState::MMU`] state).
    #[inline]
    unsafe fn mmu_ptr(&self) -> *mut VmPageMmuState {
        // SAFETY: Projecting a raw pointer through the `UnsafeCell` to the active union variant
        // creates no reference.
        unsafe { &raw mut (*self.state_union.get()).mmu }
    }

    /// Returns the number of valid mappings tracked in this page table page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `mmu` is the currently active union variant (the page is in
    /// [`VmPageState::MMU`] state), and that the address space lock protecting `mmu.num_mappings`
    /// is held (or the caller otherwise has exclusive access) so reading this subfield does not
    /// race with concurrent writes.
    #[inline]
    pub unsafe fn get_num_mappings(&self) -> u32 {
        // SAFETY: The caller guarantees `mmu` is the active union variant and that reading
        // `mmu.num_mappings` does not race with concurrent writes; the field is read through a raw
        // unaligned projection (see `mmu_ptr`).
        unsafe { (&raw const (*self.mmu_ptr()).num_mappings).read_unaligned() }
    }

    /// Sets the number of valid mappings tracked in this page table page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `mmu` is the currently active union variant (the page is in
    /// [`VmPageState::MMU`] state), and that no other thread can access `mmu.num_mappings` for
    /// the duration of the call: either the caller exclusively owns the page, or the caller holds
    /// the address space lock protecting `mmu.num_mappings`.
    #[inline]
    pub unsafe fn set_num_mappings(&self, count: u32) {
        // SAFETY: The caller guarantees `mmu` is the active union variant and either exclusive
        // ownership or holding the address space lock protecting `mmu.num_mappings`; the field is
        // written through a raw unaligned projection (see `mmu_ptr`).
        unsafe { (&raw mut (*self.mmu_ptr()).num_mappings).write_unaligned(count) };
    }
}

impl Default for VmPage {
    fn default() -> Self {
        Self {
            queue_node: UnsafeCell::new(fbl::DoublyLinkedListNode::new()),
            paddr_priv: 0,
            state_union: UnsafeCell::new(VmPageUnion::default()),
            state_priv: AtomicU8::new(bindings::vm_page_state::FREE as u8),
            loaned_state_priv: AtomicU8::new(0),
        }
    }
}

impl fbl::DoublyLinkedListContainable<VmPage> for VmPage {
    #[inline]
    fn get_node(&self) -> &fbl::DoublyLinkedListNode<VmPage> {
        // SAFETY: `queue_node` is an UnsafeCell wrapping `DoublyLinkedListNode`. Returning a
        // shared reference to the node is safe because the node manages its own internal
        // mutability via UnsafeCells or list synchronization.
        unsafe { &*self.queue_node.get() }
    }
}

/// Type-safe wrapper around a raw pointer to a kernel page.
///
/// A `VmPagePtr` represents a pointer to a `VmPage` whose lifetime is managed by PMM arenas.
/// Possessing a `VmPagePtr` does NOT grant exclusive Rust ownership of the underlying `VmPage`,
/// and therefore `VmPagePtr` does not provide mutable references (`&mut VmPage`). Instead,
/// operations that mutate page metadata require the caller to possess conceptual ownership of the
/// page or holding the relevant subsystem locks, operating through interior mutability.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmPagePtr(NonNull<VmPage>);

impl VmPagePtr {
    /// Construct a `VmPagePtr` from an existing `NonNull<VmPage>`
    #[inline]
    pub fn new(ptr: NonNull<VmPage>) -> Self {
        VmPagePtr(ptr)
    }

    /// Creates a `VmPagePtr` from a raw pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be either null or a valid pointer to a kernel page.
    #[inline]
    pub const unsafe fn from_raw(ptr: *mut VmPage) -> Option<Self> {
        match NonNull::new(ptr) {
            Some(nn) => Some(Self(nn)),
            None => None,
        }
    }

    /// Creates a `VmPagePtr` from a non-null raw pointer without checking for null in release
    /// builds.
    ///
    /// # Safety
    ///
    /// `ptr` must be non-null and a valid pointer to a kernel page.
    #[inline]
    pub unsafe fn from_raw_unchecked(ptr: *mut VmPage) -> Self {
        debug_assert!(!ptr.is_null());
        // SAFETY: Caller guarantees `ptr` is non-null.
        Self(unsafe { NonNull::new_unchecked(ptr) })
    }

    /// Returns the non-null pointer.
    #[inline]
    pub fn as_non_null(self) -> NonNull<VmPage> {
        self.0
    }

    /// Returns the raw pointer.
    #[inline]
    pub fn as_raw(self) -> *mut VmPage {
        self.0.as_ptr()
    }

    /// Temporary helper for interacting with FFI methods that, due to how the bindings are auto
    /// generated, expect a *vm_page_t and not a *VmPage.
    ///
    /// # Safety
    ///
    /// `ptr` must be either null or a valid pointer to a kernel page.
    #[inline]
    pub unsafe fn from_ffi(ptr: *mut bindings::vm_page_t) -> Option<Self> {
        // SAFETY: ptr is either null or a valid pointer to a kernel page.
        unsafe { Self::from_raw(ptr.cast()) }
    }

    /// Temporary helper for interacting with FFI methods that guarantee a non-null `*mut vm_page_t`.
    ///
    /// # Safety
    ///
    /// `ptr` must be non-null and a valid pointer to a kernel page.
    #[inline]
    pub unsafe fn from_ffi_unchecked(ptr: *mut bindings::vm_page_t) -> Self {
        // SAFETY: Caller guarantees `ptr` is non-null and a valid pointer to a kernel page.
        unsafe { Self::from_raw_unchecked(ptr.cast()) }
    }

    /// Temporary helper for interacting with FFI methods that, due to how the bindings are auto
    /// generated, expect a *vm_page_t and not a *VmPage.
    #[inline]
    pub fn as_ffi(self) -> *mut bindings::vm_page_t {
        self.0.as_ptr().cast()
    }

    /// Return a reference to the underlying `VmPage`
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid, live `VmPage`. Note that obtaining
    /// a shared `&VmPage` does NOT imply exclusive Rust ownership over the page structure or its
    /// subfields; callers must respect the safety requirements of individual subfields and methods.
    #[inline]
    pub unsafe fn as_ref(&self) -> &VmPage {
        // SAFETY: The caller guarantees that the pointer is valid and properly aligned.
        unsafe { self.0.as_ref() }
    }

    /// Returns whether this page is in the FREE state. When in the FREE state the page is assumed
    /// to be conceptually owned by the relevant PmmNode, and hence unless its lock is held this query
    /// must be assumed to be racy.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it either has conceptual ownership of the page or knows it is safe to
    /// inspect the state.
    #[inline]
    pub unsafe fn is_free(self) -> bool {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to
        // inspect the page state.
        unsafe { self.as_ref().is_free() }
    }

    /// Returns whether this page is in the FREE_LOANED state. Similar to the FREE state the page is
    /// assumed to be conceptually owned by the relevant PmmNode, however this distinguishes whether
    /// the page is part of the general purpose free list, versus the more narrowly usable set of loaned pages.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it either has conceptual ownership of the page or knows it is safe to
    /// inspect the state.
    #[inline]
    pub unsafe fn is_free_loaned(self) -> bool {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to
        // inspect the page state.
        unsafe { self.as_ref().is_free_loaned() }
    }

    /// If true, this page is "loaned" in the sense of being loaned from a contiguous VMO (via
    /// decommit) to Zircon.  If the original contiguous VMO is deleted, this page will no longer be
    /// loaned.  A loaned page cannot be pinned.  Instead a different physical page (non-loaned) is
    /// used for the pin.  A loaned page can be (re-)committed back into its original contiguous
    /// VMO, which causes the data in the loaned page to be moved into a different physical page
    /// (which itself can be non-loaned or loaned).  A loaned page cannot be used to allocate a new
    /// contiguous VMO. May be queried by anyone who either has conceptual ownership of the page, or has
    /// sufficient knowledge that the loaned state cannot be being altered in parallel.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it either has conceptual ownership of the page or knows it is safe to
    /// inspect the state.
    #[inline]
    pub unsafe fn is_loaned(self) -> bool {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to
        // inspect the loaned state.
        unsafe { self.as_ref().is_loaned() }
    }

    /// If true, the original contiguous VMO wants the page back.  Such pages won't be reused until
    /// the page is no longer loaned, either via commit of the page back into the contiguous VMO
    /// that loaned the page, or via deletion of the contiguous VMO that loaned the page. Such pages
    /// are not in the free_loaned_list_ in pmm, which is how reuse is prevented. Should only be
    /// called by the PmmNode under its lock.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it either has conceptual ownership of the page or knows it is safe to
    /// inspect the state.
    #[inline]
    pub unsafe fn is_loan_cancelled(self) -> bool {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to
        // inspect the loaned state.
        unsafe { self.as_ref().is_loan_cancelled() }
    }

    /// Sets the loaned flag on the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it has conceptual ownership of the page and holds the loaned pages
    /// lock of the PmmNode.
    #[inline]
    pub unsafe fn set_is_loaned(self) {
        // SAFETY: The caller guarantees conceptual ownership of the page and holds the necessary PmmNode lock.
        unsafe { self.as_ref().set_is_loaned() }
    }

    /// Clears the loaned flag on the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it has conceptual ownership of the page and holds the loaned pages
    /// lock of the PmmNode.
    #[inline]
    pub unsafe fn clear_is_loaned(self) {
        // SAFETY: The caller guarantees conceptual ownership of the page and holds the necessary PmmNode lock.
        unsafe { self.as_ref().clear_is_loaned() }
    }

    /// Sets the loan_cancelled flag on the page. May be done even if not the conceptual owner of the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it holds the loaned pages lock of the PmmNode.
    #[inline]
    pub unsafe fn set_is_loan_cancelled(self) {
        // SAFETY: The caller guarantees holding the necessary PmmNode lock.
        unsafe { self.as_ref().set_is_loan_cancelled() }
    }

    /// Clears the loan_cancelled flag on the page. May be done even if not the conceptual owner of the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it holds the loaned pages lock of the PmmNode.
    #[inline]
    pub unsafe fn clear_is_loan_cancelled(self) {
        // SAFETY: The caller guarantees holding the necessary PmmNode lock.
        unsafe { self.as_ref().clear_is_loan_cancelled() }
    }

    /// Dumps information about the page to the debuglog.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it is safe to inspect the page state and union metadata (e.g. by
    /// holding conceptual ownership of the page or the appropriate subsystem locks).
    pub unsafe fn dump(self) {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to access
        // the page state.
        unsafe { self.as_ref().dump() }
    }

    /// Return the physical address of the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it either has conceptual ownership of the page or knows it is safe to
    /// inspect the state.
    #[inline]
    pub unsafe fn paddr(self) -> PAddr {
        // SAFETY: The caller guarantees via function safety preconditions that it is safe to
        // inspect the page state.
        unsafe { self.as_ref().paddr() }
    }

    /// Returns the backlink object pointer for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in `object` variant)
    /// and that reading this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_object(self) -> *mut core::ffi::c_void {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().get_object() }
    }

    /// Returns the page offset in the backlink object for the page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in `object` variant)
    /// and that reading this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_page_offset(self) -> u64 {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().get_page_offset() }
    }

    /// Returns the pin count of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in `object` variant)
    /// and that reading this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_pin_count(self) -> u8 {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().get_pin_count() }
    }

    /// Sets the pin count of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in the
    /// `object` variant) and that no other writer of the packed `flags` byte can run
    /// concurrently: either the page has not yet been inserted into a `VmCowPages` and the caller
    /// has exclusive ownership of it, or the owning `VmCowPages` lock is held.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `count > object::MAX_PIN_COUNT`.
    #[inline]
    pub unsafe fn set_pin_count(self, count: u8) {
        // SAFETY: The caller upholds `VmPage::set_pin_count`'s preconditions (active `object`
        // variant, no concurrent writer of `flags`).
        unsafe { self.as_ref().set_pin_count(count) }
    }

    /// Returns the share count of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in
    /// `object` variant) and that the owning `VmCowPages` lock is held (or the caller otherwise
    /// has exclusive access) so reading this subfield does not race with concurrent writes.
    #[inline]
    pub unsafe fn get_share_count(self) -> u32 {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().get_share_count() }
    }

    /// Sets the share count of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in the
    /// `object` variant) and that no other thread can access `share_count` for the duration of the
    /// call: either the caller exclusively owns the page (it is not yet reachable through any page
    /// list or page queue), or the caller holds the lock of the `VmCowPages` that owns the page.
    #[inline]
    pub unsafe fn set_share_count(self, count: u32) {
        // SAFETY: The caller upholds `VmPage::set_share_count`'s preconditions (active `object`
        // variant, exclusive access to `share_count`).
        unsafe { self.as_ref().set_share_count(count) }
    }

    /// Returns the raw dirty state bits of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in
    /// `object` variant) and that reading this subfield is safe without data races.
    #[inline]
    pub unsafe fn get_dirty_state(self) -> u8 {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().get_dirty_state() }
    }

    /// Sets the dirty state of the page when attached to a VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in the
    /// `object` variant) and that no other writer of the packed `flags` byte can run
    /// concurrently: either the page has not yet been inserted into a `VmCowPages` and the caller
    /// has exclusive ownership of it, or the owning `VmCowPages` lock is held.
    ///
    /// # Panics
    ///
    /// Panics in debug mode if `state >= object::MAX_DIRTY_STATES`.
    #[inline]
    pub unsafe fn set_dirty_state(self, state: u8) {
        // SAFETY: The caller upholds `VmPage::set_dirty_state`'s preconditions (active `object`
        // variant, no concurrent writer of `flags`).
        unsafe { self.as_ref().set_dirty_state(state) }
    }

    /// Returns whether the page is marked as always needed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page is attached to a VM object (`state_union` is in
    /// `object` variant) and that reading this subfield is safe without data races.
    #[inline]
    pub unsafe fn is_always_need(self) -> bool {
        // SAFETY: Safety deferred to caller per function safety preconditions.
        unsafe { self.as_ref().is_always_need() }
    }

    /// Returns the number of valid mappings tracked in this page table page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid, live [`VmPage`], that `mmu` is the
    /// currently active union variant (the page is in [`VmPageState::MMU`] state), and that the
    /// address space lock protecting `mmu.num_mappings` is held (or the caller otherwise has
    /// exclusive access) so reading this subfield does not race with concurrent writes.
    #[inline]
    pub unsafe fn get_num_mappings(self) -> u32 {
        // SAFETY: The caller guarantees `self` points to a valid, live `VmPage` and upholds
        // `VmPage::get_num_mappings`'s preconditions (active `mmu` variant, exclusive access or
        // holding the address space lock protecting `mmu.num_mappings`).
        unsafe { self.as_ref().get_num_mappings() }
    }

    /// Sets the number of valid mappings tracked in this page table page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid, live [`VmPage`], that `mmu` is the
    /// currently active union variant (the page is in [`VmPageState::MMU`] state), and that no
    /// other thread can access `mmu.num_mappings` for the duration of the call: either the caller
    /// exclusively owns the page, or the caller holds the address space lock protecting
    /// `mmu.num_mappings`.
    #[inline]
    pub unsafe fn set_num_mappings(self, count: u32) {
        // SAFETY: The caller guarantees `self` points to a valid, live `VmPage` and upholds
        // `VmPage::set_num_mappings`'s preconditions (active `mmu` variant, exclusive ownership
        // or holding the address space lock protecting `mmu.num_mappings`).
        unsafe { self.as_ref().set_num_mappings(count) }
    }

    /// Sets the `always_need` flag in the object state.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid `VmPage` attached to a VM object
    /// (`state_union` is in the `object` variant) and that writing `flags` is serialized with
    /// every other access to `flags`.
    #[inline]
    pub unsafe fn set_always_need(self, needed: bool) {
        // SAFETY: Per `# Safety`, `self` points to a valid `VmPage`.
        let page = unsafe { self.as_ref() };
        // SAFETY: Per `# Safety`, `object` is active and writing `flags` is serialized.
        unsafe { page.set_always_need(needed) };
    }

    /// Return the current VmPageState of this page.
    #[inline]
    pub fn state(self) -> VmPageState {
        unsafe { self.as_ref().state() }
    }

    /// Sets the VmPageState of this page.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it has conceptual ownership of the page (dictating its lifecycle)
    /// or holds the necessary locks to modify its state.
    #[inline]
    pub unsafe fn set_state(self, new_state: VmPageState) {
        // SAFETY: The caller guarantees conceptual ownership of the page or holding the necessary
        // locks to modify its state.
        unsafe { self.as_ref().set_state(new_state) }
    }
}

pub type VmPageDoublyLinkedList = fbl::DoublyLinkedList<NonNull<VmPage>>;

/// Batches `VmPage` state transitions from arbitrary states to a single `new_state`, deferring
/// the per-CPU `vm_page_counts` atomic RMW updates until [`Self::flush`] or drop.
///
/// At most one `fetch_sub` per distinct observed old state (excluding `new_state`) and one
/// `fetch_add` for `new_state` are executed when flushed.
#[derive(Debug)]
#[must_use]
pub struct VmPageStateBatch {
    new_state: VmPageState,
    // Sized to `COUNT + 1` because `bindings::vm_page_state` includes `COUNT_` as its final
    // discriminant; this lets the compiler prove `old_state.index() < old_counts.len()` and
    // eliminate per-page bounds checks in hot loops without `unsafe`.
    old_counts: [i64; VmPageState::COUNT + 1],
    total: i64,
}

impl VmPageStateBatch {
    /// Creates an empty batch targeting `new_state`.
    ///
    /// # Panics
    ///
    /// Panics if `new_state` is not a valid page state (`new_state.index() >= VmPageState::COUNT`).
    #[inline]
    pub fn new(new_state: VmPageState) -> Self {
        assert!(new_state.index() < VmPageState::COUNT);
        Self { new_state, old_counts: [0; VmPageState::COUNT + 1], total: 0 }
    }

    /// Transitions `page` to this batch's `new_state` and records its previous state for the
    /// deferred per-CPU count update.
    ///
    /// # Safety
    ///
    /// The caller must ensure that it owns `page` or holds the necessary locks to modify its
    /// state.
    #[inline]
    pub unsafe fn set_state(&mut self, page: &VmPage) {
        let old_state = page.state();
        debug_assert!(old_state.index() < VmPageState::COUNT);
        page.state_priv.store(self.new_state.as_raw(), Ordering::Relaxed);
        self.old_counts[old_state.index()] += 1;
        self.total += 1;
    }

    /// Returns the number of unflushed pages passed to [`Self::set_state`] since construction or
    /// the last [`Self::flush`].
    #[inline]
    pub fn count(&self) -> usize {
        self.total as usize
    }

    /// Flushes the accumulated per-CPU page state count updates, resets the batch to empty, and
    /// returns the number of pages flushed.
    #[inline(always)]
    pub fn flush(&mut self) -> usize {
        // Take `&mut self` rather than `self` by value so the batch is never copied into a second
        // stack slot before calling `flush_counts`, and reset `self.total = 0` so `Drop::drop`
        // folds away cleanly.
        let total = self.total;
        if total != 0 {
            Self::flush_counts(&mut self.old_counts, self.new_state, total);
            self.total = 0;
        } else {
            core::hint::cold_path();
        }
        total as usize
    }

    /// Flushes the accumulated deltas to `counts` and resets the batch to empty (used by tests to
    /// avoid SMP interference with live `PerCpu::vm_page_counts`).
    #[cfg(ktest)]
    fn flush_to(&mut self, counts: &VmPageCounts) -> usize {
        let total = self.total;
        if total != 0 {
            Self::flush_counts_to(&mut self.old_counts, self.new_state, total, counts);
            self.total = 0;
        }
        total as usize
    }

    #[inline(never)]
    fn flush_counts(
        old_counts: &mut [i64; VmPageState::COUNT + 1],
        new_state: VmPageState,
        total: i64,
    ) {
        // See comment at `percpu::vm_page_counts`.
        Self::flush_counts_to(old_counts, new_state, total, &PerCpu::get_current().vm_page_counts);
    }

    #[inline]
    fn flush_counts_to(
        old_counts: &mut [i64; VmPageState::COUNT + 1],
        new_state: VmPageState,
        total: i64,
        counts: &VmPageCounts,
    ) {
        debug_assert!(old_counts[VmPageState::COUNT] == 0);
        if total == 0 {
            core::hint::cold_path();
            return;
        }
        let new_idx = new_state.index();
        let added = total - old_counts[new_idx];
        old_counts[new_idx] = 0;
        if added == 0 {
            core::hint::cold_path();
            return;
        }
        for (idx, count) in old_counts[..VmPageState::COUNT].iter_mut().enumerate() {
            let c = *count;
            if c != 0 {
                *count = 0;
                counts.by_state[idx].fetch_sub(c);
            }
        }
        counts.by_state[new_idx].fetch_add(added);
    }
}

impl Drop for VmPageStateBatch {
    #[inline]
    fn drop(&mut self) {
        self.flush();
    }
}

/// Batches `VmPage` state transitions from a known `old_state` to a known `new_state`, deferring
/// the per-CPU `vm_page_counts` atomic RMW updates into a single `fetch_sub` / `fetch_add` pair
/// executed on [`Self::flush`] or drop.
#[derive(Debug)]
#[must_use]
pub struct VmPageStateTransition {
    old_state: VmPageState,
    new_state: VmPageState,
    count: i64,
}

impl VmPageStateTransition {
    /// Creates an empty batch transitioning pages from `old_state` to `new_state`.
    ///
    /// # Panics
    ///
    /// Panics if `old_state` or `new_state` is not a valid page state
    /// (`index() >= VmPageState::COUNT`).
    #[inline]
    pub fn new(old_state: VmPageState, new_state: VmPageState) -> Self {
        assert!(old_state.index() < VmPageState::COUNT);
        assert!(new_state.index() < VmPageState::COUNT);
        Self { old_state, new_state, count: 0 }
    }

    /// Transitions `page` from `old_state` to `new_state` and increments the deferred count.
    ///
    /// # Safety
    ///
    /// - The caller must ensure that it owns `page` or holds the necessary locks to modify its
    ///   state.
    /// - `page` must currently be in `old_state` (otherwise per-CPU `vm_page_counts` will drift).
    #[inline]
    pub unsafe fn set_state(&mut self, page: &VmPage) {
        debug_assert!(page.state() == self.old_state);
        page.state_priv.store(self.new_state.as_raw(), Ordering::Relaxed);
        self.count += 1;
    }

    /// Returns the number of unflushed pages passed to [`Self::set_state`] since construction or
    /// the last [`Self::flush`].
    #[inline]
    pub fn count(&self) -> usize {
        self.count as usize
    }

    /// Flushes the accumulated per-CPU page state count updates, resets the batch to empty, and
    /// returns the number of pages flushed.
    #[inline(always)]
    pub fn flush(&mut self) -> usize {
        let count = self.count;
        Self::flush_to_counts(
            self.old_state,
            self.new_state,
            count,
            &PerCpu::get_current().vm_page_counts,
        );
        self.count = 0;
        count as usize
    }

    /// Flushes the accumulated deltas to `counts` and resets the batch to empty (used by tests to
    /// avoid SMP interference with live `PerCpu::vm_page_counts`).
    #[cfg(ktest)]
    fn flush_to(&mut self, counts: &VmPageCounts) -> usize {
        let count = self.count;
        Self::flush_to_counts(self.old_state, self.new_state, count, counts);
        self.count = 0;
        count as usize
    }

    #[inline]
    fn flush_to_counts(
        old_state: VmPageState,
        new_state: VmPageState,
        count: i64,
        counts: &VmPageCounts,
    ) {
        if count == 0 || old_state == new_state {
            core::hint::cold_path();
            return;
        }
        // See comment at `percpu::vm_page_counts`.
        counts.by_state[old_state.index()].fetch_sub(count);
        counts.by_state[new_state.index()].fetch_add(count);
    }
}

impl Drop for VmPageStateTransition {
    #[inline]
    fn drop(&mut self) {
        self.flush();
    }
}

/// Return the approximate number of pages in state |state|.
///
/// When called concurrently with |set_state|, the count may be off by a small amount.
pub fn get_count(state: VmPageState) -> u64 {
    let mut result: i64 = 0;
    PerCpu::for_each_preempt_disable(|_cpu, p| {
        // Because `get_count` could be called concurrently with `set_state` we're not guaranteed to
        // get a consistent snapshot of the page counts. It's OK if the values are a little off. See
        // comment at the definition of `vm_page_state`.
        result += p.vm_page_counts.by_state[state.index()].load();
    });
    if result >= 0 { result as u64 } else { 0 }
}

/// Add |n| to the count of pages in state |state|.
///
/// Should be used when first constructing pages.
pub fn add_to_initial_count(state: VmPageState, n: u64) {
    PerCpu::with_current_preempt_disable(|p| {
        p.vm_page_counts.by_state[state.index()].fetch_add(n as i64);
    })
}

#[cfg(console_enabled)]
/// Console command handler for `vm_page`.
///
/// # Safety
///
/// If `argc > 0` and `argv` is non-null, `argv` must point to `argc` valid `CmdArgs` structures.
unsafe extern "C" fn cmd_vm_page(
    argc: core::ffi::c_int,
    argv: *const CmdArgs,
    _flags: u32,
) -> core::ffi::c_int {
    // SAFETY: The console framework guarantees argv points to argc elements if argv is non-null.
    let args = if argc > 0 && !argv.is_null() {
        unsafe { core::slice::from_raw_parts(argv, argc as usize) }
    } else {
        &[]
    };

    let cmd_name = if !args.is_empty() {
        match args[0].as_str() {
            "" => "vm_page",
            s => s,
        }
    } else {
        "vm_page"
    };

    let usage = || -> core::ffi::c_int {
        kprint::kprint!("usage:\n");
        kprint::kprint!("{:s} dump <address>\n", cmd_name);
        kprint::kprint!("{:s} hexdump <address>\n", cmd_name);
        zx_status::Status::INTERNAL.into_raw()
    };

    let not_enough_args = || -> core::ffi::c_int {
        kprint::kprint!("not enough arguments\n");
        usage()
    };

    if argc < 2 || argv.is_null() {
        return not_enough_args();
    }

    match args[1].as_str() {
        "dump" => {
            if argc < 3 {
                return not_enough_args();
            }

            let page = args[2].arg_uint as *const VmPage;
            if page.is_null() {
                kprint::kprint!("bad page or page not mapped in kernel space\n");
                return zx_status::Status::INTERNAL.into_raw();
            }

            // SAFETY: The caller provides the address of a VmPage to dump.
            unsafe {
                (*page).dump();
            }
        }
        "hexdump" => {
            if argc < 3 {
                return not_enough_args();
            }

            let page = args[2].arg_uint as *const VmPage;
            if page.is_null() {
                kprint::kprint!("bad page or page not mapped in kernel space\n");
                return zx_status::Status::INTERNAL.into_raw();
            }

            // SAFETY: Caller passed address of a page.
            let pa = unsafe { (*page).paddr() };
            let vaddr = super::physmap::paddr_to_physmap(pa);
            if vaddr.0 == 0 {
                kprint::kprint!("bad page or page not mapped in kernel space\n");
                return zx_status::Status::INTERNAL.into_raw();
            }

            let mut writer = debug::dprintf::KernelConsoleWriter;
            // SAFETY: `vaddr` points to a valid mapped page in physmap of size `::page::SIZE`.
            let _ = unsafe {
                pretty::hexdump_very_ex_raw(
                    &mut writer,
                    vaddr.0 as *const u8,
                    ::page::SIZE,
                    vaddr.0 as u64,
                )
            };
        }
        _ => {
            kprint::kprint!("unknown command\n");
            return usage();
        }
    }

    zx_status::sys::ZX_OK
}

#[cfg(console_enabled)]
static_command!(
    CMD_VM_PAGE,
    c"vm_page".as_ptr(),
    c"vm_page debug commands".as_ptr(),
    cmd_vm_page,
    CMD_AVAIL_NORMAL
);

/// Unit tests for `VmPage` state transition and batching helpers.
#[cfg(ktest)]
#[unittest::suite(name = "vm_page_rust")]
mod tests {
    use super::{VmPage, VmPageDoublyLinkedList};
    use crate::vm::page_state::{VmPageCounts, VmPageState};
    use core::ptr::NonNull;
    use pin_init::stack_pin_init;
    use unittest::{expect_eq, expect_true};

    fn snapshot_counts(counts: &VmPageCounts) -> [i64; VmPageState::COUNT] {
        core::array::from_fn(|i| counts.by_state[i].load())
    }

    /// Verifies `set_state_from` updates counts and treats same-state transitions as no-ops.
    #[test]
    fn set_state_from_updates_counts() {
        let counts = VmPageCounts::default();
        let page = VmPage::default();
        let zeros = [0i64; VmPageState::COUNT];

        // SAFETY: `page` is owned exclusively by this test and starts in `FREE`.
        unsafe {
            page.set_state_from_to_counts(VmPageState::FREE, VmPageState::ALLOC, &counts);
        }
        expect_true!(page.state() == VmPageState::ALLOC);
        let after_alloc = snapshot_counts(&counts);
        expect_eq!(after_alloc[VmPageState::FREE.index()], -1);
        expect_eq!(after_alloc[VmPageState::ALLOC.index()], 1);

        // Same-state transition must leave counts unchanged.
        // SAFETY: `page` is owned exclusively by this test and is currently in `ALLOC`.
        unsafe {
            page.set_state_from_to_counts(VmPageState::ALLOC, VmPageState::ALLOC, &counts);
        }
        expect_true!(page.state() == VmPageState::ALLOC);
        expect_true!(snapshot_counts(&counts) == after_alloc);

        // Restore to `FREE` and verify net delta returns to zero.
        // SAFETY: `page` is owned exclusively by this test and is currently in `ALLOC`.
        unsafe {
            page.set_state_from_to_counts(VmPageState::ALLOC, VmPageState::FREE, &counts);
        }
        expect_true!(page.state() == VmPageState::FREE);
        expect_true!(snapshot_counts(&counts) == zeros);
    }

    /// Verifies `VmPageStateTransition` defers flushes, handles no-ops, and updates lists cleanly.
    #[test]
    fn set_states_from_batches_counts() {
        let counts = VmPageCounts::default();
        let pages: [VmPage; 5] = core::array::from_fn(|_| VmPage::default());
        let zeros = [0i64; VmPageState::COUNT];

        // Empty batch must be a no-op.
        let mut empty = VmPage::batch_set_state_from(VmPageState::FREE, VmPageState::ALLOC);
        expect_eq!(empty.flush_to(&counts), 0);
        expect_true!(snapshot_counts(&counts) == zeros);

        // Verify incremental batch defers counter updates until flushed and resets cleanly for
        // reuse across multiple flushes.
        let mut batch = VmPage::batch_set_state_from(VmPageState::FREE, VmPageState::ALLOC);
        for (i, page) in pages[..2].iter().enumerate() {
            // SAFETY: `pages` are exclusively owned by this test and start in `FREE`.
            unsafe { batch.set_state(page) };
            expect_true!(page.state() == VmPageState::ALLOC);
            expect_eq!(batch.count(), i + 1);
            expect_true!(snapshot_counts(&counts) == zeros);
        }
        expect_eq!(batch.flush_to(&counts), 2);
        expect_eq!(batch.count(), 0);
        expect_eq!(batch.flush_to(&counts), 0);
        for (i, page) in pages[2..].iter().enumerate() {
            // SAFETY: `pages[2..]` are exclusively owned by this test and start in `FREE`.
            unsafe { batch.set_state(page) };
            expect_true!(page.state() == VmPageState::ALLOC);
            expect_eq!(batch.count(), i + 1);
        }
        expect_eq!(batch.flush_to(&counts), pages.len() - 2);
        expect_eq!(batch.count(), 0);

        let after_alloc = snapshot_counts(&counts);
        expect_eq!(after_alloc[VmPageState::FREE.index()], -(pages.len() as i64));
        expect_eq!(after_alloc[VmPageState::ALLOC.index()], pages.len() as i64);

        // Same-state batch must be a no-op on counts.
        let mut same_batch = VmPage::batch_set_state_from(VmPageState::ALLOC, VmPageState::ALLOC);
        for page in &pages {
            // SAFETY: `pages` are exclusively owned by this test and are all in `ALLOC`.
            unsafe { same_batch.set_state(page) };
        }
        expect_eq!(same_batch.flush_to(&counts), pages.len());
        expect_true!(snapshot_counts(&counts) == after_alloc);

        // Exercise the public `PerCpu`-backed `set_states_from` / `Drop` path via a
        // `VmPageDoublyLinkedList`, restoring pages to `ALLOC` so global counts have zero net
        // delta.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        for page in &pages {
            // SAFETY: Each `page` in `pages` is live for this scope and not in any list.
            unsafe { list.as_mut().push_back_raw(NonNull::from(page)) };
        }
        // SAFETY: `list` holds only our distinct test pages, all currently in `ALLOC`.
        let wired_count =
            unsafe { VmPage::set_states_from(list.iter(), VmPageState::ALLOC, VmPageState::WIRED) };
        expect_eq!(wired_count, pages.len());
        for page in &pages {
            expect_true!(page.state() == VmPageState::WIRED);
        }
        {
            let mut drop_batch =
                VmPage::batch_set_state_from(VmPageState::WIRED, VmPageState::ALLOC);
            for page in list.iter() {
                // SAFETY: `list` holds only our test pages, all currently in `WIRED`.
                unsafe { drop_batch.set_state(page) };
            }
        }
        while list.as_mut().pop_front().is_some() {}

        let mut restore = VmPage::batch_set_state_from(VmPageState::ALLOC, VmPageState::FREE);
        for page in &pages {
            // SAFETY: `pages` are exclusively owned by this test and are all in `ALLOC`.
            unsafe { restore.set_state(page) };
        }
        expect_eq!(restore.flush_to(&counts), pages.len());
        for page in &pages {
            expect_true!(page.state() == VmPageState::FREE);
        }
        expect_true!(snapshot_counts(&counts) == zeros);
    }

    /// Verifies `set_states` and `VmPageStateBatch` batch mixed old states and defer flushes.
    #[test]
    fn set_states_batches_mixed_old_states() {
        let counts = VmPageCounts::default();
        let pages: [VmPage; 6] = core::array::from_fn(|_| VmPage::default());
        let zeros = [0i64; VmPageState::COUNT];

        // Empty batch must be a no-op.
        let mut empty = VmPage::batch_set_state(VmPageState::FREE);
        expect_eq!(empty.flush_to(&counts), 0);
        expect_true!(snapshot_counts(&counts) == zeros);

        // Put pages into a mix of states: 2 OBJECT, 1 ALLOC, 1 WIRED, 1 MMU, 1 already FREE.
        // SAFETY: `pages` are exclusively owned by this test and start in `FREE`.
        unsafe {
            pages[0].set_state_from_to_counts(VmPageState::FREE, VmPageState::OBJECT, &counts);
            pages[1].set_state_from_to_counts(VmPageState::FREE, VmPageState::OBJECT, &counts);
            pages[2].set_state_from_to_counts(VmPageState::FREE, VmPageState::ALLOC, &counts);
            pages[3].set_state_from_to_counts(VmPageState::FREE, VmPageState::WIRED, &counts);
            pages[4].set_state_from_to_counts(VmPageState::FREE, VmPageState::MMU, &counts);
        }
        let mixed = snapshot_counts(&counts);
        expect_eq!(mixed[VmPageState::FREE.index()], -5);
        expect_eq!(mixed[VmPageState::OBJECT.index()], 2);
        expect_eq!(mixed[VmPageState::ALLOC.index()], 1);
        expect_eq!(mixed[VmPageState::WIRED.index()], 1);
        expect_eq!(mixed[VmPageState::MMU.index()], 1);

        // Batch-transition all 6 back to `FREE` across two flushes on the same batch, checking
        // that counts flush only on `flush_to()` and that flushed `old_counts` are reset cleanly.
        let mut batch = VmPage::batch_set_state(VmPageState::FREE);
        for (i, page) in pages[..3].iter().enumerate() {
            // SAFETY: `pages` are exclusively owned by this test.
            unsafe { batch.set_state(page) };
            expect_true!(page.state() == VmPageState::FREE);
            expect_eq!(batch.count(), i + 1);
            expect_true!(snapshot_counts(&counts) == mixed);
        }
        expect_eq!(batch.flush_to(&counts), 3);
        expect_eq!(batch.count(), 0);
        expect_eq!(batch.flush_to(&counts), 0);
        for (i, page) in pages[3..].iter().enumerate() {
            // SAFETY: `pages` are exclusively owned by this test.
            unsafe { batch.set_state(page) };
            expect_true!(page.state() == VmPageState::FREE);
            expect_eq!(batch.count(), i + 1);
        }
        expect_eq!(batch.flush_to(&counts), pages.len() - 3);
        expect_eq!(batch.count(), 0);
        expect_true!(snapshot_counts(&counts) == zeros);

        // Transitioning when all pages are already in the target state must be a no-op and reset
        // `old_counts[new_state]` so subsequent reuse does not drift.
        let mut noop_batch = VmPage::batch_set_state(VmPageState::FREE);
        for page in &pages {
            // SAFETY: `pages` are exclusively owned by this test.
            unsafe { noop_batch.set_state(page) };
        }
        expect_eq!(noop_batch.flush_to(&counts), pages.len());
        expect_true!(snapshot_counts(&counts) == zeros);
        // SAFETY: `pages[0]` is exclusively owned by this test and currently in `FREE`.
        unsafe {
            pages[0].set_state_from_to_counts(VmPageState::FREE, VmPageState::ALLOC, &counts);
            noop_batch.set_state(&pages[0]);
        }
        expect_eq!(noop_batch.flush_to(&counts), 1);
        expect_true!(snapshot_counts(&counts) == zeros);

        // Smoke-test the public `PerCpu`-backed `set_states` and `Drop` paths, restoring all pages
        // back to `FREE` so global per-CPU counts experience zero net delta.
        // SAFETY: `pages` are exclusively owned by this test.
        let obj_count = unsafe { VmPage::set_states(pages.iter(), VmPageState::OBJECT) };
        expect_eq!(obj_count, pages.len());
        for page in &pages {
            expect_true!(page.state() == VmPageState::OBJECT);
        }
        {
            let mut drop_batch = VmPage::batch_set_state(VmPageState::FREE);
            for page in &pages {
                // SAFETY: `pages` are exclusively owned by this test.
                unsafe { drop_batch.set_state(page) };
            }
        }
        for page in &pages {
            expect_true!(page.state() == VmPageState::FREE);
        }
    }
}
