// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::{MaybeUninit, align_of, size_of};
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use debug::dprintf;
use ksync::{KMutex, LockToken, OrderedLockPolicy};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop, stack_pin_init};
use zr::AtomicConstPtr;
use zx_status::Status;

use super::aspace_bindings;
use super::mmu::{
    ADDR_OFFSET, NO_OF_PT_ENTRIES, PD_SHIFT, PDP_SHIFT, PT_SHIFT, X86_HUGE_PAGE_FRAME,
    X86_LARGE_FLAGS_MASK, X86_LARGE_PAGE_FRAME, X86_MMU_PG_A, X86_MMU_PG_P, X86_MMU_PG_PS,
    X86_PG_FRAME,
};
use crate::arch_rs::ops::zero_page;
use crate::kernel::mutex::Mutex;
use crate::kernel::types::{PAddr, VAddr};
use crate::ksync_kernel::TrackedMutex;
use crate::vm::arch_vm_aspace::{
    ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_RWX_MASK, ARCH_UNMAP_OPTION_ENLARGE,
    ARCH_UNMAP_OPTION_HARVEST, ARCH_UNMAP_OPTION_NONE, ArchMmuFlags, ArchUnmapOptions,
    ExistingEntryAction, NonTerminalAction, PageAllocFn, TerminalAction,
};
use crate::vm::mapping_cursor::{MappingCursor, VirtualAddressCursor};
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::physmap::{paddr_to_physmap, paddr_to_physmap_mut, physmap_to_paddr};
use crate::vm::pmm;

/// Lock acquisition policy for [`TrackedMutex`] with an explicit external lockdep order.
type MutexOrderedPolicy = OrderedLockPolicy<Mutex>;

/// Page table entry value.
type Pte = u64;

/// A single 4 KiB hardware page table page containing `NO_OF_PT_ENTRIES` atomic entries.
type PageTableEntries = [AtomicU64; NO_OF_PT_ENTRIES];

zr::static_assert!(
    size_of::<PageTableEntries>() == page::SIZE && align_of::<PageTableEntries>() <= page::SIZE
);

/// Type for flags used in the hardware page tables, for terminal entries.
/// Note that some flags here may have meanings that depend on the level
/// at which they occur (e.g. page size and PAT).
pub(super) type PtFlags = u64;

/// Type for flags used in the hardware page tables, for non-terminal
/// entries.
pub(super) type IntermediatePtFlags = u64;

/// Bit shift of the PML4 level.
const PML4_SHIFT: usize = aspace_bindings::kX86Pml4Shift;

/// Intra-page offset mask for 4 KiB pages.
const PAGE_OFFSET_MASK_4KB: usize = aspace_bindings::kX86PageOffsetMask4Kb;
/// Intra-page offset mask for 2 MiB large pages.
const PAGE_OFFSET_MASK_LARGE: usize = aspace_bindings::kX86PageOffsetMaskLarge;
/// Intra-page offset mask for 1 GiB huge pages.
const PAGE_OFFSET_MASK_HUGE: usize = aspace_bindings::kX86PageOffsetMaskHuge;

/// Different page table levels in the page table management hierarchy.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PageTableLevel {
    PtL = 0,
    PdL = 1,
    PdpL = 2,
    Pml4L = 3,
}

/// Panics when [`X86PageTable::split_large_page`] is invoked at an unsplittable level.
#[cold]
#[inline(never)]
fn panic_split_large_page_level(level: PageTableLevel) -> ! {
    panic!("split_large_page at unhandled level {}", level as u8);
}

/// Panics when [`X86PageTable::query_vaddr`] resolves a terminal mapping at
/// `PageTableLevel::Pml4L`.
#[cold]
#[inline(never)]
fn panic_query_unhandled_level() -> ! {
    panic!("arch_mmu_query: unhandled frame level");
}

/// Panics when [`X86PageTable::paddr_from_pte`] is invoked at `PageTableLevel::Pml4L`.
#[cold]
#[inline(never)]
fn panic_paddr_from_pte_pml4() -> ! {
    panic!("paddr_from_pte at unhandled level Pml4L");
}

/// Different roles a page table can fulfill when running with unified aspaces.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageTableRole {
    Independent = 0,
    Restricted = 1,
    Shared = 2,
    Unified = 3,
}

/// Returns whether a page table entry has the present bit set.
#[inline]
const fn is_page_present(pte: Pte) -> bool {
    (pte & X86_MMU_PG_P) != 0
}

/// Returns whether a page table entry has the large page size bit set.
#[inline]
const fn is_large_page(pte: Pte) -> bool {
    (pte & X86_MMU_PG_PS) != 0
}

/// Adds `delta` to `page`'s `mmu.num_mappings` counter.
///
/// # Safety
///
/// `page` must be a valid live `VmPage` in `VmPageState::MMU` state, and the caller must own `page`
/// or hold the page table lock protecting its MMU state union.
#[inline(always)]
unsafe fn add_page_num_mappings(page: VmPagePtr, delta: u32) {
    // SAFETY: Caller guarantees `page` is a valid live `VmPage` in `VmPageState::MMU` state and
    // owns or holds the lock protecting its MMU state union.
    unsafe {
        let cur = page.get_num_mappings();
        page.set_num_mappings(cur + delta);
    }
}

/// Subtracts `delta` from `page`'s `mmu.num_mappings` counter and returns the new value.
///
/// # Safety
///
/// `page` must be a valid live `VmPage` in `VmPageState::MMU` state, and the caller must own `page`
/// or hold the page table lock protecting its MMU state union.
#[inline(always)]
unsafe fn sub_page_num_mappings(page: VmPagePtr, delta: u32) -> u32 {
    // SAFETY: Caller guarantees `page` is a valid live `VmPage` in `VmPageState::MMU` state and
    // owns or holds the lock protecting its MMU state union.
    unsafe {
        let cur = page.get_num_mappings();
        let new = cur - delta;
        page.set_num_mappings(new);
        new
    }
}

/// Structural kind of a modified or cleared page-table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PteKind {
    /// Leaf mapping (`PtL`, or a large/huge `PdL`/`PdpL` entry with `X86_MMU_PG_PS` set).
    Terminal,
    /// Intermediate entry referencing a child page table (`PML4E`, non-large `PDPTE`, or
    /// non-large `PDE`).
    NonTerminal,
}

/// Policy-owned accumulator for pending TLB invalidations within a [`ConsistencyManager`].
pub(super) trait TlbTracker {
    /// Records that a present entry at `(vaddr, level)` of `kind` was modified or cleared.
    fn record(&mut self, vaddr: VAddr, level: PageTableLevel, kind: PteKind);

    /// Marks the pending batch as requiring a full invalidation for this address space context.
    fn set_full_shootdown(&mut self);

    /// Returns whether any invalidations are pending.
    fn is_pending(&self) -> bool;

    /// Clears all pending invalidations after `PageTablePolicy::tlb_invalidate` completes.
    fn clear(&mut self);
}

/// Policy trait implemented by concrete x86 page table types (standard MMU page tables, Intel
/// Extended Page Tables, and AMD Nested Page Tables).
///
/// All x86 CPU, EPT, and NPT page table walkers are cache-coherent and `dev/iommu` does not use
/// [`X86PageTable`], so no cache-line flusher is needed.
///
/// # Safety
///
/// Implementors must uphold the following invariants:
/// - If [`Self::SUPPORTS_UNIFIED`] is `false`, `init_restricted`, `init_shared`, and
///   `init_unified` must not be called on page tables using this policy.
/// - `intermediate_flags()` must not set `X86_MMU_PG_PS` or any bit in `X86_PG_FRAME` (otherwise
///   `add_mapping` would treat a newly linked child table as a large page or corrupt its physical
///   frame, causing `get_next_table_from_entry` to dereference null or an arbitrary physmap
///   address).
/// - `terminal_flags()` and `split_flags()` must not corrupt physical frame bits (`X86_PG_FRAME`,
///   `X86_LARGE_PAGE_FRAME`, or `X86_HUGE_PAGE_FRAME` as appropriate for the level). `X86PageTable`
///   calls `split_flags(level, flags)` only for `level` in `{PageTableLevel::PdL,
///   PageTableLevel::PdpL}` with `flags` originating from an existing `level` large-page PTE
///   installed using `Self::terminal_flags(level, _)` (plus `P | PS` and hardware A/D bits),
///   pre-masked by `X86_LARGE_FLAGS_MASK` with `X86_MMU_PG_PS` set (so bit 12 /
///   `X86_MMU_PG_LARGE_PAT` in `X86_LARGE_FLAGS_MASK & X86_PG_FRAME` can only be set if
///   `terminal_flags` set it). Implementors must leave child physical frame bits clear
///   (`X86_PG_FRAME` at `PdL`, `X86_LARGE_PAGE_FRAME` at `PdpL`) and preserve `X86_MMU_PG_PS` at
///   `PdpL` (when `supports_page_size(PageTableLevel::PdpL)` is `true`).
/// - [`Self::ACCESSED_DIRTY_FLAGS`] must contain only the hardware-managed accessed and dirty bits
///   for this page table format (and no permission, memory-type, present, or physical frame bits),
///   so [`X86PageTable::update_entry`] never skips a required PTE write or TLB invalidation.
/// - `new_tlb_tracker()` and [`Self::TlbTracker`] must report `is_pending() == true` after any
///   `record()` or `set_full_shootdown()` call until `clear()` is invoked, and preserve sufficient
///   pending state for `tlb_invalidate()` to invalidate every recorded entry (or perform a full
///   invalidation) for `pt`.
/// - `tlb_invalidate()` must synchronously ensure before returning that no affected CPU can
///   observe stale translations or paging-structure caches for any queued entries (either by
///   immediately invalidating hardware TLBs, or, for guest policies whose tables are consumed only
///   in VMX non-root or SVM guest mode and never in host mode, by synchronously forcing every
///   affected CPU out of guest mode and requiring any future guest entry to flush stale guest
///   translations before executing guest instructions), because [`DeferredPageFreeList`] frees
///   queued page table pages back to the PMM once [`ConsistencyManager`] drops and `pt.lock` is
///   released.
pub(super) unsafe trait PageTablePolicy: Sized {
    /// Context type stored in [`X86PageTable::ctx`].
    type Context;

    /// Policy-specific TLB invalidation batch tracker.
    type TlbTracker: TlbTracker;

    /// Whether page tables using this policy can participate in unified address spaces
    /// (`Restricted`, `Shared`, or `Unified` roles).
    const SUPPORTS_UNIFIED: bool = true;

    /// Hardware-managed accessed and dirty bit mask for page table entries.
    const ACCESSED_DIRTY_FLAGS: PtFlags;

    /// Creates an empty [`Self::TlbTracker`] configured for `pt`.
    fn new_tlb_tracker(&self, pt: &X86PageTable<Self>) -> Self::TlbTracker;

    /// Returns the highest level of the page tables.
    fn top_level(&self) -> PageTableLevel;

    /// Returns true if the given `ARCH_MMU_FLAG_*` flag combination is valid.
    fn allowed_flags(&self, flags: ArchMmuFlags) -> bool;

    /// Returns true if the given `paddr` is valid.
    fn check_paddr(&self, paddr: PAddr) -> bool;

    /// Returns true if the given `vaddr` is valid.
    fn check_vaddr(&self, vaddr: VAddr) -> bool;

    /// Whether the processor supports the page size of this level.
    fn supports_page_size(&self, level: PageTableLevel) -> bool;

    /// Returns the hardware flags to use on intermediate page table entries.
    fn intermediate_flags(&self) -> IntermediatePtFlags;

    /// Returns the hardware flags to use on terminal page table entries.
    fn terminal_flags(&self, level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags;

    /// Returns the hardware flags to use on smaller pages after splitting a large page with
    /// flags `flags`.
    ///
    /// [`X86PageTable`] invokes this only for `level` in `{PageTableLevel::PdL,
    /// PageTableLevel::PdpL}` with `flags` originating from an existing `level` large-page PTE
    /// produced with `Self::terminal_flags(level, _)` (plus `P | PS` and hardware A/D bits),
    /// pre-masked by `X86_LARGE_FLAGS_MASK` with `X86_MMU_PG_PS` set. Implementors must leave
    /// child physical frame bits clear (`X86_PG_FRAME` at `PdL`, `X86_LARGE_PAGE_FRAME` at `PdpL`)
    /// and preserve `X86_MMU_PG_PS` at `PdpL` (when `supports_page_size(PageTableLevel::PdpL)` is
    /// `true`) so child `PdL` entries remain 2 MiB leaves rather than being interpreted as
    /// non-leaf page-table pointers.
    fn split_flags(&self, level: PageTableLevel, flags: PtFlags) -> PtFlags;

    /// Executes the given non-empty pending invalidation (`pending.is_pending()`) while `pt`'s
    /// lock is held.
    ///
    /// # Safety
    ///
    /// - `pt` must be initialized and not yet destroyed, with `pt.ctx()` pointing to a live
    ///   `Self::Context` object valid for the duration of this call.
    /// - `token` must be a lock token acquired specifically from `pt.lock` (not from another
    ///   `X86PageTable` instance sharing `X86PageTableLockClass<Self>`).
    /// - `pending` must have been created by `self.new_tlb_tracker(pt)` after `pt`'s
    ///   initialization (matching `self` and `pt`'s role).
    /// - Must execute in the kernel at CPL 0 after `feature::early_init_percpu` and
    ///   `mmu::early_init`, with every recorded address in `pending` valid for this policy:
    ///   canonical (and with `CR4.PGE == 1` on all online CPUs, `CR4.PCIDE == 1` whenever PCID
    ///   is enabled, and any assigned PCID `< 4096`) for host MMU policies, or within unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies.
    unsafe fn tlb_invalidate(
        &self,
        pt: &X86PageTable<Self>,
        token: &LockToken<'_, X86PageTableLockClass<Self>>,
        pending: &Self::TlbTracker,
    );

    /// Converts `PtFlags` to `ARCH_MMU_*` flags.
    fn pt_flags_to_mmu_flags(&self, flags: PtFlags, level: PageTableLevel) -> ArchMmuFlags;
}

/// Used by callers of `remove_mapping` to indicate whether there might be empty page tables in the
/// tree that need to be checked for. Empty page tables are normally not allowed, but might be
/// there due to cleaning up a failed attempt at mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckForEmptyPt {
    No,
    Yes,
}

/// Pinned list of unlinked MMU page table pages returned to the PMM on drop.
///
/// Constructed *outside* `pt.lock` so `pmm::free_list()` executes after unlocking, while the
/// [`ConsistencyManager`] that populates it lives *inside* `pt.lock` and flushes TLB entries on
/// drop before `pt.lock` is released.
#[pin_data(PinnedDrop)]
struct DeferredPageFreeList {
    /// `VmPage`s to release to the PMM after TLB invalidation and lock release.
    // Safety invariant: Every page in `pages` is an exclusively owned, unlinked, non-loaned MMU
    // page table page with `num_mappings == 0`. Whenever `needs_flush` is `false`, all stale
    // TLB/PSC/guest translations referencing pages in `pages` have already been synchronously
    // invalidated or made unusable per `PageTablePolicy::tlb_invalidate`.
    #[pin]
    pages: VmPageDoublyLinkedList,
    /// Set whenever a page is queued via `ConsistencyManager::queue_free` and cleared
    /// unconditionally in `ConsistencyManager::force_flush` (including on `Drop`). Prevents
    /// freeing pages whose TLB shootdown was skipped (e.g., if `ConsistencyManager` were
    /// forgotten via `core::mem::forget`).
    needs_flush: bool,
}

impl DeferredPageFreeList {
    fn new() -> impl PinInit<Self> {
        pin_init!(Self { pages <- VmPageDoublyLinkedList::new(), needs_flush: false })
    }
}

#[pinned_drop]
impl PinnedDrop for DeferredPageFreeList {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if *this.needs_flush {
            core::hint::cold_path();
            // SAFETY: `self` exclusively owns every `VmPage` in `this.pages` (by
            // `DeferredPageFreeList`'s safety invariant); we intentionally leak them here rather
            // than freeing them while stale TLB/PSC entries may still reference them (e.g., if
            // the owning `ConsistencyManager` was forgotten) and immediately panic, so no former
            // element's intrusive node will ever be touched by a list/cursor operation or dropped.
            unsafe { this.pages.clear_unsafe() };
            panic!("DeferredPageFreeList dropped without flushing pending TLB invalidations");
        }
        if !this.pages.is_empty() {
            core::hint::cold_path();
            if cfg!(debug_assertions) {
                for p in this.pages.iter() {
                    debug_assert!(p.state() == VmPageState::MMU);
                    // SAFETY: By `DeferredPageFreeList`'s safety invariant, every page in `pages`
                    // is an exclusively owned unlinked MMU page table page.
                    debug_assert_eq!(unsafe { p.get_num_mappings() }, 0);
                }
            }
            // SAFETY: By `DeferredPageFreeList`'s safety invariant, every page in `pages` is an
            // exclusively owned, unlinked, non-loaned MMU page table page with `num_mappings == 0`,
            // and `*this.needs_flush == false` guarantees all stale TLB/PSC/guest translations
            // were synchronously invalidated or made unusable per `PageTablePolicy::tlb_invalidate`
            // before `self` dropped.
            unsafe { pmm::free_list(this.pages) };
        }
    }
}

/// Utility for managing consistency of the page tables across TLBs and guest translations. It
/// ensures that queued page table pages are not freed while any CPU can still consume a translation
/// referring to them (translations invalidated or made unusable per
/// [`PageTablePolicy::tlb_invalidate`]). All x86 CPU, EPT, and NPT page table walkers are
/// cache-coherent and `dev/iommu` does not use [`X86PageTable`], so no cache-line flusher is
/// needed.
///
/// Lives *inside* `pt.lock` (borrowing its `LockToken`) and borrows a [`DeferredPageFreeList`]
/// living *outside* `pt.lock`. Dropping automatically flushes pending TLB invalidations while
/// `pt.lock` is still held: lifetimes (`'lock` and `'free`) statically enforce `flush -> unlock`
/// and `flush -> pmm::free_list`, while declaring [`DeferredPageFreeList`] outside `pt.lock`
/// orders `unlock -> pmm::free_list`.
///
/// Holding `pt.lock` continuously until TLB invalidations complete is required because only vaddrs
/// with changing entries are invalidated, not the entire requested range. Otherwise:
///
///  1. Thread 1 performs an Unmap and removes PTE entries, but drops the lock prior to
///     invalidation.
///  2. Thread 2 performs an Unmap, no PTE entries are removed, no invalidations occur.
///  3. Thread 2 now believes the resources (pages) for the region are no longer accessible, and
///     returns them to the pmm.
///  4. Thread 3 attempts to access this region and is now able to read/write to returned pages as
///     invalidations have not occurred.
// Keep hot metadata fields ahead of the policy-owned `tlb` buffer for 1-byte `disp8` addressing.
#[repr(C)]
struct ConsistencyManager<'pt, 'free, 'lock, T: PageTablePolicy> {
    // Safety invariant: `pt` is initialized with a live `ctx()` and satisfies
    // `PageTablePolicy::tlb_invalidate`'s hardware preconditions for the lifetime of `self`;
    // `token` belongs specifically to `pt.lock`; and `tlb` was created by
    // `pt.policy.new_tlb_tracker(pt)` after `pt`'s initialization with every recorded address
    // valid for `T`.
    pt: &'pt X86PageTable<T>,
    token: &'lock LockToken<'lock, X86PageTableLockClass<T>>,
    to_free: Pin<&'free mut DeferredPageFreeList>,
    /// TLB invalidations that need to occur before `pt.lock` is released.
    tlb: T::TlbTracker,
}

impl<'pt, 'free, 'lock, T: PageTablePolicy> ConsistencyManager<'pt, 'free, 'lock, T> {
    /// Creates a [`ConsistencyManager`] bound to `pt`, `token`, and `to_free`.
    ///
    /// # Safety
    ///
    /// - `token` must be a lock token acquired specifically from `pt.lock`.
    /// - `pt` and the execution environment must satisfy [`PageTablePolicy::tlb_invalidate`]'s
    ///   context and hardware preconditions (initialized `pt` with live `ctx`, CPL 0,
    ///   `early_init_percpu` and `mmu::early_init` completed, and for host MMU policies
    ///   `CR4.PGE == 1`, `CR4.PCIDE == 1` when PCID is enabled, and PCID `< 4096`) for the
    ///   lifetime of `Self`.
    #[inline]
    unsafe fn new(
        pt: &'pt X86PageTable<T>,
        token: &'lock LockToken<'lock, X86PageTableLockClass<T>>,
        to_free: Pin<&'free mut DeferredPageFreeList>,
    ) -> Self {
        Self { pt, token, to_free, tlb: pt.policy.new_tlb_tracker(pt) }
    }

    /// Queues an unlinked MMU page table page to be returned to the PMM once `to_free` drops
    /// (after this `ConsistencyManager` flushes TLBs and `pt.lock` is released).
    ///
    /// # Safety
    ///
    /// - `page` must be a valid allocated, non-loaned (`!page.is_loaned()`) PMM page in `MMU`
    ///   state with `num_mappings == 0` that has not already been freed, is not linked into any
    ///   intrusive container, and is no longer reachable from any page table, with exclusive
    ///   ownership transferred to `self.to_free`.
    /// - The TLB/PSC invalidation for the entry that unlinked `page` must already have been
    ///   recorded in `self` (or already flushed via [`Self::force_flush`]).
    unsafe fn queue_free(&mut self, page: VmPagePtr) {
        debug_assert!(page.state() == VmPageState::MMU);
        // SAFETY: Caller guarantees `page` is an exclusively owned MMU page table page.
        debug_assert_eq!(unsafe { page.get_num_mappings() }, 0);
        let free_list = self.to_free.as_mut().project();
        // SAFETY: Caller guarantees `page` is not in any intrusive container, transfers ownership
        // to `to_free`, and has already recorded or flushed the unlinking invalidation.
        unsafe { free_list.pages.push_back_raw(page.as_non_null()) };
        *free_list.needs_flush = true;
        // Relaxed suffices: `pt.pages` is only mutated while holding `pt.lock` (proven by
        // `self.token`).
        let pages = self.pt.pages.load(Ordering::Relaxed);
        debug_assert!(pages > 0);
        self.pt.pages.store(pages - 1, Ordering::Relaxed);
    }

    /// Issues all queued TLB invalidations while `pt.lock` is held.
    #[inline]
    fn force_flush(&mut self) {
        // If this is a restricted aspace, `tlb_invalidate` will ensure that the associated unified
        // aspace also has its TLB entries invalidated.
        if self.tlb.is_pending() {
            // SAFETY: By `ConsistencyManager`'s safety invariants, `self.tlb` was created by
            // `self.pt.policy.new_tlb_tracker(self.pt)` after `self.pt`'s initialization, every
            // recorded address in `self.tlb` is valid for `T`, `self.token` belongs specifically
            // to `self.pt.lock`, and `self.pt` and the execution environment satisfy all remaining
            // `PageTablePolicy::tlb_invalidate` preconditions.
            unsafe { self.pt.policy.tlb_invalidate(self.pt, self.token, &self.tlb) };

            // Clear out the pending TLB invalidations.
            self.tlb.clear();
        }
        // Clear `needs_flush` unconditionally once `self.tlb` is empty: if a page was queued after
        // an earlier `force_flush` (e.g., `unmap_unified_pml4_entry`), `queue_free`'s `# Safety`
        // contract guarantees its unlinking invalidation was already flushed.
        *self.to_free.as_mut().project().needs_flush = false;
    }

    /// Records a TLB invalidation for the present entry `olde` modified or cleared at `(vaddr,
    /// level)`.
    ///
    /// # Safety
    ///
    /// `vaddr` must be valid for `T`'s [`PageTablePolicy::tlb_invalidate`] contract (canonical for
    /// host MMU policies, or within unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT
    /// policies).
    #[inline]
    unsafe fn record_pte(&mut self, vaddr: VAddr, level: PageTableLevel, olde: Pte) {
        let kind = if level == PageTableLevel::PtL || is_large_page(olde) {
            PteKind::Terminal
        } else {
            PteKind::NonTerminal
        };
        self.tlb.record(vaddr, level, kind);
    }

    /// Marks the pending TLB invalidation batch as requiring a full shootdown.
    #[inline]
    fn set_full_shootdown(&mut self) {
        self.tlb.set_full_shootdown();
    }
}

impl<T: PageTablePolicy> Drop for ConsistencyManager<'_, '_, '_, T> {
    fn drop(&mut self) {
        self.force_flush();
    }
}

/// Core x86 4-level page table implementation parameterized by [`PageTablePolicy`].
#[ksync::guarded]
#[pin_data(PinnedDrop)]
pub(super) struct X86PageTable<T: PageTablePolicy> {
    canary: fbl::Canary<{ fbl::magic(b"X86P") }>,

    /// The number of times entries in the PML4 are referenced by other page tables.
    /// Unified page tables increment and decrement this value on their associated shared and
    /// restricted page tables, so we must hold `lock` when doing so.
    #[guarded_by(lock)]
    num_references: u32,

    /// Page allocate function, overridable for testing.
    test_page_alloc_func: Option<PageAllocFn>,

    /// Physical address of the top-level translation table.
    ///
    /// Written once during single-threaded initialization and cleared under `lock` in
    /// `free_top_level_page`; read lock-free while active (e.g. during context switches).
    phys: AtomicUsize,

    /// Physmap virtual pointer to the top-level translation table.
    ///
    /// Written once during single-threaded initialization and cleared under `lock` in
    /// `free_top_level_page`.
    virt: AtomicPtr<AtomicU64>,

    /// `VmPage` backing the top-level translation table.
    ///
    /// Written once during single-threaded initialization and cleared under `lock` in
    /// `free_top_level_page`.
    page: AtomicPtr<VmPage>,

    /// Counter of allocated page table pages, used to guard against free underflow in
    /// `ConsistencyManager::queue_free`.
    ///
    /// Written without `lock` during single-threaded object initialization; all subsequent reads
    /// and updates hold `lock`.
    pages: AtomicUsize,

    /// A context structure that may be used by a `PageTablePolicy` as part of invalidation.
    ///
    /// Written once during single-threaded initialization and read-only thereafter.
    ctx: AtomicConstPtr<T::Context>,

    /// A reference to another page table that shares entries with this one.
    /// If `is_restricted()` is true, this references the associated unified page table.
    /// If `is_unified()` is true, this references the associated restricted page table.
    /// If neither is true, this is null.
    ///
    /// Modified only under `lock`; for unified page tables, read lock-free during context switches
    /// because it is notionally const between `init_unified` and `destroy_unified`.
    referenced_pt: AtomicConstPtr<Self>,

    /// A reference to a shared page table whose mappings are also present in this page table. This
    /// is only set for unified page tables.
    ///
    /// Modified only under `lock`; read lock-free during context switches because it is notionally
    /// const between `init_unified` and `destroy_unified`.
    shared_pt: AtomicConstPtr<Self>,

    /// Lock to protect the mmu code.
    #[mutex(flags = lockdep::LOCK_FLAGS_NESTABLE)]
    lock: KMutex<TrackedMutex>,

    /// The role this page table plays in unified aspaces, if any. This should only be set by the
    /// `init_*` functions, and should not be modified anywhere else.
    role: AtomicU8,

    /// Policy state specific to this page table flavor.
    policy: T,
}

#[pinned_drop]
impl<T: PageTablePolicy> PinnedDrop for X86PageTable<T> {
    fn drop(self: Pin<&mut Self>) {
        debug_assert_eq!(self.phys().0, 0, "page table dtor called before destroy()");
    }
}

// SAFETY: `X86PageTable` synchronizes all mutable shared state through `lock` and atomic fields;
// `T: Sync` is required because `referenced_pt`/`shared_pt` share `&Self` (and `&self.policy`)
// across threads, and `T::Context: Sync` ensures shared access through `ctx` is sound under the
// caller's liveness guarantees.
unsafe impl<T: PageTablePolicy + Send + Sync> Send for X86PageTable<T> where T::Context: Sync {}
// SAFETY: Shared access through `&X86PageTable<T>` is synchronized by `lock` and atomic fields,
// and `T::Context: Sync` ensures concurrent reads through `ctx` are sound.
unsafe impl<T: PageTablePolicy + Sync> Sync for X86PageTable<T> where T::Context: Sync {}

impl<T: PageTablePolicy> X86PageTable<T> {
    /// Creates an in-place pinned initializer for an uninitialized [`X86PageTable`].
    ///
    /// # Safety
    ///
    /// If `test_paf` is `Some(alloc_fn)`, `alloc_fn` must satisfy the PMM page-allocation
    /// contract: it must be safe to call while holding `self.lock` without re-entering this page
    /// table, violating lock ordering, or unwinding, and whenever it returns `Ok(())` it must
    /// write a non-null, freshly allocated, exclusively owned, non-loaned, unlinked,
    /// physmap-mapped PMM `VmPage` in `VmPageState::ALLOC` state to `*p` and its physical address
    /// to `*pa`.
    pub(super) unsafe fn new_init(policy: T, test_paf: Option<PageAllocFn>) -> impl PinInit<Self> {
        pin_init!(Self {
            canary: fbl::Canary::new(),
            num_references: 0u32.into(),
            test_page_alloc_func: test_paf,
            phys: AtomicUsize::new(0),
            virt: AtomicPtr::new(ptr::null_mut()),
            page: AtomicPtr::new(ptr::null_mut()),
            pages: AtomicUsize::new(0),
            ctx: AtomicConstPtr::new(ptr::null()),
            referenced_pt: AtomicConstPtr::new(ptr::null()),
            shared_pt: AtomicConstPtr::new(ptr::null()),
            lock <- KMutex::init(),
            role: AtomicU8::new(PageTableRole::Independent as u8),
            policy,
        })
    }

    /// Returns a reference to the page table policy.
    #[cfg(ktest)]
    #[inline]
    pub(super) fn policy(&self) -> &T {
        &self.policy
    }

    /// Acquires `self.lock` for the duration of `f` in unit tests.
    ///
    /// # Safety-usable invariant
    ///
    /// `self.lock` is held exclusively for the entire execution of `f`.
    #[cfg(ktest)]
    pub(super) fn with_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        ksync::lock!(
            let _guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
        );
        f()
    }

    /// Returns the physical address of the root page table, or `PAddr(0)` if uninitialized or
    /// destroyed.
    #[inline]
    pub(super) fn phys(&self) -> PAddr {
        // Relaxed suffices: `phys` is set during single-threaded initialization and cleared only
        // during single-threaded destruction after all CPUs have left the aspace.
        PAddr(self.phys.load(Ordering::Relaxed))
    }

    /// Returns the physmap virtual pointer to the root page table, or null if uninitialized or
    /// destroyed.
    #[inline]
    pub(super) fn virt(&self) -> *mut AtomicU64 {
        // Relaxed suffices: written during single-threaded init and cleared under `lock` during
        // destruction.
        self.virt.load(Ordering::Relaxed)
    }

    /// Returns the context pointer associated with this page table.
    #[inline]
    pub(super) fn ctx(&self) -> *const T::Context {
        // Relaxed suffices: written once during single-threaded initialization and immutable
        // thereafter.
        self.ctx.load(Ordering::Relaxed)
    }

    /// Returns whether this page table is restricted.
    /// We do so by verifying that it was created with `init_restricted`.
    #[inline]
    pub(super) fn is_restricted(&self) -> bool {
        // Relaxed suffices: written once during single-threaded `init_*` before publication.
        T::SUPPORTS_UNIFIED && self.role.load(Ordering::Relaxed) == PageTableRole::Restricted as u8
    }

    /// Returns whether this page table is shared.
    #[inline]
    pub(super) fn is_shared(&self) -> bool {
        // Relaxed suffices: written once during single-threaded `init_*` before publication.
        T::SUPPORTS_UNIFIED && self.role.load(Ordering::Relaxed) == PageTableRole::Shared as u8
    }

    /// Returns whether this page table is unified.
    #[inline]
    pub(super) fn is_unified(&self) -> bool {
        // Relaxed suffices: written once during single-threaded `init_*` before publication.
        T::SUPPORTS_UNIFIED && self.role.load(Ordering::Relaxed) == PageTableRole::Unified as u8
    }

    /// Returns 1 for unified page tables and 0 for all other page tables. This establishes an
    /// ordering that is used when `lock` is acquired. The restricted page table lock is acquired
    /// first, and the unified page table lock is acquired afterwards.
    #[inline]
    fn lock_order(&self) -> usize {
        #[cfg(with_lock_dep)]
        {
            if self.is_unified() { 1 } else { 0 }
        }
        #[cfg(not(with_lock_dep))]
        {
            // When lockdep isn't in use the order value is ignored; skip the atomic role load.
            0
        }
    }

    /// Returns references to the `(shared, restricted)` constituent page tables if this is a
    /// unified page table, or `None` otherwise.
    ///
    /// Locking is omitted because for unified page tables both constituent page table pointers are
    /// notionally const between `init_unified` and `destroy_unified`.
    ///
    /// # Safety
    ///
    /// If `self.is_unified()`, `self` must be initialized and not yet destroyed (so both
    /// constituent page tables remain live and valid for the lifetime of `&self`).
    #[inline]
    pub(super) unsafe fn unified_constituents(&self) -> Option<(&Self, &Self)> {
        if !self.is_unified() {
            return None;
        }
        // Relaxed suffices: set once in `init_unified` and cleared only in `destroy_unified` after
        // all CPUs have left the unified aspace.
        let shared = self.shared_pt.load(Ordering::Relaxed);
        let restricted = self.referenced_pt.load(Ordering::Relaxed);
        // SAFETY: Caller guarantees that when `self.is_unified()`, `self` is initialized and not
        // yet destroyed, so `shared_pt` and `referenced_pt` point to the live constituent
        // `X86PageTable`s registered in `init_unified`.
        Some(unsafe { (&*shared, &*restricted) })
    }

    /// Accessor for the unified page table from a restricted page table when the caller already
    /// holds `self.lock` (without needing a `LockToken` reference parameter).
    ///
    /// # Safety
    ///
    /// - The caller must hold `self.lock` for at least the lifetime of the returned reference.
    /// - `self.is_restricted()` must hold.
    #[inline]
    pub(super) unsafe fn unified_pt_locked(&self) -> Option<&Self> {
        debug_assert!(self.is_restricted());
        // Relaxed suffices: `referenced_pt` on a restricted page table is mutated only while
        // holding `self.lock`, which the caller guarantees is held.
        let ptr = self.referenced_pt.load(Ordering::Relaxed);
        // SAFETY: Caller guarantees `self.is_restricted()` and that `self.lock` is held for the
        // lifetime of the returned reference. When non-null, `referenced_pt` points to the live
        // unified `X86PageTable` registered in `init_unified`, which cannot be destroyed until it
        // acquires `self.lock` and clears `referenced_pt` in `destroy_unified`.
        unsafe { ptr.as_ref() }
    }

    /// Accessor for the unified page table from a restricted page table.
    ///
    /// Requires holding `self.lock` because the unified page table pointer is set during creation
    /// of the unified page table, which happens after this restricted page table is already
    /// created.
    ///
    /// # Safety
    ///
    /// `_token` must be a lock token acquired specifically from `self.lock` (not from another
    /// `X86PageTable` instance sharing `X86PageTableLockClass<T>`), and `self.is_restricted()`
    /// must hold.
    #[inline]
    unsafe fn unified_pt<'a>(
        &self,
        _token: &'a LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Option<&'a Self> {
        debug_assert!(self.is_restricted());
        // Relaxed suffices: `referenced_pt` on a restricted page table is mutated only while
        // holding `self.lock`, which `_token` proves is held for `'a`.
        let ptr = self.referenced_pt.load(Ordering::Relaxed);
        // SAFETY: Caller guarantees `self.is_restricted()` and that `_token` proves `self.lock` is
        // held for `'a`. When non-null, `referenced_pt` points to the live unified `X86PageTable`
        // registered in `init_unified`, which cannot be destroyed until it acquires `self.lock`
        // and clears `referenced_pt` in `destroy_unified`. Tying the returned lifetime to `_token`
        // prevents the reference from outliving the lock guard.
        unsafe { ptr.as_ref() }
    }

    /// Initializes this page table directly from an existing root page table (used for the kernel
    /// page table handed off from physboot).
    ///
    /// # Safety
    ///
    /// Must be called once during single-threaded initialization before any concurrent operations,
    /// with `root_phys` naming the valid physmap-mapped boot root page table page backed by a PMM
    /// `VmPage` in `VmPageState::MMU` state, and `ctx` valid for the lifetime of this page table.
    pub(super) unsafe fn init_existing(
        &self,
        ctx: *const T::Context,
        root_phys: PAddr,
        num_pages: usize,
    ) {
        let virt = paddr_to_physmap_mut::<AtomicU64>(root_phys);
        let page = pmm::node()
            .paddr_to_page(root_phys)
            .expect("boot root page table must have a VmPage")
            .as_raw();
        // Relaxed suffices: single-threaded initialization before object publication.
        self.phys.store(root_phys.0, Ordering::Relaxed);
        self.virt.store(virt, Ordering::Relaxed);
        self.page.store(page, Ordering::Relaxed);
        self.ctx.store(ctx, Ordering::Relaxed);
        self.pages.store(num_pages, Ordering::Relaxed);
    }

    /// Initialize an empty page table, assigning the given context to it.
    ///
    /// # Safety
    ///
    /// Must be called once during single-threaded initialization before any concurrent operations,
    /// with `ctx` pointing to a live context object that outlives this page table.
    pub(super) unsafe fn init(&self, ctx: *const T::Context) -> Result<(), Status> {
        // Allocate a top level page table for the new address space.
        let page = self.allocate_page_table(true)?;

        // SAFETY: `page` was just allocated by `allocate_page_table` and is exclusively owned.
        let phys = unsafe { page.paddr() };
        let virt = paddr_to_physmap_mut::<AtomicU64>(phys);
        debug_assert_ne!(phys.0, 0);

        // Relaxed suffices: single-threaded object construction before publication.
        self.page.store(page.as_raw(), Ordering::Relaxed);
        self.phys.store(phys.0, Ordering::Relaxed);
        self.virt.store(virt, Ordering::Relaxed);
        self.ctx.store(ctx, Ordering::Relaxed);
        self.pages.store(1, Ordering::Relaxed);
        Ok(())
    }

    /// Initialize an empty page table and mark it as restricted.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::init`].
    pub(super) unsafe fn init_restricted(&self, ctx: *const T::Context) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.init(ctx)? };
        // Relaxed suffices: single-threaded object construction before publication.
        self.role.store(PageTableRole::Restricted as u8, Ordering::Relaxed);
        Ok(())
    }

    /// Initialize a page table, assign the given context, and prepopulate the top level page table
    /// entries.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::init`], and `size > 0`.
    pub(super) unsafe fn init_shared(
        &self,
        ctx: *const T::Context,
        base: VAddr,
        size: usize,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.init(ctx)? };
        // Relaxed suffices: single-threaded object construction before publication.
        self.role.store(PageTableRole::Shared as u8, Ordering::Relaxed);

        let top = self.policy.top_level();
        let start = Self::vaddr_to_index(top, base);
        let end = Self::vaddr_to_index(top, VAddr(base.0.wrapping_add(size).wrapping_sub(1)));
        let flags = self.policy.intermediate_flags();
        // SAFETY: `self.init` just allocated and zeroed `self.virt()` as a valid 4 KiB-aligned
        // `NO_OF_PT_ENTRIES`-entry top-level page table.
        let virt = unsafe { Self::table_from_ptr(self.virt()) };
        // SAFETY: `self.init` just populated `self.page`.
        let root_page = unsafe { self.page_unchecked() };

        // Index directly rather than slicing `&virt[start..=end]`, which panics if `start > end`.
        #[allow(clippy::needless_range_loop)]
        for i in start..=end {
            let result = self.allocate_page_table(true)?;
            // Relaxed suffices: single-threaded object construction before publication.
            let pages = self.pages.load(Ordering::Relaxed);
            self.pages.store(pages + 1, Ordering::Relaxed);
            // SAFETY: `result` is an exclusively owned freshly zeroed page table page.
            let paddr = unsafe { result.paddr().0 as u64 };
            // Release orders zeroing of the newly allocated child page table before publishing
            // its physical address into the root PML4 entry.
            virt[i].store(paddr | flags | X86_MMU_PG_P, Ordering::Release);
            // SAFETY: Single-threaded initialization owns `root_page`.
            unsafe { add_page_num_mappings(root_page, 1) };
        }
        Ok(())
    }

    /// Initialize a page table, assign the given context, and set it up as a unified page table
    /// with entries from the given page tables.
    ///
    /// The shared and restricted page tables must satisfy the following requirements:
    /// 1) The shared page table must have only `is_shared()` true.
    /// 2) The restricted page table must have only `is_restricted()` true.
    /// 3) Both the shared and restricted page tables must have been initialized prior to this call.
    ///
    /// # Safety
    ///
    /// - Same preconditions as [`Self::init`].
    /// - `shared` and `restricted` must have been initialized with `Shared` (`init_shared`) and
    ///   `Restricted` (`init_restricted`) roles respectively and not yet destroyed.
    /// - Their ranges must have `shared_size > 0`, `restricted_size > 0`, and non-overlapping PML4
    ///   entries with `restricted_end < shared_start`.
    /// - `restricted` must not already be attached to another unified page table and must have no
    ///   present PML4 entries in its range.
    /// - `shared` and `restricted` must remain live and undestroyed until after `self.destroy()`
    ///   completes.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn init_unified(
        &self,
        ctx: *const T::Context,
        shared: &Self,
        shared_base: VAddr,
        shared_size: usize,
        restricted: &Self,
        restricted_base: VAddr,
        restricted_size: usize,
    ) -> Result<(), Status> {
        debug_assert!(restricted.is_restricted());
        debug_assert!(shared.is_shared());
        // Validate that the shared and restricted page tables do not overlap and do not share a
        // PML4 entry.
        let top = self.policy.top_level();
        let restricted_start = Self::vaddr_to_index(top, restricted_base);
        let restricted_end = Self::vaddr_to_index(
            top,
            VAddr(restricted_base.0.wrapping_add(restricted_size).wrapping_sub(1)),
        );
        let shared_start = Self::vaddr_to_index(top, shared_base);
        let shared_end = Self::vaddr_to_index(
            top,
            VAddr(shared_base.0.wrapping_add(shared_size).wrapping_sub(1)),
        );
        debug_assert!(restricted_end < shared_start);

        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.init(ctx)? };
        // Relaxed suffices: single-threaded object construction before publication.
        self.role.store(PageTableRole::Unified as u8, Ordering::Relaxed);

        // Validate the restricted page table and set its metadata.
        {
            ksync::lock!(
                let mut guard =
                    restricted.lock_lock_policy_with::<MutexOrderedPolicy>(restricted.lock_order())
            );
            // Relaxed suffices: protected by `restricted.lock`.
            debug_assert!(restricted.referenced_pt.load(Ordering::Relaxed).is_null());

            // Assert that there are no entries in the restricted page table.
            if cfg!(debug_assertions) {
                // SAFETY: `restricted` is initialized and locked by `guard`, so `restricted.virt()`
                // points to a valid `NO_OF_PT_ENTRIES`-entry PML4 table.
                let restricted_virt = unsafe { Self::table_from_ptr(restricted.virt()) };
                // Index directly rather than slicing `&restricted_virt[...]`, which panics if
                // `restricted_start > restricted_end`.
                #[allow(clippy::needless_range_loop)]
                for i in restricted_start..=restricted_end {
                    // Relaxed suffices: protected by `restricted.lock`.
                    debug_assert!(!is_page_present(restricted_virt[i].load(Ordering::Relaxed)));
                }
            }

            // Relaxed suffices: protected by `restricted.lock`.
            restricted.referenced_pt.store(ptr::from_ref(self), Ordering::Relaxed);
            *guard.as_mut().fields_mut().num_references += 1;
        }

        // Copy all mappings from the shared page table and set its metadata.
        {
            ksync::lock!(
                let mut guard =
                    shared.lock_lock_policy_with::<MutexOrderedPolicy>(shared.lock_order())
            );
            // SAFETY: `shared` is initialized and locked by `guard`, and `self.init` just
            // initialized `self.virt()`, so both point to valid `NO_OF_PT_ENTRIES`-entry PML4
            // tables.
            let shared_virt = unsafe { Self::table_from_ptr(shared.virt()) };
            // SAFETY: Same as above for `self.virt()`.
            let virt = unsafe { Self::table_from_ptr(self.virt()) };
            // Relaxed suffices: protected by `shared.lock`.
            debug_assert!(shared.referenced_pt.load(Ordering::Relaxed).is_null());

            // Set up the PML4 so we capture any mappings created prior to creation of this unified
            // page table.
            for i in shared_start..=shared_end {
                // Relaxed load suffices under `shared.lock`; Release store publishes the copied
                // entry to hardware walkers.
                let curr_entry = shared_virt[i].load(Ordering::Relaxed);
                if is_page_present(curr_entry) {
                    virt[i].store(curr_entry, Ordering::Release);
                }
            }
            *guard.as_mut().fields_mut().num_references += 1;
        }

        // Update this page table's bookkeeping.
        {
            ksync::lock!(
                let _guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // Relaxed suffices: protected by `self.lock`.
            self.referenced_pt.store(ptr::from_ref(restricted), Ordering::Relaxed);
            self.shared_pt.store(ptr::from_ref(shared), Ordering::Relaxed);
        }
        Ok(())
    }

    /// Maps `phys` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - Every physical address in `phys` must be a valid physical page suitable for mapping with
    ///   `mmu_flags` in this page table.
    /// - `phys.len() * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + phys.len() * page::SIZE)` must lie within this page table's own
    ///   non-aliased policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies).
    pub(super) unsafe fn map_pages(
        &self,
        vaddr: VAddr,
        phys: &[PAddr],
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.policy.check_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }
        for &pa in phys {
            if !self.policy.check_paddr(pa) {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
        }
        if phys.is_empty() {
            return Ok(());
        }

        if !self.policy.allowed_flags(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        let mut cursor = MappingCursor::new(phys, page::SIZE, vaddr);
        // SAFETY: Caller guarantees `self` is initialized and non-unified with `tlb_invalidate`
        // preconditions satisfied, `vaddr` and every physical address in `phys` were validated
        // above, and `cursor`'s range lies within `self`'s own non-aliased policy-valid bounds.
        unsafe { self.map_cursor(&mut cursor, mmu_flags, existing_action) }
    }

    /// Maps `count` contiguous pages starting at `paddr` to `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within this page table's own non-aliased
    ///   policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies).
    /// - The contiguous physical range `[paddr, paddr + count * page::SIZE)` must either be valid
    ///   physical pages suitable for mapping with `mmu_flags` in this page table, or (for tests
    ///   exercising large/huge-page PTE construction without owning gigabytes of RAM) an unowned
    ///   synthetic `check_paddr`-valid range on an inactive table never loaded into hardware
    ///   (`CR3`/`EPTP`/`VMCB.n_cr3`), never passed to 4-KiB `PtL` `harvest_accessed`, and unmapped
    ///   only with `ARCH_UNMAP_OPTION_NONE`.
    pub(super) unsafe fn map_pages_contiguous(
        &self,
        vaddr: VAddr,
        paddr: PAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.policy.check_paddr(paddr) {
            return Err(Status::INVALID_ARGS);
        }
        if !self.policy.check_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }
        if count == 0 {
            return Ok(());
        }

        if !self.policy.allowed_flags(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        let paddrs = [paddr];
        let mut cursor = MappingCursor::new(&paddrs, count * page::SIZE, vaddr);
        // SAFETY: Caller guarantees `self` is initialized and non-unified with `tlb_invalidate`
        // preconditions satisfied, `vaddr` and `paddr` were validated above, and `cursor`'s range
        // lies within `self`'s own non-aliased policy-valid bounds.
        unsafe { self.map_cursor(&mut cursor, mmu_flags, ExistingEntryAction::Error) }
    }

    /// Maps the physical pages described by `cursor` under `self.lock`, rolling back any partial
    /// mappings if an error occurs.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - `cursor` must be non-empty, with every virtual and physical address in its range valid
    ///   within `self`'s own non-aliased policy-valid bounds (canonical for host MMU policies, or
    ///   unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies) and either valid
    ///   physical pages suitable for mapping with `mmu_flags` or an inactive-table test range
    ///   satisfying [`Self::map_pages_contiguous`]'s synthetic-address preconditions.
    unsafe fn map_cursor(
        &self,
        cursor: &mut MappingCursor<'_>,
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        stack_pin_init!(let deferred_frees = DeferredPageFreeList::new());
        let status = {
            ksync::lock!(
                let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // SAFETY: Caller guarantees `self` is initialized and not destroyed, and `self.lock`
            // keeps `self.virt()` mapped as a valid `NO_OF_PT_ENTRIES`-entry physmap root table.
            let table = unsafe { Self::table_from_ptr(self.virt()) };
            // SAFETY: `guard.token()` belongs specifically to `self.lock`, and caller guarantees
            // `PageTablePolicy::tlb_invalidate` preconditions for `self`.
            let mut cm =
                unsafe { ConsistencyManager::new(self, guard.token(), deferred_frees.as_mut()) };
            // SAFETY: Caller guarantees `self` is initialized and non-unified with `cursor`'s range
            // within its own non-aliased policy-valid bounds, `table` is its 512-entry physmap
            // root table, and `guard.token()` belongs specifically to `self.lock`.
            let (status, lower_mapped) = unsafe {
                self.add_mapping(
                    table,
                    mmu_flags,
                    self.policy.top_level(),
                    existing_action,
                    cursor,
                    &mut cm,
                    guard.token(),
                )
            };
            // SAFETY: `self.lock` is held and `self.page` is valid while `self` is initialized.
            unsafe { add_page_num_mappings(self.page_unchecked(), lower_mapped) };
            if status.is_err() {
                core::hint::cold_path();
                let mut unmap_cursor = cursor.processed_range();
                if unmap_cursor.size() > 0 {
                    // SAFETY: `unmap_cursor` is a subrange of the caller's validated range,
                    // `ARCH_UNMAP_OPTION_NONE` does not harvest accessed bits, `table` is `self`'s
                    // root table, and `guard.token()` belongs specifically to `self.lock`.
                    let (unmap_status, unmapped) = unsafe {
                        self.remove_mapping(
                            table,
                            self.policy.top_level(),
                            ARCH_UNMAP_OPTION_NONE,
                            CheckForEmptyPt::Yes,
                            &mut unmap_cursor,
                            &mut cm,
                            guard.token(),
                        )
                    };
                    debug_assert!(unmap_status.is_ok());
                    // SAFETY: `self.lock` is held and `self.page` is valid.
                    unsafe { sub_page_num_mappings(self.page_unchecked(), unmapped) };
                }
            }
            status
        };
        if let Err(err) = status {
            core::hint::cold_path();
            dprintf!(SPEW, "Add mapping failed with err={}\n", err.into_raw());
            return Err(err);
        }
        debug_assert_eq!(cursor.size(), 0);
        Ok(())
    }

    /// Unmaps `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within this page table's own non-aliased
    ///   policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies).
    /// - If `(enlarge & ARCH_UNMAP_OPTION_HARVEST) != 0`, every mapped RAM `VmPage` in
    ///   `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO in `VmPageState::OBJECT`
    ///   state.
    pub(super) unsafe fn unmap_pages(
        &self,
        vaddr: VAddr,
        count: usize,
        enlarge: ArchUnmapOptions,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.policy.check_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }
        if count == 0 {
            return Ok(());
        }

        let mut cursor = VirtualAddressCursor::new(vaddr, count * page::SIZE);

        stack_pin_init!(let deferred_frees = DeferredPageFreeList::new());
        let status = {
            ksync::lock!(
                let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // SAFETY: Caller guarantees `self` is initialized and not destroyed, and `self.lock`
            // keeps `self.virt()` mapped as a valid `NO_OF_PT_ENTRIES`-entry physmap root table.
            let table = unsafe { Self::table_from_ptr(self.virt()) };
            // SAFETY: `guard.token()` belongs specifically to `self.lock`, and caller guarantees
            // `PageTablePolicy::tlb_invalidate` preconditions for `self`.
            let mut cm =
                unsafe { ConsistencyManager::new(self, guard.token(), deferred_frees.as_mut()) };
            // SAFETY: Caller guarantees `self` is initialized and non-unified with `[vaddr, ...)`
            // within its own non-aliased policy-valid bounds (and VMO `OBJECT` ownership when
            // harvesting), `table` is its 512-entry physmap root table, and `guard.token()`
            // belongs specifically to `self.lock`.
            let (status, lower_unmapped) = unsafe {
                self.remove_mapping(
                    table,
                    self.policy.top_level(),
                    enlarge,
                    CheckForEmptyPt::No,
                    &mut cursor,
                    &mut cm,
                    guard.token(),
                )
            };
            // SAFETY: `self.lock` is held and `self.page` is valid while `self` is initialized.
            unsafe { sub_page_num_mappings(self.page_unchecked(), lower_unmapped) };
            status
        };
        debug_assert!(cursor.size() == 0 || status.is_err());

        status
    }

    /// Updates permissions on `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within this page table's own non-aliased
    ///   policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies), and `mmu_flags` must be
    ///   valid for all present mappings in that range.
    pub(super) unsafe fn protect_pages(
        &self,
        vaddr: VAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.policy.check_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }
        if count == 0 {
            return Ok(());
        }

        if !self.policy.allowed_flags(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        let mut cursor = VirtualAddressCursor::new(vaddr, count * page::SIZE);
        stack_pin_init!(let deferred_frees = DeferredPageFreeList::new());
        {
            ksync::lock!(
                let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // SAFETY: Caller guarantees `self` is initialized and not destroyed, and `self.lock`
            // keeps `self.virt()` mapped as a valid `NO_OF_PT_ENTRIES`-entry physmap root table.
            let table = unsafe { Self::table_from_ptr(self.virt()) };
            // SAFETY: `guard.token()` belongs specifically to `self.lock`, and caller guarantees
            // `PageTablePolicy::tlb_invalidate` preconditions for `self`.
            let mut cm =
                unsafe { ConsistencyManager::new(self, guard.token(), deferred_frees.as_mut()) };
            // SAFETY: Caller guarantees `self` is initialized and non-unified with `[vaddr, ...)`
            // within its own non-aliased policy-valid bounds, `table` is its 512-entry physmap
            // root table, and `guard.token()` belongs specifically to `self.lock`.
            unsafe {
                self.update_mapping(
                    table,
                    mmu_flags,
                    self.policy.top_level(),
                    &mut cursor,
                    &mut cm,
                    guard.token(),
                )?;
            }
        }
        debug_assert_eq!(cursor.size(), 0);
        Ok(())
    }

    /// Queries the physical address and/or MMU flags mapped at `vaddr`.
    ///
    /// # Safety
    ///
    /// `self` must not be a unified page table (`!self.is_unified()`), and when `self.virt()` is
    /// non-null, `vaddr` must lie within this page table's own non-aliased virtual address range
    /// (so walking `vaddr` does not traverse PML4 entries aliased from another page table such as
    /// the kernel upper half).
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(())`, every `Some` `MaybeUninit` out-parameter (`out_paddr` and/or
    /// `out_flags`) has been initialized with the queried value (so callers may safely call
    /// `MaybeUninit::assume_init`).
    pub(super) unsafe fn query_vaddr(
        &self,
        vaddr: VAddr,
        out_paddr: Option<&mut MaybeUninit<PAddr>>,
        out_flags: Option<&mut MaybeUninit<ArchMmuFlags>>,
    ) -> Result<(), Status> {
        self.canary.assert();

        ksync::lock!(
            let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
        );
        let virt = self.virt();
        debug_assert!(!virt.is_null());
        if virt.is_null() {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        // SAFETY: `virt` was just checked non-null so `self` is initialized, and `self.lock` keeps
        // the `NO_OF_PT_ENTRIES`-entry physmap root table mapped.
        let table = unsafe { Self::table_from_ptr(virt) };

        // SAFETY: `self` is initialized, caller guarantees `!self.is_unified()` and `vaddr` within
        // `self`'s own non-aliased range, and `guard.token()` belongs specifically to `self.lock`.
        let (ret_level, last_valid_entry) =
            unsafe { self.get_mapping(table, vaddr, self.policy.top_level(), guard.token()) }?;

        // Relaxed suffices: `self.lock` serializes all software PTE writes; atomic load prevents
        // data races with concurrent hardware A/D updates.
        let pte_val = last_valid_entry.load(Ordering::Relaxed);

        // Based on the return level, parse the page table entry.
        if let Some(paddr) = out_paddr {
            let pa = match ret_level {
                PageTableLevel::PdpL => {
                    // 1GB page
                    PAddr(
                        Self::paddr_from_pte(PageTableLevel::PdpL, pte_val).0
                            | (vaddr.0 & PAGE_OFFSET_MASK_HUGE),
                    )
                }
                PageTableLevel::PdL => {
                    // 2MB page
                    PAddr(
                        Self::paddr_from_pte(PageTableLevel::PdL, pte_val).0
                            | (vaddr.0 & PAGE_OFFSET_MASK_LARGE),
                    )
                }
                PageTableLevel::PtL => {
                    // 4K page
                    PAddr(
                        Self::paddr_from_pte(PageTableLevel::PtL, pte_val).0
                            | (vaddr.0 & PAGE_OFFSET_MASK_4KB),
                    )
                }
                PageTableLevel::Pml4L => panic_query_unhandled_level(),
            };
            paddr.write(pa);
        }

        // Converting arch-specific flags to mmu flags.
        if let Some(mmu_flags) = out_flags {
            mmu_flags.write(self.policy.pt_flags_to_mmu_flags(pte_val, ret_level));
        }

        Ok(())
    }

    /// Harvests accessed flags across `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified page table, and
    ///   must satisfy [`PageTablePolicy::tlb_invalidate`]'s context and hardware preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within this page table's own non-aliased
    ///   policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies).
    /// - Every 4-KiB (`PtL`) leaf RAM `VmPage` mapped in `[vaddr, vaddr + count * page::SIZE)`
    ///   must be owned by a VMO in `VmPageState::OBJECT` state (large `PdL`/`PdpL` leaf entries
    ///   only clear hardware accessed bits in place without invoking `PageQueues::mark_accessed`).
    pub(super) unsafe fn harvest_accessed(
        &self,
        vaddr: VAddr,
        count: usize,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.policy.check_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }
        if count == 0 {
            return Ok(());
        }

        let mut cursor = VirtualAddressCursor::new(vaddr, count * page::SIZE);
        stack_pin_init!(let deferred_frees = DeferredPageFreeList::new());
        {
            ksync::lock!(
                let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // SAFETY: Caller guarantees `self` is initialized and not destroyed, and `self.lock`
            // keeps `self.virt()` mapped as a valid `NO_OF_PT_ENTRIES`-entry physmap root table.
            let table = unsafe { Self::table_from_ptr(self.virt()) };
            // SAFETY: `guard.token()` belongs specifically to `self.lock`, and caller guarantees
            // `PageTablePolicy::tlb_invalidate` preconditions for `self`.
            let mut cm =
                unsafe { ConsistencyManager::new(self, guard.token(), deferred_frees.as_mut()) };
            // SAFETY: Caller guarantees `self` is initialized and non-unified with `[vaddr, ...)`
            // within its own non-aliased policy-valid bounds and VMO `OBJECT` ownership of mapped
            // 4-KiB (`PtL`) leaf RAM pages, `table` is its 512-entry physmap root table, and
            // `guard.token()` belongs specifically to `self.lock`.
            unsafe {
                self.harvest_mapping(
                    table,
                    non_terminal_action,
                    terminal_action,
                    self.policy.top_level(),
                    &mut cursor,
                    &mut cm,
                    guard.token(),
                );
            }
        }
        debug_assert_eq!(cursor.size(), 0);
        Ok(())
    }

    /// Calls `destroy_unified` if this is a unified page table and `destroy_individual` if it is
    /// not.
    ///
    /// # Safety
    ///
    /// - Must be called at most once after initialization on `Shared` or `Unified` page tables.
    /// - If `self.is_shared()`, `(base, size)` must match the non-empty (`size > 0`) range passed
    ///   to `Self::init_shared`.
    /// - No other operations may execute concurrently on this page table, no CPU may be actively
    ///   using it, any unified page tables referencing this page table must already be destroyed,
    ///   and if this is a unified page table its constituent shared and restricted page tables
    ///   must still be live.
    pub(super) unsafe fn destroy(&self, base: VAddr, size: usize) {
        self.canary.assert();
        if self.is_unified() {
            // SAFETY: Caller guarantees at-most-once unified teardown ordering and constituent
            // liveness.
            unsafe { self.destroy_unified() };
        } else {
            // SAFETY: Caller guarantees exclusive teardown (at most once on `Shared` tables) of
            // this non-unified page table and that `(base, size)` matches `Self::init_shared` when
            // `self.is_shared()`.
            unsafe { self.destroy_individual(base, size) };
        }
    }

    /// Invokes a test-provided page allocation callback out of line from
    /// [`Self::allocate_page_table`].
    ///
    /// # Safety
    ///
    /// `alloc_fn` must satisfy [`Self::new_init`]'s PMM page-allocation contract.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_page_with_test_fn(alloc_fn: PageAllocFn) -> Result<VmPagePtr, Status> {
        let mut page: *mut VmPage = ptr::null_mut();
        let mut paddr = PAddr(0);
        // SAFETY: Caller guarantees `alloc_fn` is safe to invoke under `self.lock` with valid
        // non-overlapping `page`/`paddr` slots.
        unsafe { alloc_fn(0, &mut page, &mut paddr) }?;
        // SAFETY: `alloc_fn` returned `Ok(())`, so `X86PageTable::new_init`'s `# Safety` contract
        // guarantees `page` is a non-null, freshly allocated, exclusively owned, non-loaned PMM
        // `VmPage` in `VmPageState::ALLOC` state.
        Ok(unsafe { VmPagePtr::from_raw_unchecked(page) })
    }

    /// Allocates a single page table page and initializes its MMU metadata (and optionally zeroes
    /// the page contents).
    fn allocate_page_table(&self, zero: bool) -> Result<VmPagePtr, Status> {
        // The default allocation routine is `pmm::node().alloc_page` so test and explicitly call
        // it to avoid any unnecessary indirect function calls.
        let result = match self.test_page_alloc_func {
            None => pmm::node().alloc_page(0),
            // SAFETY: `X86PageTable::new_init`'s `# Safety` contract guarantees
            // `test_page_alloc_func` satisfies the PMM page-allocation contract.
            Some(alloc_fn) => unsafe { Self::alloc_page_with_test_fn(alloc_fn) },
        };
        let p = match result {
            Ok(p) => p,
            Err(err) => {
                core::hint::cold_path();
                return Err(err);
            }
        };
        // SAFETY: `p` was just allocated and is exclusively owned by this page table.
        unsafe {
            p.set_state(VmPageState::MMU);
            p.set_num_mappings(0);

            if zero {
                zero_page(paddr_to_physmap(p.paddr()));
            }
        }
        Ok(p)
    }

    /// Returns the root `VmPagePtr`, assuming `self.page` is non-null.
    ///
    /// # Safety
    ///
    /// `self.page` must be non-null (i.e., initialized and not yet freed).
    #[inline]
    unsafe fn page_unchecked(&self) -> VmPagePtr {
        // Relaxed suffices: written during single-threaded init and cleared under `self.lock`.
        let ptr = self.page.load(Ordering::Relaxed);
        debug_assert!(!ptr.is_null());
        // SAFETY: Caller guarantees `self.page` is non-null and valid.
        unsafe { VmPagePtr::from_raw_unchecked(ptr) }
    }

    /// Converts a non-null physmap page table pointer into a shared array reference.
    ///
    /// # Safety
    ///
    /// `ptr` must be non-null, 8-byte aligned, have valid read/write provenance for atomic
    /// accesses across all `NO_OF_PT_ENTRIES` entries, and point to a live, initialized
    /// `NO_OF_PT_ENTRIES`-entry physmap page table page that remains mapped for `'a`.
    #[inline(always)]
    unsafe fn table_from_ptr<'a>(ptr: *mut AtomicU64) -> &'a PageTableEntries {
        debug_assert!(!ptr.is_null());
        // SAFETY: Caller guarantees `ptr` is non-null, 8-byte aligned, has valid read/write
        // provenance for atomic accesses across all `NO_OF_PT_ENTRIES` entries, and points to a
        // live, initialized `NO_OF_PT_ENTRIES`-entry physmap page table page for `'a`.
        unsafe { &*ptr.cast::<PageTableEntries>() }
    }

    /// Given a present non-large page table entry, returns a shared reference to the next page
    /// table one level down.
    ///
    /// # Safety
    ///
    /// `entry` must be a present, non-large entry owned by `self` whose physical frame
    /// (`entry & X86_PG_FRAME`) names a live, initialized, physmap-mapped `NO_OF_PT_ENTRIES`-entry
    /// page table page that remains mapped for `'a` (e.g. while `self.lock` is held).
    #[inline]
    unsafe fn get_next_table_from_entry<'a>(entry: Pte) -> &'a PageTableEntries {
        debug_assert!(is_page_present(entry) && !is_large_page(entry));
        let ptr = paddr_to_physmap_mut::<AtomicU64>(PAddr((entry & X86_PG_FRAME) as usize));
        // SAFETY: Caller guarantees `entry & X86_PG_FRAME` names a live, initialized,
        // 4 KiB-aligned (hence 8-byte-aligned), `NO_OF_PT_ENTRIES`-entry physmap page table page
        // for `'a`.
        unsafe { Self::table_from_ptr(ptr) }
    }

    /// Return the page size for this level.
    #[inline]
    fn page_size(level: PageTableLevel) -> usize {
        match level {
            PageTableLevel::PtL => 1usize << PT_SHIFT,
            PageTableLevel::PdL => 1usize << PD_SHIFT,
            PageTableLevel::PdpL => 1usize << PDP_SHIFT,
            PageTableLevel::Pml4L => 1usize << PML4_SHIFT,
        }
    }

    /// Whether an address is aligned to the page size of this level.
    #[inline]
    fn page_aligned(level: PageTableLevel, addr: usize) -> bool {
        (addr & (Self::page_size(level) - 1)) == 0
    }

    /// Extract the index needed for finding `vaddr` for the given level.
    #[inline]
    pub(super) const fn vaddr_to_index(level: PageTableLevel, vaddr: VAddr) -> usize {
        let shift = match level {
            PageTableLevel::Pml4L => PML4_SHIFT,
            PageTableLevel::PdpL => PDP_SHIFT,
            PageTableLevel::PdL => PD_SHIFT,
            PageTableLevel::PtL => PT_SHIFT,
        };
        (vaddr.0 >> shift) & ((1usize << ADDR_OFFSET) - 1)
    }

    /// Convert a PTE to a physical address.
    #[inline]
    fn paddr_from_pte(level: PageTableLevel, pte: Pte) -> PAddr {
        debug_assert!(is_page_present(pte));

        let pa = match level {
            PageTableLevel::PdpL => pte & X86_HUGE_PAGE_FRAME,
            PageTableLevel::PdL => pte & X86_LARGE_PAGE_FRAME,
            PageTableLevel::PtL => pte & X86_PG_FRAME,
            PageTableLevel::Pml4L => panic_paddr_from_pte_pml4(),
        };

        PAddr(pa as usize)
    }

    /// Returns the page table level immediately below `level`.
    #[inline]
    fn lower_level(level: PageTableLevel) -> PageTableLevel {
        match level {
            PageTableLevel::Pml4L => PageTableLevel::PdpL,
            PageTableLevel::PdpL => PageTableLevel::PdL,
            PageTableLevel::PdL => PageTableLevel::PtL,
            PageTableLevel::PtL => unreachable!("lower_level(PtL)"),
        }
    }

    /// Mirrors a newly allocated restricted PML4 entry into the associated unified page table (if
    /// any), flushing the consistency manager while the unified lock is held.
    ///
    /// # Safety
    ///
    /// - `self.is_restricted()` must hold, and `token` must be a lock token acquired specifically
    ///   from `self.lock`.
    /// - `index < NO_OF_PT_ENTRIES`, `vaddr` must be valid for `T`'s
    ///   [`PageTablePolicy::tlb_invalidate`] contract, `pt_val` must be the previous non-present
    ///   PML4 entry value at `index`, `table_paddr` must be the physical address of a newly
    ///   allocated child page table page, and `cm` must be bound to `self`.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn update_unified_pml4_entry(
        &self,
        index: usize,
        vaddr: VAddr,
        pt_val: Pte,
        table_paddr: PAddr,
        interm_flags: IntermediatePtFlags,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        // SAFETY: Caller guarantees `self.is_restricted()` and that `token` belongs specifically
        // to `self.lock`.
        let Some(referenced_pt) = (unsafe { self.unified_pt(token) }) else {
            return;
        };
        ksync::lock!(
            let ref_guard = referenced_pt
                .lock_lock_policy_with::<MutexOrderedPolicy>(referenced_pt.lock_order())
        );
        // SAFETY: `referenced_pt` is a live unified page table locked by `ref_guard`, so
        // `referenced_pt.virt()` points to its valid `NO_OF_PT_ENTRIES`-entry PML4 table.
        let referenced_table = unsafe { Self::table_from_ptr(referenced_pt.virt()) };
        let referenced_entry = &referenced_table[index];
        // Relaxed suffices: both locks are held.
        debug_assert!(Self::check_equal_ignore_flags(
            referenced_entry.load(Ordering::Relaxed),
            pt_val,
        ));

        // The cm can be used here, despite technically being for a different pt,
        // since the unified PT has the same virtual addresses, and has its tlb
        // invalidated whenever this has its tlb invalidated. The only requirement
        // here is that we must ensure this happens *before* the lock of
        // `referenced_pt` is dropped, meaning we do an extra `force_flush`.
        // In practice we are transitioning an entry from !present->present, which
        // does not require a TLB invalidation, so the `force_flush` will be a
        // no-op anyway.
        // SAFETY: `referenced_entry` resides in `referenced_pt`'s mapped physmap PML4, `vaddr` is
        // policy-valid per caller, and `ref_guard.token()` belongs specifically to
        // `referenced_pt.lock`.
        unsafe {
            referenced_pt.update_entry(
                cm,
                PageTableLevel::Pml4L,
                vaddr,
                referenced_entry,
                table_paddr,
                interm_flags,
                /*exact_flags=*/ false,
                ref_guard.token(),
            );
            add_page_num_mappings(referenced_pt.page_unchecked(), 1);
        }
        cm.force_flush();
    }

    /// Unmaps the corresponding PML4 entry from the associated unified page table (if any) after
    /// unmapping it from a restricted page table, flushing the consistency manager while the
    /// unified lock is held.
    ///
    /// # Safety
    ///
    /// - `self.is_restricted()` must hold, and `token` must be a lock token acquired specifically
    ///   from `self.lock`.
    /// - `index < NO_OF_PT_ENTRIES`, `unmap_vaddr` must be valid for `T`'s
    ///   [`PageTablePolicy::tlb_invalidate`] contract, `pt_val` must be the previous present PML4
    ///   entry value at `index`, and `cm` must be bound to `self`.
    #[cold]
    #[inline(never)]
    unsafe fn unmap_unified_pml4_entry(
        &self,
        index: usize,
        unmap_vaddr: VAddr,
        pt_val: Pte,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        // SAFETY: Caller guarantees `self.is_restricted()` and that `token` belongs specifically
        // to `self.lock`.
        let Some(referenced_pt) = (unsafe { self.unified_pt(token) }) else {
            return;
        };
        ksync::lock!(
            let ref_guard = referenced_pt
                .lock_lock_policy_with::<MutexOrderedPolicy>(referenced_pt.lock_order())
        );
        // SAFETY: `referenced_pt` is a live unified page table locked by `ref_guard`, so
        // `referenced_pt.virt()` points to its valid `NO_OF_PT_ENTRIES`-entry PML4 table.
        let referenced_table = unsafe { Self::table_from_ptr(referenced_pt.virt()) };
        let referenced_entry = &referenced_table[index];
        // Relaxed suffices: both locks are held.
        debug_assert!(Self::check_equal_ignore_flags(
            referenced_entry.load(Ordering::Relaxed),
            pt_val,
        ));

        // The cm can be used here, despite technically being for a different pt, since the unified
        // PT has the same virtual addresses, and has its tlb invalidated whenever this has its tlb
        // invalidated. The only requirement here is that we must ensure this happens *before* the
        // lock of `referenced_pt` is dropped, meaning we do an extra `force_flush`.
        // The `unmap_entry` of `self` was ordered prior so that our `force_flush` here also
        // performs the invalidate of that update, potentially resulting in no further invalidations
        // being needed on `self` either, making this ordering a potential performance optimization.
        // SAFETY: `referenced_entry` resides in `referenced_pt`'s mapped physmap PML4,
        // `unmap_vaddr` is policy-valid per caller, and `ref_guard.token()` belongs specifically to
        // `referenced_pt.lock`.
        unsafe {
            referenced_pt.unmap_entry(
                cm,
                PageTableLevel::Pml4L,
                unmap_vaddr,
                referenced_entry,
                ref_guard.token(),
            );
            sub_page_num_mappings(referenced_pt.page_unchecked(), 1);
        }
        cm.force_flush();
    }

    /// Creates mappings for the range specified by `cursor`.
    ///
    /// `level` must be `top_level()` when invoked from external code.
    ///
    /// - `table`: The current paging structure's entries.
    /// - `mmu_flags`: MMU flags describing attributes of the mapping.
    /// - `level`: Page table level at which `table` is located.
    /// - `existing_action`: Action to take if a mapping is already present.
    /// - `cursor`: A cursor describing the range of address space to act on.
    /// - `cm`: Object to manage consistency of page table entries and TLB invalidations.
    ///
    /// Returns both a status and how many new mappings were installed in `table`. If the new
    /// mapping count is non-zero, regardless of the error value, the `num_mappings` field in the
    /// page must be updated by the caller.
    ///
    /// # Safety
    ///
    /// - `table` must be a live physmap page table page owned by `self` at `level` that remains
    ///   mapped while `self.lock` is held.
    /// - `token` must be a lock token acquired specifically from `self.lock`.
    /// - `self` must be initialized and non-unified, `cursor`'s range must lie within `self`'s
    ///   own non-aliased policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies), and `cm` must be bound to
    ///   `self`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn add_mapping(
        &self,
        table: &PageTableEntries,
        mmu_flags: ArchMmuFlags,
        level: PageTableLevel,
        existing_action: ExistingEntryAction,
        cursor: &mut MappingCursor<'_>,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> (Result<(), Status>, u32) {
        debug_assert!(self.policy.check_vaddr(cursor.vaddr()));
        debug_assert!(self.policy.check_paddr(cursor.paddr()));
        // Unified page tables should never be mapping entries directly; rather, their constituent
        // page tables should be mapping entries on their behalf.
        debug_assert!(!self.is_unified());

        if level == PageTableLevel::PtL {
            // SAFETY: Preconditions forwarded from caller (`table` is a valid `PtL` page).
            return unsafe {
                self.add_mapping_l0(table, mmu_flags, existing_action, cursor, cm, token)
            };
        }
        let lower = Self::lower_level(level);
        let mut mapped: u32 = 0;

        let interm_flags = self.policy.intermediate_flags();
        let term_flags = self.policy.terminal_flags(level, mmu_flags);

        let ps = Self::page_size(level);
        let level_supports_large_pages = self.policy.supports_page_size(level);
        let mut index = Self::vaddr_to_index(level, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let mut pt_val = e.load(Ordering::Relaxed);

            // See if there's a large page in our way.
            if is_page_present(pt_val) && is_large_page(pt_val) {
                if existing_action == ExistingEntryAction::Error {
                    core::hint::cold_path();
                    return (Err(Status::ALREADY_EXISTS), mapped);
                }
                cursor.consume(ps);
                index += 1;
                continue;
            }

            // Check if this is a candidate for a new large page.
            if level_supports_large_pages
                && !is_page_present(pt_val)
                && ((cursor.vaddr().0 | cursor.paddr().0) & (ps - 1)) == 0
                && cursor.page_remaining() >= ps
            {
                // SAFETY: `e` resides in `table` (a mapped physmap page owned by `self` while
                // `self.lock` is held) and `token` belongs specifically to `self.lock`.
                unsafe {
                    self.update_entry(
                        cm,
                        level,
                        cursor.vaddr(),
                        e,
                        cursor.paddr(),
                        term_flags | X86_MMU_PG_PS,
                        /*exact_flags=*/ false,
                        token,
                    );
                }
                mapped += 1;
                cursor.consume(ps);
            } else {
                // See if we need to create a new table.
                if !is_page_present(pt_val) {
                    // We should never need to do this in a shared PML4.
                    if level == PageTableLevel::Pml4L {
                        debug_assert!(!self.is_shared());
                    }
                    let new_page = match self.allocate_page_table(true) {
                        Ok(p) => p,
                        Err(status) => {
                            core::hint::cold_path();
                            // The mapping wasn't fully updated, but there is work here that might
                            // need to be undone as we may have allocated various levels of page
                            // tables. By consuming a single page we make the cleanup operation
                            // think we have added a mapping here, causing it to check the page
                            // table for potential cleanup.
                            cursor.consume(page::SIZE);
                            return (Err(status), mapped);
                        }
                    };
                    // SAFETY: `new_page` was just allocated and is exclusively owned.
                    let table_paddr = unsafe { new_page.paddr() };

                    if level == PageTableLevel::Pml4L && self.is_restricted() {
                        // SAFETY: `self.is_restricted()` holds, `index < NO_OF_PT_ENTRIES`,
                        // `pt_val` is `self`'s previous PML4 entry at `index`, `table_paddr` is
                        // the newly allocated child page table, `token` belongs specifically to
                        // `self.lock`, and caller guarantees `tlb_invalidate` preconditions.
                        unsafe {
                            self.update_unified_pml4_entry(
                                index,
                                cursor.vaddr(),
                                pt_val,
                                table_paddr,
                                interm_flags,
                                cm,
                                token,
                            );
                        }
                    }

                    // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                    // `token` belongs specifically to `self.lock`.
                    unsafe {
                        self.update_entry(
                            cm,
                            level,
                            cursor.vaddr(),
                            e,
                            table_paddr,
                            interm_flags,
                            /*exact_flags=*/ false,
                            token,
                        );
                    }
                    mapped += 1;
                    // Relaxed suffices: we just wrote `e` while holding `self.lock`.
                    pt_val = e.load(Ordering::Relaxed);
                    // Relaxed suffices: `self.pages` is only mutated while holding `self.lock`.
                    let pages = self.pages.load(Ordering::Relaxed);
                    self.pages.store(pages + 1, Ordering::Relaxed);
                }

                // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock`,
                // so it names a valid lower-level physmap page table page kept live by `self.lock`.
                let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };
                // SAFETY: `next_table` is a valid lower-level physmap page table page owned by
                // `self` under `self.lock`; remaining preconditions are forwarded from caller.
                let (ret, lower_mapped) = unsafe {
                    self.add_mapping(
                        next_table,
                        mmu_flags,
                        lower,
                        existing_action,
                        cursor,
                        cm,
                        token,
                    )
                };
                // Regardless of success or failure we must update the mapping counts.
                if lower_mapped > 0 {
                    let lower_page = pmm::node()
                        .paddr_to_page(PAddr((pt_val & X86_PG_FRAME) as usize))
                        .expect("lower page table must have a VmPage");
                    // SAFETY: `self.lock` protects `lower_page`'s MMU `num_mappings` field.
                    unsafe { add_page_num_mappings(lower_page, lower_mapped) };
                }
                if ret.is_err() {
                    core::hint::cold_path();
                    return (ret, mapped);
                }
            }
            index += 1;
        }
        (Ok(()), mapped)
    }

    /// Base case of `add_mapping` for smallest page size. Returns the number of mappings installed
    /// in `table`; it is the caller's responsibility to update the `num_mappings` field in the
    /// page.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::add_mapping`] for `level == PageTableLevel::PtL`.
    unsafe fn add_mapping_l0(
        &self,
        table: &PageTableEntries,
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
        cursor: &mut MappingCursor<'_>,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> (Result<(), Status>, u32) {
        debug_assert!(page::is_page_rounded(cursor.size()));

        let ro = (mmu_flags & ARCH_MMU_FLAG_PERM_RWX_MASK) == ARCH_MMU_FLAG_PERM_READ;
        let term_flags = self.policy.terminal_flags(PageTableLevel::PtL, mmu_flags);
        let mut mapped: u32 = 0;

        let mut index = Self::vaddr_to_index(PageTableLevel::PtL, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let existing_entry = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let existing_val = existing_entry.load(Ordering::Relaxed);
            let valid = is_page_present(existing_val);

            // Early out in case of an error.
            // Do not consume addresses yet - the caller's error handling logic expects
            // them to be unconsumed in this case.
            if valid && existing_action == ExistingEntryAction::Error {
                core::hint::cold_path();
                return (Err(Status::ALREADY_EXISTS), mapped);
            }

            let paddr_changing = ((existing_val & X86_PG_FRAME) as usize) != cursor.paddr().0;
            if valid && existing_action == ExistingEntryAction::Skip {
                // Empty case to simplify the other branches.
                // Cannot use `continue` here because `consume` must be called at the end
                // of the loop.
            } else if valid && existing_action == ExistingEntryAction::Upgrade && !paddr_changing {
                // Doing an upgrade of an existing entry where the physical address is not changing.
                // This is a protect. Skip changing the entry if the new permissions are RO:
                // Either
                //   1. the entry is already read-only - can skip the work.
                //   2. the entry is already writable - shouldn't downgrade permissions.
                if !ro {
                    // SAFETY: `existing_entry` resides in `table` (owned by `self` under
                    // `self.lock`) and `token` belongs specifically to `self.lock`.
                    unsafe {
                        self.update_entry(
                            cm,
                            PageTableLevel::PtL,
                            cursor.vaddr(),
                            existing_entry,
                            cursor.paddr(),
                            term_flags,
                            /*exact_flags=*/ false,
                            token,
                        );
                    }
                }
            } else {
                if !valid {
                    // As we are going to transition an entry from INVALID->VALID we must count this
                    // as an additional mapping. All other cases are changing an entry from
                    // VALID->VALID.
                    mapped += 1;
                }
                // Either
                //  1. no existing entry.
                //  2. upgrading an existing entry where the physical address is changing.

                // Upgrading an existing entry where the physical address *is* changing.
                // If the address weren't changing, would have hit the `Upgrade` case above.
                //
                // This requires a break-before-make if the new permissions are writable,
                // otherwise writes could be lost.
                if valid && !ro {
                    // SAFETY: `existing_entry` resides in `table` (owned by `self` under
                    // `self.lock`), `cursor.vaddr()` is policy-valid per caller, and `token`
                    // belongs specifically to `self.lock`.
                    unsafe {
                        self.unmap_entry(
                            cm,
                            PageTableLevel::PtL,
                            cursor.vaddr(),
                            existing_entry,
                            token,
                        );
                    }
                    // Must force the TLB flush to happen now.
                    // This ensures the invalidated entry is visible before installing a new
                    // entry.
                    cm.force_flush();
                }

                // SAFETY: `existing_entry` resides in `table` (owned by `self` under `self.lock`)
                // and `token` belongs specifically to `self.lock`.
                unsafe {
                    self.update_entry(
                        cm,
                        PageTableLevel::PtL,
                        cursor.vaddr(),
                        existing_entry,
                        cursor.paddr(),
                        term_flags,
                        /*exact_flags=*/ false,
                        token,
                    );
                }
            }

            cursor.consume(page::SIZE);
            index += 1;
        }

        (Ok(()), mapped)
    }

    /// Unmaps the range specified by `cursor`.
    ///
    /// `level` must be `top_level()` when invoked.
    ///
    /// - `table`: The paging structure's entries at `level`.
    /// - `unmap_options`: Bitmask of `ARCH_UNMAP_OPTION_*` flags. `ARCH_UNMAP_OPTION_ENLARGE`
    ///   indicates the caller can tolerate more being unmapped than was requested (e.g. if
    ///   splitting a large page fails due to OOM). `ARCH_UNMAP_OPTION_HARVEST` indicates the
    ///   caller requested page queues to be updated with accessed information.
    /// - `pt_check`: Whether there might be empty page tables in the range being unmapped that
    ///   must be checked for.
    /// - `cursor`: A cursor describing the range of address space to unmap within `table`.
    /// - `cm`: Consistency manager to handle TLB invalidations and deferred page frees.
    ///
    /// Returns both a status and how many mappings were removed in `table`. If the removed
    /// mapping count is non-zero, regardless of the error value, the `num_mappings` field in the
    /// page must be updated by the caller.
    ///
    /// # Safety
    ///
    /// - `table` must be a live physmap page table page owned by `self` at `level` that remains
    ///   mapped while `self.lock` is held.
    /// - `token` must be a lock token acquired specifically from `self.lock`.
    /// - `self` must be initialized and non-unified, `cursor`'s range must lie within `self`'s
    ///   own non-aliased policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies), and `cm` must be bound to
    ///   `self`.
    /// - If `(unmap_options & ARCH_UNMAP_OPTION_HARVEST) != 0`, every mapped RAM `VmPage` in
    ///   `cursor`'s range must be owned by a VMO in `VmPageState::OBJECT` state.
    #[allow(clippy::too_many_arguments)]
    unsafe fn remove_mapping(
        &self,
        table: &PageTableEntries,
        level: PageTableLevel,
        unmap_options: ArchUnmapOptions,
        pt_check: CheckForEmptyPt,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> (Result<(), Status>, u32) {
        debug_assert!(self.policy.check_vaddr(cursor.vaddr()));
        // Unified page tables should never be unmapping entries directly; rather, their constituent
        // page tables should be unmapping entries on their behalf.
        debug_assert!(!self.is_unified());

        if level == PageTableLevel::PtL {
            // SAFETY: Preconditions forwarded from caller (`table` is a valid `PtL` page).
            return (Ok(()), unsafe {
                self.remove_mapping_l0(table, unmap_options, cursor, cm, token)
            });
        }
        let lower = Self::lower_level(level);

        let mut unmapped: u32 = 0;

        let ps = Self::page_size(level);
        let mut index = Self::vaddr_to_index(level, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let mut pt_val = e.load(Ordering::Relaxed);
            // If the page isn't even mapped, just skip it.
            if !is_page_present(pt_val) {
                cursor.skip_entry(ps);
                index += 1;
                continue;
            }

            if is_large_page(pt_val) {
                let vaddr_level_aligned = (cursor.vaddr().0 & (ps - 1)) == 0;
                // If the request covers the entire large page, just unmap it.
                if vaddr_level_aligned && cursor.size() >= ps {
                    // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                    // `token` belongs specifically to `self.lock`.
                    unsafe {
                        self.unmap_entry(cm, level, cursor.vaddr(), e, token);
                    }
                    unmapped += 1;

                    cursor.consume(ps);
                    index += 1;
                    continue;
                }
                // Otherwise, we need to split it.
                let page_vaddr = VAddr(cursor.vaddr().0 & !(ps - 1));
                // SAFETY: `e` is a present large-page entry in `table` (owned by `self` under
                // `self.lock`), `token` belongs to `self.lock`, and `cm` is bound to `self`.
                if let Err(status) =
                    unsafe { self.split_large_page(level, page_vaddr, e, cm, token) }
                {
                    core::hint::cold_path();
                    // If split fails, just unmap the whole thing, and let a
                    // subsequent page fault clean it up.
                    if (unmap_options & ARCH_UNMAP_OPTION_ENLARGE) != 0 {
                        // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                        // `token` belongs specifically to `self.lock`.
                        unsafe {
                            self.unmap_entry(cm, level, cursor.vaddr(), e, token);
                        }
                        unmapped += 1;

                        cursor.skip_entry(ps);
                        index += 1;
                        continue;
                    } else {
                        return (Err(status), unmapped);
                    }
                }
                // Relaxed suffices: `split_large_page` just wrote `e` under `self.lock`.
                pt_val = e.load(Ordering::Relaxed);
            }

            let ptable_phys = PAddr((pt_val & X86_PG_FRAME) as usize);
            // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock`, so
            // it names a valid lower-level physmap page table page kept live by `self.lock`.
            let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };

            // Remember where we are unmapping from in case we need to do a second pass to remove a
            // PT.
            let unmap_vaddr = cursor.vaddr();
            // SAFETY: `next_table` is a valid lower-level physmap page table page owned by `self`
            // under `self.lock`; remaining preconditions are forwarded from caller.
            let (status, lower_unmapped) = unsafe {
                self.remove_mapping(next_table, lower, unmap_options, pt_check, cursor, cm, token)
            };
            // Regardless of success or failure we must update the mapping count. Since this
            // involves looking up the `VmPage` we take this opportunity to check if it's empty and
            // needs unmapping.
            let mut unmap_lower_page: Option<VmPagePtr> = None;
            if lower_unmapped > 0 || pt_check == CheckForEmptyPt::Yes {
                let lower_page = pmm::node()
                    .paddr_to_page(ptable_phys)
                    .expect("lower page table must have a VmPage");
                // SAFETY: `lower_page` is a valid live `VmPage` in `VmPageState::MMU` state
                // protected by `self.lock`.
                let remaining = unsafe {
                    debug_assert!(lower_page.get_num_mappings() >= lower_unmapped);
                    sub_page_num_mappings(lower_page, lower_unmapped)
                };
                if remaining == 0 {
                    unmap_lower_page = Some(lower_page);
                }
            }
            if status.is_err() {
                core::hint::cold_path();
                return (status, unmapped);
            }

            // If the top level page is shared, we cannot unmap it here as other page tables may be
            // referencing its entries.
            if let Some(lower_page) = unmap_lower_page
                && !(level == PageTableLevel::Pml4L && self.is_shared())
            {
                // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and `token`
                // belongs specifically to `self.lock`.
                unsafe {
                    self.unmap_entry(cm, level, unmap_vaddr, e, token);
                }
                unmapped += 1;

                if level == PageTableLevel::Pml4L && self.is_restricted() {
                    // SAFETY: `self.is_restricted()` holds, `index < NO_OF_PT_ENTRIES`, `pt_val`
                    // was the present PML4 entry at `index`, `token` belongs specifically to
                    // `self.lock`, and caller guarantees `tlb_invalidate` preconditions.
                    unsafe {
                        self.unmap_unified_pml4_entry(index, unmap_vaddr, pt_val, cm, token);
                    }
                }
                debug_assert!(
                    lower_page.state() == VmPageState::MMU,
                    "page {:p} state {}, paddr {:#x}",
                    lower_page.as_raw(),
                    lower_page.state().index(),
                    ptable_phys.0
                );
                // SAFETY: `lower_page` is exclusively owned by this page table under `self.lock`.
                debug_assert!(!unsafe { (*lower_page.as_ref().queue_node.get()).in_container() });

                // SAFETY: `lower_page` is a valid allocated, non-loaned PMM page in `MMU` state
                // with `num_mappings == 0` that has not already been freed, is not in any
                // container, and was just unlinked from `table` (and any associated unified PML4)
                // transferring exclusive ownership to `cm`'s deferred free list.
                unsafe { cm.queue_free(lower_page) };
            }

            debug_assert!(cursor.size() == 0 || (cursor.vaddr().0 & (ps - 1)) == 0);
            index += 1;
        }

        (Ok(()), unmapped)
    }

    /// Base case of `remove_mapping` for smallest page size.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::remove_mapping`] for `level == PageTableLevel::PtL`
    /// (including VMO ownership in `VmPageState::OBJECT` of any mapped RAM `VmPage` passed to
    /// `mark_accessed` when `(unmap_options & ARCH_UNMAP_OPTION_HARVEST) != 0`).
    unsafe fn remove_mapping_l0(
        &self,
        table: &PageTableEntries,
        unmap_options: ArchUnmapOptions,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> u32 {
        debug_assert!(page::is_page_rounded(cursor.size()));

        let mut index = Self::vaddr_to_index(PageTableLevel::PtL, cursor.vaddr());
        let mut unmapped: u32 = 0;
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let pt_val = e.load(Ordering::Relaxed);
            if is_page_present(pt_val) {
                if (unmap_options & ARCH_UNMAP_OPTION_HARVEST) != 0 {
                    // Harvest accessed bit & update page queues.
                    let paddr = Self::paddr_from_pte(PageTableLevel::PtL, pt_val);
                    if let Some(page) = pmm::paddr_to_vm_page(paddr) {
                        // SAFETY: Caller guarantees any mapped RAM `VmPage` encountered when
                        // `ARCH_UNMAP_OPTION_HARVEST` is set is owned by a VMO in
                        // `VmPageState::OBJECT` state.
                        unsafe { pmm::page_queues().mark_accessed(page) };
                    } else {
                        core::hint::cold_path();
                    }
                }

                // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and `token`
                // belongs specifically to `self.lock`.
                unsafe {
                    self.unmap_entry(cm, PageTableLevel::PtL, cursor.vaddr(), e, token);
                }
                unmapped += 1;
            }

            cursor.consume(page::SIZE);
            index += 1;
        }
        unmapped
    }

    /// Changes the permissions/caching of the range specified by `cursor`.
    ///
    /// `level` must be `top_level()` when invoked.
    ///
    /// - `table`: The top-level paging structure's virtual address.
    /// - `cursor`: A cursor describing the range of address space to act on within `table`.
    ///
    /// # Safety
    ///
    /// - `table` must be a live physmap page table page owned by `self` at `level` that remains
    ///   mapped while `self.lock` is held.
    /// - `token` must be a lock token acquired specifically from `self.lock`.
    /// - `self` must be initialized and non-unified, `cursor`'s range must lie within `self`'s
    ///   own non-aliased policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies), and `cm` must be bound to
    ///   `self`.
    unsafe fn update_mapping(
        &self,
        table: &PageTableEntries,
        mmu_flags: ArchMmuFlags,
        level: PageTableLevel,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Result<(), Status> {
        debug_assert!(self.policy.check_vaddr(cursor.vaddr()));

        if level == PageTableLevel::PtL {
            // SAFETY: Preconditions forwarded from caller (`table` is a valid `PtL` page).
            return unsafe { self.update_mapping_l0(table, mmu_flags, cursor, cm, token) };
        }
        let lower = Self::lower_level(level);

        let term_flags = self.policy.terminal_flags(level, mmu_flags);

        let ps = Self::page_size(level);
        let mut index = Self::vaddr_to_index(level, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let mut pt_val = e.load(Ordering::Relaxed);
            // Skip unmapped pages (we may encounter these due to demand paging).
            if !is_page_present(pt_val) {
                cursor.skip_entry(ps);
                index += 1;
                continue;
            }

            if is_large_page(pt_val) {
                let vaddr_level_aligned = (cursor.vaddr().0 & (ps - 1)) == 0;
                // If the request covers the entire large page, just change the
                // permissions.
                if vaddr_level_aligned && cursor.size() >= ps {
                    // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                    // `token` belongs specifically to `self.lock`.
                    unsafe {
                        self.update_entry(
                            cm,
                            level,
                            cursor.vaddr(),
                            e,
                            Self::paddr_from_pte(level, pt_val),
                            term_flags | X86_MMU_PG_PS,
                            /*exact_flags=*/ false,
                            token,
                        );
                    }
                    cursor.consume(ps);
                    index += 1;
                    continue;
                }
                // Otherwise, we need to split it.
                let page_vaddr = VAddr(cursor.vaddr().0 & !(ps - 1));
                // SAFETY: `e` is a present large-page entry in `table` (owned by `self` under
                // `self.lock`), `token` belongs to `self.lock`, and `cm` is bound to `self`.
                unsafe { self.split_large_page(level, page_vaddr, e, cm, token) }?;
                // Relaxed suffices: `split_large_page` just wrote `e` under `self.lock`.
                pt_val = e.load(Ordering::Relaxed);
            }

            // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock`, so
            // it names a valid lower-level physmap page table page kept live by `self.lock`.
            let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };
            // SAFETY: `next_table` is a valid lower-level physmap page table page owned by `self`
            // under `self.lock`; remaining preconditions are forwarded from caller.
            unsafe {
                self.update_mapping(next_table, mmu_flags, lower, cursor, cm, token)?;
            }
            debug_assert!(cursor.size() == 0 || (cursor.vaddr().0 & (ps - 1)) == 0);
            index += 1;
        }
        Ok(())
    }

    /// Base case of `update_mapping` for smallest page size.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::update_mapping`] for `level == PageTableLevel::PtL`.
    unsafe fn update_mapping_l0(
        &self,
        table: &PageTableEntries,
        mmu_flags: ArchMmuFlags,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Result<(), Status> {
        debug_assert!(page::is_page_rounded(cursor.size()));

        let term_flags = self.policy.terminal_flags(PageTableLevel::PtL, mmu_flags);

        let mut index = Self::vaddr_to_index(PageTableLevel::PtL, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let pt_val = e.load(Ordering::Relaxed);
            // Skip unmapped pages (we may encounter these due to demand paging).
            if is_page_present(pt_val) {
                // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and `token`
                // belongs specifically to `self.lock`.
                unsafe {
                    self.update_entry(
                        cm,
                        PageTableLevel::PtL,
                        cursor.vaddr(),
                        e,
                        Self::paddr_from_pte(PageTableLevel::PtL, pt_val),
                        term_flags,
                        /*exact_flags=*/ false,
                        token,
                    );
                }
            }

            cursor.consume(page::SIZE);
            index += 1;
        }
        debug_assert!(
            cursor.size() == 0 || Self::page_aligned(PageTableLevel::PtL, cursor.vaddr().0)
        );
        Ok(())
    }

    /// Removes the accessed flag on terminal entries and calls
    /// `pmm::page_queues().mark_accessed` on 4-KiB (`PtL`) terminal entries (large `PdL`/`PdpL`
    /// terminal entries only clear the hardware accessed flag). For non-terminal entries any
    /// accessed bits are harvested, and unaccessed non-terminal entries are unmapped or retained
    /// based on the passed in action.
    ///
    /// `level` must be `top_level()` when invoked.
    ///
    /// - `table`: The top-level paging structure's virtual address.
    /// - `cursor`: A cursor describing the range of address space to act on within `table`.
    ///
    /// # Safety
    ///
    /// - `table` must be a live physmap page table page owned by `self` at `level` that remains
    ///   mapped while `self.lock` is held.
    /// - `token` must be a lock token acquired specifically from `self.lock`.
    /// - `self` must be initialized and non-unified, `cursor`'s range must lie within `self`'s
    ///   own non-aliased policy-valid bounds (canonical for host MMU policies, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT policies), and `cm` must be bound to
    ///   `self`.
    /// - Every 4-KiB (`PtL`) leaf RAM `VmPage` mapped in `cursor`'s range must be owned by a VMO
    ///   in `VmPageState::OBJECT` state (large `PdL`/`PdpL` leaf entries only clear hardware
    ///   accessed bits in place without invoking `PageQueues::mark_accessed`).
    #[allow(clippy::too_many_arguments)]
    unsafe fn harvest_mapping(
        &self,
        table: &PageTableEntries,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
        level: PageTableLevel,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        debug_assert!(self.policy.check_vaddr(cursor.vaddr()));

        if level == PageTableLevel::PtL {
            // SAFETY: Preconditions forwarded from caller (`table` is a valid `PtL` page).
            unsafe { self.harvest_mapping_l0(table, terminal_action, cursor, cm, token) };
            return;
        }
        let lower = Self::lower_level(level);

        let ps = Self::page_size(level);
        let mut index = Self::vaddr_to_index(level, cursor.vaddr());
        let always_recurse =
            level == PageTableLevel::Pml4L && (self.is_shared() || self.is_restricted());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let pt_val = e.load(Ordering::Relaxed);
            // If the page isn't even mapped, just skip it.
            if !is_page_present(pt_val) {
                cursor.skip_entry(ps);
                index += 1;
                continue;
            }

            if is_large_page(pt_val) {
                let vaddr_level_aligned = (cursor.vaddr().0 & (ps - 1)) == 0;
                // If the request covers the entire large page then harvest the accessed bit,
                // otherwise we just skip it.
                if vaddr_level_aligned && cursor.size() >= ps {
                    let mmu_flags = self.policy.pt_flags_to_mmu_flags(pt_val, level);
                    let term_flags = self.policy.terminal_flags(level, mmu_flags);
                    // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                    // `token` belongs specifically to `self.lock`.
                    unsafe {
                        self.update_entry(
                            cm,
                            level,
                            cursor.vaddr(),
                            e,
                            Self::paddr_from_pte(level, pt_val),
                            term_flags | X86_MMU_PG_PS,
                            /*exact_flags=*/ true,
                            token,
                        );
                    }
                }
                cursor.consume(ps);
                index += 1;
                continue;
            }

            let ptable_phys = PAddr((pt_val & X86_PG_FRAME) as usize);
            // Remember where we are unmapping from in case we need to do a second pass to remove a
            // PT.
            let unmap_vaddr = cursor.vaddr();
            // We should recurse and `harvest_mapping` at the next level if:
            // 1. This page table entry is in the PML4 of a shared or restricted page table. We
            //    must always recurse in this case because entries in these page tables may have
            //    been accessed via an associated unified page table, which in turn would not set
            //    the accessed bits on the corresponding PML4 entries in this table.
            // 2. The page table entry has been accessed. We unset the AF later should we end up
            //    not unmapping the page table.
            let should_recurse = always_recurse || (pt_val & X86_MMU_PG_A) != 0;
            let (lower_page, remaining) = if should_recurse {
                // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock`,
                // so it names a valid lower-level physmap page table page kept live by `self.lock`.
                let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };
                // SAFETY: `next_table` is a valid lower-level physmap page table page owned by
                // `self` under `self.lock`; remaining preconditions are forwarded from caller.
                unsafe {
                    self.harvest_mapping(
                        next_table,
                        non_terminal_action,
                        terminal_action,
                        lower,
                        cursor,
                        cm,
                        token,
                    );
                }
                let lower_page =
                    pmm::node().paddr_to_page(ptable_phys).expect("lower table must have a VmPage");
                // SAFETY: `self.lock` protects `lower_page`'s MMU `num_mappings` field.
                let remaining = unsafe { lower_page.get_num_mappings() };
                (lower_page, remaining)
            } else if non_terminal_action == NonTerminalAction::FreeUnaccessed {
                // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock`,
                // so it names a valid lower-level physmap page table page kept live by `self.lock`.
                let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };
                // SAFETY: `next_table` is a valid lower-level physmap page table page owned by
                // `self` under `self.lock`, `ARCH_UNMAP_OPTION_NONE` does not harvest accessed
                // bits, and remaining preconditions are forwarded from caller.
                let (result, unmapped) = unsafe {
                    self.remove_mapping(
                        next_table,
                        lower,
                        ARCH_UNMAP_OPTION_NONE,
                        CheckForEmptyPt::No,
                        cursor,
                        cm,
                        token,
                    )
                };
                // Although we pass in `ARCH_UNMAP_OPTION_NONE`, the unmap should never fail since
                // we are unmapping an entire block and never a sub part of a page.
                assert!(result.is_ok());
                let lower_page =
                    pmm::node().paddr_to_page(ptable_phys).expect("lower table must have a VmPage");
                // SAFETY: `self.lock` protects `lower_page`'s MMU `num_mappings` field.
                let remaining = unsafe { sub_page_num_mappings(lower_page, unmapped) };
                (lower_page, remaining)
            } else {
                // No accessed flag and no request to unmap means we are done with this entry.
                cursor.skip_entry(ps);
                index += 1;
                continue;
            };

            let mut unmap_page_table = remaining == 0;

            // If the top level page is shared, we cannot unmap it here as other page tables may be
            // referencing its entries.
            if level == PageTableLevel::Pml4L && self.is_shared() {
                unmap_page_table = false;
            }
            if unmap_page_table {
                let table_page = pmm::node()
                    .paddr_to_page(physmap_to_paddr(VAddr(ptr::from_ref(table).addr())))
                    .expect("table must have a VmPage");
                // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`), `token`
                // belongs specifically to `self.lock`, and `self.lock` protects `table_page`'s
                // MMU `num_mappings` field.
                unsafe {
                    self.unmap_entry(cm, level, unmap_vaddr, e, token);
                    sub_page_num_mappings(table_page, 1);
                }

                if level == PageTableLevel::Pml4L && self.is_restricted() {
                    // SAFETY: `self.is_restricted()` holds, `index < NO_OF_PT_ENTRIES`, `pt_val`
                    // was the present PML4 entry at `index`, `token` belongs specifically to
                    // `self.lock`, and caller guarantees `tlb_invalidate` preconditions.
                    unsafe {
                        self.unmap_unified_pml4_entry(index, unmap_vaddr, pt_val, cm, token);
                    }
                }

                debug_assert!(
                    lower_page.state() == VmPageState::MMU,
                    "page {:p} state {}, paddr {:#x}",
                    lower_page.as_raw(),
                    lower_page.state().index(),
                    ptable_phys.0
                );
                // SAFETY: `lower_page` is exclusively owned by this page table under `self.lock`.
                debug_assert!(!unsafe { (*lower_page.as_ref().queue_node.get()).in_container() });

                // SAFETY: `lower_page` is a valid allocated, non-loaned PMM page in `MMU` state
                // with `num_mappings == 0` that has not already been freed, is not in any
                // container, and was just unlinked from `table` (and any associated unified PML4)
                // transferring exclusive ownership to `cm`'s deferred free list.
                unsafe { cm.queue_free(lower_page) };
            } else if (pt_val & X86_MMU_PG_A) != 0
                && non_terminal_action != NonTerminalAction::Retain
            {
                // Since we didn't unmap, we need to unset the accessed flag.
                let flags = self.policy.intermediate_flags();
                // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and `token`
                // belongs specifically to `self.lock`.
                unsafe {
                    self.update_entry(
                        cm,
                        level,
                        unmap_vaddr,
                        e,
                        ptable_phys,
                        flags,
                        /*exact_flags=*/ true,
                        token,
                    );
                }
                // For the accessed flag to reliably reset we need to ensure that any leaf pages
                // from here are not in the TLB so that a re-walk occurs. To avoid having to find
                // every leaf page, which will probably exceed the consistency manager's item count
                // anyway, force trigger a full shootdown.
                cm.set_full_shootdown();
            }
            debug_assert!(cursor.size() == 0 || (cursor.vaddr().0 & (ps - 1)) == 0);
            index += 1;
        }
    }

    /// Base case of `harvest_mapping` for smallest page size.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::harvest_mapping`] for `level == PageTableLevel::PtL`
    /// (including VMO ownership in `VmPageState::OBJECT` of any mapped RAM `VmPage` passed to
    /// `mark_accessed`).
    unsafe fn harvest_mapping_l0(
        &self,
        table: &PageTableEntries,
        terminal_action: TerminalAction,
        cursor: &mut VirtualAddressCursor,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        debug_assert!(page::is_page_rounded(cursor.size()));

        let mut index = Self::vaddr_to_index(PageTableLevel::PtL, cursor.vaddr());
        while index < NO_OF_PT_ENTRIES && cursor.size() != 0 {
            let e = &table[index];
            // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents
            // data races with concurrent hardware A/D updates.
            let pt_val = e.load(Ordering::Relaxed);
            if is_page_present(pt_val) && (pt_val & X86_MMU_PG_A) != 0 {
                let paddr = Self::paddr_from_pte(PageTableLevel::PtL, pt_val);

                // Mappings for physical VMOs do not have pages associated with them and so there's
                // no state to update on an access. As the hardware will update any higher level
                // accessed bits for us we do not even need to remove the accessed bit in that case.
                if let Some(page) = pmm::paddr_to_vm_page(paddr) {
                    // SAFETY: Caller guarantees any mapped RAM `VmPage` in `cursor`'s range is
                    // owned by a VMO in `VmPageState::OBJECT` state.
                    unsafe { pmm::page_queues().mark_accessed(page) };

                    if terminal_action == TerminalAction::UpdateAgeAndHarvest {
                        let mmu_flags =
                            self.policy.pt_flags_to_mmu_flags(pt_val, PageTableLevel::PtL);
                        let term_flags = self.policy.terminal_flags(PageTableLevel::PtL, mmu_flags);
                        // SAFETY: `e` resides in `table` (owned by `self` under `self.lock`) and
                        // `token` belongs specifically to `self.lock`.
                        unsafe {
                            self.update_entry(
                                cm,
                                PageTableLevel::PtL,
                                cursor.vaddr(),
                                e,
                                paddr,
                                term_flags,
                                /*exact_flags=*/ true,
                                token,
                            );
                        }
                    }
                } else {
                    core::hint::cold_path();
                }
            }

            cursor.consume(page::SIZE);
            index += 1;
        }
        debug_assert!(
            cursor.size() == 0 || Self::page_aligned(PageTableLevel::PtL, cursor.vaddr().0)
        );
    }

    /// Walk the page table structures returning the level and entry that maps `vaddr`.
    ///
    /// - `table`: The top-level paging structure's virtual address.
    /// - `vaddr`: The virtual address to retrieve the mapping for.
    ///
    /// Returns `Ok((ret_level, mapping))` if a mapping is found, or `Err(Status::NOT_FOUND)` if
    /// no mapping is found.
    ///
    /// # Safety
    ///
    /// - `table` must be a live physmap page table page owned by `self` at `level` that remains
    ///   mapped while `self.lock` is held.
    /// - `token` must be a lock token acquired specifically from `self.lock`.
    /// - `self` must be initialized and non-unified, and `vaddr` must lie within `self`'s own
    ///   non-aliased virtual address range.
    unsafe fn get_mapping<'a>(
        &'a self,
        table: &'a PageTableEntries,
        vaddr: VAddr,
        level: PageTableLevel,
        token: &'a LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Result<(PageTableLevel, &'a AtomicU64), Status> {
        if level == PageTableLevel::PtL {
            // SAFETY: Preconditions forwarded from caller (`table` is a valid `PtL` page).
            return unsafe { self.get_mapping_l0(table, vaddr, token) };
        }

        let index = Self::vaddr_to_index(level, vaddr);
        let e = &table[index];
        // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents data
        // races with concurrent hardware A/D updates.
        let pt_val = e.load(Ordering::Relaxed);
        if !is_page_present(pt_val) {
            return Err(Status::NOT_FOUND);
        }

        // If this is a large page, stop here.
        if is_large_page(pt_val) {
            return Ok((level, e));
        }

        // SAFETY: `pt_val` is a present non-large entry owned by `self` under `self.lock` (proven
        // by `token`), so it names a valid lower-level physmap page table page kept live for `'a`.
        let next_table = unsafe { Self::get_next_table_from_entry(pt_val) };
        // SAFETY: `next_table` is a valid lower-level physmap page table page owned by `self`
        // under `self.lock`; remaining preconditions are forwarded from caller.
        unsafe { self.get_mapping(next_table, vaddr, Self::lower_level(level), token) }
    }

    /// Base case of `get_mapping` for smallest page size.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::get_mapping`] for `level == PageTableLevel::PtL`.
    unsafe fn get_mapping_l0<'a>(
        &'a self,
        table: &'a PageTableEntries,
        vaddr: VAddr,
        _token: &'a LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Result<(PageTableLevel, &'a AtomicU64), Status> {
        // Do the final page table lookup.
        let index = Self::vaddr_to_index(PageTableLevel::PtL, vaddr);
        let e = &table[index];
        // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents data
        // races with concurrent hardware A/D updates.
        if !is_page_present(e.load(Ordering::Relaxed)) {
            return Err(Status::NOT_FOUND);
        }

        Ok((PageTableLevel::PtL, e))
    }

    /// Split the given large page into smaller pages.
    ///
    /// # Safety
    ///
    /// - `pte` must reside in a mapped physmap page table page owned by `self` at `level` that
    ///   remains mapped until `cm` flushes or drops.
    /// - `vaddr` must be valid for `T`'s [`PageTablePolicy::tlb_invalidate`] contract.
    /// - `token` must be a lock token acquired specifically from `self.lock`, and `cm` must be
    ///   bound to `self`.
    unsafe fn split_large_page(
        &self,
        level: PageTableLevel,
        vaddr: VAddr,
        pte: &AtomicU64,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) -> Result<(), Status> {
        debug_assert!(level != PageTableLevel::PtL, "tried splitting PtL");

        // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents data
        // races with concurrent hardware A/D updates.
        let pte_val = pte.load(Ordering::Relaxed);
        debug_assert!(is_page_present(pte_val) && is_large_page(pte_val));
        let page = self.allocate_page_table(false)?;
        // SAFETY: `page` was just allocated and is exclusively owned.
        let page_paddr = unsafe { page.paddr() };
        // SAFETY: `page` was just allocated by `allocate_page_table(false)` and is exclusively
        // owned by this page table (not yet linked into `pte`), so `page_paddr` maps to a
        // 4 KiB-aligned `NO_OF_PT_ENTRIES`-entry physmap page valid for mutable `MaybeUninit`
        // access.
        let m = unsafe {
            &mut *paddr_to_physmap_mut::<[MaybeUninit<AtomicU64>; NO_OF_PT_ENTRIES]>(page_paddr)
        };

        let (paddr_base, ps) = match level {
            PageTableLevel::PdpL => (
                PAddr((pte_val & X86_HUGE_PAGE_FRAME) as usize),
                Self::page_size(PageTableLevel::PdL),
            ),
            PageTableLevel::PdL => (
                PAddr((pte_val & X86_LARGE_PAGE_FRAME) as usize),
                Self::page_size(PageTableLevel::PtL),
            ),
            PageTableLevel::Pml4L | PageTableLevel::PtL => panic_split_large_page_level(level),
        };
        let flags = self.policy.split_flags(level, pte_val & X86_LARGE_FLAGS_MASK);

        debug_assert!(Self::page_aligned(level, vaddr.0));
        let mut new_paddr = paddr_base;
        debug_assert_eq!(NO_OF_PT_ENTRIES * ps, Self::page_size(level));
        for slot in m.iter_mut() {
            debug_assert!(page::is_page_rounded(new_paddr.0));
            // If this is a PdpL (i.e. huge page), flags will include the
            // PS bit still, so the new PD entries will be large pages.
            let newe = (new_paddr.0 as u64) | flags | X86_MMU_PG_P;
            // Initialize each slot via `MaybeUninit::write`; the Release store in `update_entry`
            // below orders all 512 entries before hardware walkers can observe `m`.
            slot.write(AtomicU64::new(newe));
            new_paddr = PAddr(new_paddr.0.wrapping_add(ps));
        }
        // SAFETY: `page` is exclusively owned under `self.lock`, `pte` resides in a mapped physmap
        // page table page owned by `self`, and `token` belongs specifically to `self.lock`.
        unsafe {
            page.set_num_mappings(NO_OF_PT_ENTRIES as u32);
            let interm_flags = self.policy.intermediate_flags();
            self.update_entry(
                cm,
                level,
                vaddr,
                pte,
                page_paddr,
                interm_flags,
                /*exact_flags=*/ false,
                token,
            );
        }
        // Relaxed suffices: `self.pages` is only mutated while holding `self.lock`.
        let pages = self.pages.load(Ordering::Relaxed);
        self.pages.store(pages + 1, Ordering::Relaxed);
        Ok(())
    }

    /// Writes a new present page table entry into `pte`, enqueueing a TLB invalidation if the
    /// previous entry was present.
    ///
    /// # Safety
    ///
    /// - `pte` must reside in a mapped physmap page table page owned by `self`.
    /// - `vaddr` must be valid for `T`'s [`PageTablePolicy::tlb_invalidate`] contract.
    /// - `_token` must be a lock token acquired specifically from `self.lock`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn update_entry(
        &self,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        level: PageTableLevel,
        vaddr: VAddr,
        pte: &AtomicU64,
        paddr: PAddr,
        flags: PtFlags,
        exact_flags: bool,
        _token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        debug_assert!(page::is_page_rounded(paddr.0));

        // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents data
        // races with concurrent hardware A/D updates.
        let olde = pte.load(Ordering::Relaxed);
        let newe = (paddr.0 as u64) | flags | X86_MMU_PG_P;

        // Check if we are actually changing anything, ignoring the accessed and dirty bits unless
        // `exact_flags` has been requested to allow for those bits to be explicitly unset.
        let mask = if exact_flags { 0 } else { T::ACCESSED_DIRTY_FLAGS };
        if (olde & !mask) == newe {
            return;
        }

        // If this is a shared page table, the only possible modification at the PML4 level should
        // be removal of the accessed flag.
        debug_assert!(
            level != PageTableLevel::Pml4L || !self.is_shared() || olde == (newe | X86_MMU_PG_A),
            "unexpected shared PML4 update: olde={olde:#x}, newe={newe:#x}",
        );
        // Set the new entry.
        // Release orders any prior writes to newly allocated lower-level page tables or mapped
        // pages before the hardware walker can observe `newe`.
        pte.store(newe, Ordering::Release);

        // Attempt to invalidate the page.
        if is_page_present(olde) {
            // SAFETY: Caller guarantees `vaddr` is valid for `T`'s `tlb_invalidate` contract.
            unsafe { cm.record_pte(vaddr, level, olde) };
        }
    }

    /// Clears a present page table entry to 0 and enqueues a TLB invalidation.
    ///
    /// # Safety
    ///
    /// - `pte` must reside in a mapped physmap page table page owned by `self`.
    /// - `vaddr` must be valid for `T`'s [`PageTablePolicy::tlb_invalidate`] contract.
    /// - `_token` must be a lock token acquired specifically from `self.lock`.
    unsafe fn unmap_entry(
        &self,
        cm: &mut ConsistencyManager<'_, '_, '_, T>,
        level: PageTableLevel,
        vaddr: VAddr,
        pte: &AtomicU64,
        _token: &LockToken<'_, X86PageTableLockClass<T>>,
    ) {
        if level == PageTableLevel::Pml4L {
            debug_assert!(!self.is_shared());
        }

        // Relaxed suffices: `self.lock` serializes software PTE writes; atomic load prevents data
        // races with concurrent hardware A/D updates.
        let olde = pte.load(Ordering::Relaxed);

        // Relaxed suffices: zeroing a PTE publishes no new memory; subsequent TLB shootdown
        // serializes visibility before any unmapped page is reused.
        pte.store(0, Ordering::Relaxed);

        // Attempt to invalidate the page.
        debug_assert!(is_page_present(olde));
        // SAFETY: Caller guarantees `vaddr` is valid for `T`'s `tlb_invalidate` contract.
        unsafe { cm.record_pte(vaddr, level, olde) };
    }

    /// Release the resources associated with this page table. For `Shared` page tables, `base` and
    /// `size` identify the prepopulated top-level entries to free; in debug builds they also
    /// specify the range checked to ensure no mappings remain.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::destroy`] (including at-most-once teardown after init and
    /// matching `(base, size)` from `Self::init_shared` for `Shared` page tables).
    unsafe fn destroy_individual(&self, base: VAddr, size: usize) {
        debug_assert!(!self.is_unified());

        // This lock should be uncontended since `destroy` is not supposed to be called in parallel
        // with any other operation, but hold it anyway so we can clear `virt` and attempt to
        // surface any bugs.
        ksync::lock!(
            let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
        );
        debug_assert_eq!(*guard.fields().num_references, 0);

        let virt = self.virt();

        // If this page table has a shared top level page, we need to manually clean up the entries
        // we created in `init_shared`. We know for sure that these entries are no longer
        // referenced by other page tables because we expect those page tables to have been
        // destroyed before this one.
        if self.is_shared() {
            // SAFETY: `self.is_shared()` implies `self.init` succeeded and `self.lock` is held,
            // so `virt` points to a valid `NO_OF_PT_ENTRIES`-entry PML4 table.
            let table = unsafe { Self::table_from_ptr(virt) };

            let top = self.policy.top_level();
            let start = Self::vaddr_to_index(top, base);
            let end = Self::vaddr_to_index(top, VAddr(base.0.wrapping_add(size).wrapping_sub(1)));
            // SAFETY: `self.is_shared()` implies `self.init` succeeded, so `self.page` is valid.
            let root_page = unsafe { self.page_unchecked() };
            // Index directly rather than slicing `&table[start..=end]`, which panics if
            // `start > end`.
            #[allow(clippy::needless_range_loop)]
            for i in start..=end {
                let entry_ref = &table[i];
                // Relaxed suffices: exclusive teardown under `self.lock`.
                let entry = entry_ref.load(Ordering::Relaxed);
                if is_page_present(entry) {
                    debug_assert!(!is_large_page(entry));
                    let ptable_phys = PAddr((entry & X86_PG_FRAME) as usize);
                    let page = pmm::node()
                        .paddr_to_page(ptable_phys)
                        .expect("shared top-level child must have a VmPage");
                    debug_assert!(page.state() == VmPageState::MMU);
                    // SAFETY: Exclusive teardown under `self.lock`.
                    debug_assert_eq!(unsafe { page.get_num_mappings() }, 0);
                    // SAFETY: `page` is an exclusively owned, empty, non-loaned MMU page table
                    // page no longer referenced by any unified page table.
                    unsafe { pmm::free_page(page) };
                    // Relaxed suffices: exclusive teardown under `self.lock`.
                    entry_ref.store(0, Ordering::Relaxed);
                    // SAFETY: Exclusive teardown under `self.lock`.
                    unsafe {
                        debug_assert!(root_page.get_num_mappings() > 0);
                        sub_page_num_mappings(root_page, 1);
                    }
                }
            }
        }

        if cfg!(debug_assertions) {
            let top = self.policy.top_level();
            if !virt.is_null() {
                // SAFETY: `virt` was checked non-null under `self.lock`, so it points to a valid
                // `NO_OF_PT_ENTRIES`-entry PML4 table.
                let table = unsafe { Self::table_from_ptr(virt) };
                let start = Self::vaddr_to_index(top, base);
                let end =
                    Self::vaddr_to_index(top, VAddr(base.0.wrapping_add(size).wrapping_sub(1)));

                // Index directly rather than slicing `&table[start..=end]`, which panics if
                // `start > end`.
                #[allow(clippy::needless_range_loop)]
                for i in start..=end {
                    // Relaxed suffices: exclusive teardown under `self.lock`.
                    let entry = table[i].load(Ordering::Relaxed);
                    // LINT.IfChange(x86_pt_destroy)
                    debug_assert!(
                        !is_page_present(entry),
                        "destroy() called on page table with entry {entry:#x} still present at \
                         index {i}; aspace size: {size}, is_shared: {}",
                        self.is_shared()
                    );
                    // LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml:x86_pt_destroy)
                }
            }
        }
        // SAFETY: `self.lock` is held and caller guarantees exclusive teardown.
        unsafe { self.free_top_level_page(guard.token()) };
    }

    /// Releases the resources exclusively owned by this unified page table, and updates the
    /// relevant metadata on the associated restricted and shared page tables.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::destroy`] (including at-most-once teardown after init).
    unsafe fn destroy_unified(&self) {
        debug_assert!(self.is_unified());

        let (restricted, shared) = {
            // This lock should be uncontended since `destroy` is not supposed to be called in
            // parallel with any other operation, but hold it anyway so we can clear `virt` and
            // attempt to surface any bugs. We limit the scope in which we hold this lock when
            // destroying unified page tables because holding it prior to acquiring the shared and
            // restricted page table locks would violate the lock's ordering rules. We do not
            // destroy the unified page table here, as the restricted page table may still
            // reference it.
            ksync::lock!(
                let _guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
            );
            // We can copy these pointers to local variables and use them outside of this critical
            // section because they are notionally const for unified page tables.
            // Relaxed suffices: protected by `self.lock`.
            let restricted = self.referenced_pt.load(Ordering::Relaxed);
            self.referenced_pt.store(ptr::null(), Ordering::Relaxed);
            let shared = self.shared_pt.load(Ordering::Relaxed);
            self.shared_pt.store(ptr::null(), Ordering::Relaxed);
            (restricted, shared)
        };
        // SAFETY: `shared` was registered in `init_unified` and caller guarantees constituent
        // shared and restricted page tables remain live until `destroy()` completes.
        let shared = unsafe { &*shared };
        {
            ksync::lock!(
                let mut guard =
                    shared.lock_lock_policy_with::<MutexOrderedPolicy>(shared.lock_order())
            );
            // The shared page table should be referenced by at least this page table, and could be
            // referenced by many other unified page tables.
            let num_refs = guard.as_mut().fields_mut().num_references;
            debug_assert!(*num_refs > 0);
            *num_refs -= 1;
        }
        // SAFETY: `restricted` was registered in `init_unified` and caller guarantees constituent
        // shared and restricted page tables remain live until `destroy()` completes.
        let restricted = unsafe { &*restricted };
        {
            ksync::lock!(
                let mut guard =
                    restricted.lock_lock_policy_with::<MutexOrderedPolicy>(restricted.lock_order())
            );
            // The restricted page table can only be referenced by a singular unified page table.
            let num_refs = guard.as_mut().fields_mut().num_references;
            debug_assert_eq!(*num_refs, 1);

            *num_refs -= 1;
            // Relaxed suffices: protected by `restricted.lock`.
            restricted.referenced_pt.store(ptr::null(), Ordering::Relaxed);
        }

        ksync::lock!(
            let guard = self.lock_lock_policy_with::<MutexOrderedPolicy>(self.lock_order())
        );
        // SAFETY: `self.lock` is held and no restricted page table references `self` anymore.
        unsafe { self.free_top_level_page(guard.token()) };
    }

    /// Frees the top level page in this page table.
    ///
    /// # Safety
    ///
    /// Caller must hold `self.lock` (proven by `_token`) and guarantee exclusive teardown.
    unsafe fn free_top_level_page(&self, _token: &LockToken<'_, X86PageTableLockClass<T>>) {
        if self.phys().0 != 0 {
            // SAFETY: `self.phys` is non-zero, so `self.page` is a valid MMU root page table page.
            let page = unsafe { self.page_unchecked() };
            debug_assert!(page.state() == VmPageState::MMU);
            // SAFETY: Exclusive teardown under `self.lock`.
            debug_assert_eq!(unsafe { page.get_num_mappings() }, 0);
            // SAFETY: `page` is an exclusively owned, empty, non-loaned MMU page table page.
            unsafe { pmm::free_page(page) };
            // Relaxed suffices: exclusive teardown under `self.lock`.
            self.phys.store(0, Ordering::Relaxed);
            self.page.store(ptr::null_mut(), Ordering::Relaxed);
        }

        // Clear `virt` to indicate we are now destroyed, and prevent any misuses of the
        // `ArchVmAspace` API from performing use-after-free on the PT.
        // Relaxed suffices: exclusive teardown under `self.lock`.
        self.virt.store(ptr::null_mut(), Ordering::Relaxed);
    }

    /// Checks that the given page table entries are equal but ignores the accessed and dirty flags.
    #[inline]
    fn check_equal_ignore_flags(left: Pte, right: Pte) -> bool {
        let no_accessed_dirty_mask = !T::ACCESSED_DIRTY_FLAGS;
        (left & no_accessed_dirty_mask) == (right & no_accessed_dirty_mask)
    }
}

// Compile-time check that `X86PageTable` and `DeferredPageFreeList` remain `!Unpin` even for an
// `Unpin` policy type.
const _: () = {
    struct DummyTracker;

    impl TlbTracker for DummyTracker {
        fn record(&mut self, _vaddr: VAddr, _level: PageTableLevel, _kind: PteKind) {
            unreachable!()
        }
        fn set_full_shootdown(&mut self) {
            unreachable!()
        }
        fn is_pending(&self) -> bool {
            unreachable!()
        }
        fn clear(&mut self) {
            unreachable!()
        }
    }

    struct DummyPolicy;

    // SAFETY: Never instantiated or called; exists solely for the `!Unpin` compile-time check.
    unsafe impl PageTablePolicy for DummyPolicy {
        type Context = ();
        type TlbTracker = DummyTracker;
        const ACCESSED_DIRTY_FLAGS: PtFlags = 0;

        fn new_tlb_tracker(&self, _pt: &X86PageTable<Self>) -> Self::TlbTracker {
            unreachable!()
        }
        fn top_level(&self) -> PageTableLevel {
            unreachable!()
        }
        fn allowed_flags(&self, _flags: ArchMmuFlags) -> bool {
            unreachable!()
        }
        fn check_paddr(&self, _paddr: PAddr) -> bool {
            unreachable!()
        }
        fn check_vaddr(&self, _vaddr: VAddr) -> bool {
            unreachable!()
        }
        fn supports_page_size(&self, _level: PageTableLevel) -> bool {
            unreachable!()
        }
        fn intermediate_flags(&self) -> IntermediatePtFlags {
            unreachable!()
        }
        fn terminal_flags(&self, _level: PageTableLevel, _flags: ArchMmuFlags) -> PtFlags {
            unreachable!()
        }
        fn split_flags(&self, _level: PageTableLevel, _flags: PtFlags) -> PtFlags {
            unreachable!()
        }
        /// # Safety
        ///
        /// Unreachable dummy implementation for compile-time `!Unpin` verification only.
        unsafe fn tlb_invalidate(
            &self,
            _pt: &X86PageTable<Self>,
            _token: &LockToken<'_, X86PageTableLockClass<Self>>,
            _pending: &Self::TlbTracker,
        ) {
            unreachable!()
        }
        fn pt_flags_to_mmu_flags(&self, _flags: PtFlags, _level: PageTableLevel) -> ArchMmuFlags {
            unreachable!()
        }
    }

    trait AssertNotUnpin<const N: usize> {}
    impl<T: ?Sized> AssertNotUnpin<0> for T {}
    impl<T: ?Sized + Unpin> AssertNotUnpin<1> for T {}

    const fn check<T: ?Sized + AssertNotUnpin<N>, const N: usize>() {}
    check::<X86PageTable<DummyPolicy>, _>();
    check::<DeferredPageFreeList, _>();
};

/// Targeted unit tests for x86 page tables.
#[cfg(ktest)]
#[unittest::suite(name = "x86_page_tables")]
mod tests {
    use core::sync::atomic::{AtomicBool, AtomicU32};

    use unittest::{assert_ok, expect_eq, expect_false, expect_ok, expect_true};

    use super::super::mmu::{X86_MMU_PG_D, X86_MMU_PG_G, X86_MMU_PG_RW, X86ArchVmAspace};
    use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_CACHED, ARCH_MMU_FLAG_PERM_WRITE};

    /// Test tracker recording terminal, non-terminal, and full-shootdown invalidations.
    #[derive(Default)]
    struct TestTlbTracker {
        terminal_count: u32,
        non_terminal_count: u32,
        full_shootdown: bool,
    }

    impl TlbTracker for TestTlbTracker {
        fn record(&mut self, _vaddr: VAddr, level: PageTableLevel, kind: PteKind) {
            match kind {
                PteKind::Terminal => self.terminal_count += 1,
                PteKind::NonTerminal => self.non_terminal_count += 1,
            }
            if level == PageTableLevel::Pml4L {
                self.full_shootdown = true;
            }
        }

        fn set_full_shootdown(&mut self) {
            self.full_shootdown = true;
        }

        fn is_pending(&self) -> bool {
            self.terminal_count != 0 || self.non_terminal_count != 0 || self.full_shootdown
        }

        fn clear(&mut self) {
            self.terminal_count = 0;
            self.non_terminal_count = 0;
            self.full_shootdown = false;
        }
    }

    /// Test policy that never installs tables into hardware `CR3` and records the last
    /// [`TestTlbTracker`] batch submitted to [`PageTablePolicy::tlb_invalidate`].
    struct TestSplitPolicy {
        last_terminal_count: AtomicU32,
        last_non_terminal_count: AtomicU32,
        last_full_shootdown: AtomicBool,
    }

    impl TestSplitPolicy {
        fn new() -> Self {
            Self {
                last_terminal_count: AtomicU32::new(0),
                last_non_terminal_count: AtomicU32::new(0),
                last_full_shootdown: AtomicBool::new(false),
            }
        }
    }

    // SAFETY:
    // - `SUPPORTS_UNIFIED` is `false`, and `TestSplitPolicy` page tables are never initialized as
    //   `Restricted`, `Shared`, or `Unified`.
    // - `intermediate_flags()` returns `X86_MMU_PG_RW` (no `X86_MMU_PG_PS` or frame bits).
    // - `terminal_flags()` only sets `X86_MMU_PG_RW` and `split_flags()` clears `X86_MMU_PG_PS`
    //   without touching physical frame bits.
    // - `ACCESSED_DIRTY_FLAGS` contains only the regular x86 MMU accessed/dirty bits (bits 5..=6).
    // - `TestTlbTracker` reports `is_pending() == true` after any `record`/`set_full_shootdown`
    //   until `clear()`, and tables using `TestSplitPolicy` are never loaded into `CR3`, so
    //   recording-only `tlb_invalidate` satisfies TLB invalidation completion vacuously.
    unsafe impl PageTablePolicy for TestSplitPolicy {
        type Context = ();
        type TlbTracker = TestTlbTracker;
        const SUPPORTS_UNIFIED: bool = false;
        const ACCESSED_DIRTY_FLAGS: PtFlags = X86_MMU_PG_A | X86_MMU_PG_D;

        fn new_tlb_tracker(&self, _pt: &X86PageTable<Self>) -> Self::TlbTracker {
            TestTlbTracker::default()
        }

        fn top_level(&self) -> PageTableLevel {
            PageTableLevel::Pml4L
        }

        fn allowed_flags(&self, flags: ArchMmuFlags) -> bool {
            (flags & ARCH_MMU_FLAG_PERM_READ) != 0
        }

        fn check_paddr(&self, paddr: PAddr) -> bool {
            page::is_page_rounded(paddr.0)
        }

        fn check_vaddr(&self, vaddr: VAddr) -> bool {
            page::is_page_rounded(vaddr.0)
        }

        fn supports_page_size(&self, level: PageTableLevel) -> bool {
            matches!(level, PageTableLevel::PdL)
        }

        fn intermediate_flags(&self) -> IntermediatePtFlags {
            X86_MMU_PG_RW
        }

        fn terminal_flags(&self, _level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
            if (flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 { X86_MMU_PG_RW } else { 0 }
        }

        fn split_flags(&self, _level: PageTableLevel, flags: PtFlags) -> PtFlags {
            flags & !X86_MMU_PG_PS
        }

        /// # Safety
        ///
        /// Caller must uphold the preconditions of [`PageTablePolicy::tlb_invalidate`].
        unsafe fn tlb_invalidate(
            &self,
            _pt: &X86PageTable<Self>,
            _token: &LockToken<'_, X86PageTableLockClass<Self>>,
            pending: &Self::TlbTracker,
        ) {
            debug_assert!(pending.is_pending());
            // Relaxed suffices: single-threaded unit test reads these fields after the call.
            self.last_terminal_count.store(pending.terminal_count, Ordering::Relaxed);
            self.last_non_terminal_count.store(pending.non_terminal_count, Ordering::Relaxed);
            self.last_full_shootdown.store(pending.full_shootdown, Ordering::Relaxed);
        }

        fn pt_flags_to_mmu_flags(&self, flags: PtFlags, _level: PageTableLevel) -> ArchMmuFlags {
            let mut mmu_flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_CACHED;
            if (flags & X86_MMU_PG_RW) != 0 {
                mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE;
            }
            mmu_flags
        }
    }

    /// Allocates a PMM page and pre-fills every 64-bit slot with a non-zero present+global
    /// sentinel so `split_large_page` is tested against unzeroed memory.
    ///
    /// # Safety
    ///
    /// `p` and `pa` must be non-null, properly aligned, non-overlapping, and valid for writes.
    unsafe extern "C" fn prefill_alloc_page(
        alloc_flags: u32,
        p: *mut *mut VmPage,
        pa: *mut PAddr,
    ) -> Result<(), Status> {
        const SENTINEL: u64 = X86_MMU_PG_P | X86_MMU_PG_G | 0xdead_0000;
        let page = pmm::node().alloc_page(alloc_flags)?;
        // SAFETY: `page` was just allocated by `pmm::node().alloc_page` and is exclusively owned.
        let paddr = unsafe { page.paddr() };
        // SAFETY: `paddr` is a freshly allocated, exclusively owned 4 KiB PMM page in the physmap.
        let entries =
            unsafe { &mut *paddr_to_physmap_mut::<[MaybeUninit<u64>; NO_OF_PT_ENTRIES]>(paddr) };
        for slot in entries.iter_mut() {
            slot.write(SENTINEL);
        }
        // SAFETY: Caller passes valid, aligned, non-overlapping `p` and `pa` out-parameters.
        unsafe {
            p.write(page.as_raw());
            pa.write(paddr);
        }
        Ok(())
    }

    /// Verifies `split_large_page` overwrites all 512 entries of an unzeroed PT page cleanly.
    #[test]
    fn split_large_page_overwrites_unzeroed_pt() {
        const VADDR_BASE: VAddr = VAddr(1usize << PD_SHIFT);
        const PADDR_BASE: PAddr = PAddr(2usize << PD_SHIFT);
        const LARGE_PAGE_COUNT: usize = NO_OF_PT_ENTRIES;

        let policy = TestSplitPolicy::new();
        // SAFETY: `prefill_alloc_page` allocates exclusively owned PMM pages in `ALLOC` state and
        // satisfies `X86PageTable::new_init`'s PMM allocation contract.
        stack_pin_init!(let pt = unsafe {
            X86PageTable::new_init(policy, Some(prefill_alloc_page))
        });

        // SAFETY: Single-threaded test initialization; `ptr::dangling::<()>()` is a valid
        // non-null, aligned pointer for the zero-sized `TestSplitPolicy::Context = ()` that
        // outlives `pt`.
        assert_ok!(unsafe { pt.init(ptr::dangling()) });
        let _cleanup = zr::defer(|| {
            // SAFETY: Single-threaded test teardown of `pt`, unmapping any remaining test entries
            // before destroying the root page table.
            unsafe {
                let _ = pt.unmap_pages(VADDR_BASE, LARGE_PAGE_COUNT, ARCH_UNMAP_OPTION_NONE);
                pt.destroy(VAddr(0), 1usize << PML4_SHIFT);
            }
        });

        let ro_flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, never loaded into CR3, and `[VADDR_BASE,
        // VADDR_BASE + 2 MiB)` lies within the lower half.
        assert_ok!(unsafe {
            pt.map_pages_contiguous(VADDR_BASE, PADDR_BASE, LARGE_PAGE_COUNT, ro_flags)
        });
        expect_eq!(0u32, pt.policy().last_terminal_count.load(Ordering::Relaxed));
        expect_eq!(0u32, pt.policy().last_non_terminal_count.load(Ordering::Relaxed));
        expect_false!(pt.policy().last_full_shootdown.load(Ordering::Relaxed));
        expect_eq!(3usize, pt.pages.load(Ordering::Relaxed));

        // Protect just the first 4 KiB page to split the 2 MiB large page into a freshly allocated
        // unzeroed PT page pre-filled with present+global sentinel entries.
        let rw_flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, and never loaded into CR3.
        assert_ok!(unsafe { pt.protect_pages(VADDR_BASE, 1, rw_flags) });

        // Exactly 2 terminal invalidations should occur: the replaced large `PdL` entry and the
        // updated `PtL` entry 0 (no non-terminal invalidation or full shootdown from sentinels).
        expect_eq!(2u32, pt.policy().last_terminal_count.load(Ordering::Relaxed));
        expect_eq!(0u32, pt.policy().last_non_terminal_count.load(Ordering::Relaxed));
        expect_false!(pt.policy().last_full_shootdown.load(Ordering::Relaxed));
        expect_eq!(4usize, pt.pages.load(Ordering::Relaxed));

        for i in 0..NO_OF_PT_ENTRIES {
            let va = VAddr(VADDR_BASE.0 + i * page::SIZE);
            let expected_pa = PAddr(PADDR_BASE.0 + i * page::SIZE);
            let expected_flags = if i == 0 { rw_flags } else { ro_flags };

            let mut out_pa = MaybeUninit::<PAddr>::uninit();
            let mut out_flags = MaybeUninit::<ArchMmuFlags>::uninit();
            // SAFETY: `pt` is initialized, non-unified, and `va` lies within the lower half.
            assert_ok!(unsafe { pt.query_vaddr(va, Some(&mut out_pa), Some(&mut out_flags)) });
            // SAFETY: `query_vaddr` returned `Ok(())`, initializing both out-parameters.
            let (pa, flags) = unsafe { (out_pa.assume_init(), out_flags.assume_init()) };
            expect_eq!(expected_pa.0, pa.0);
            expect_eq!(expected_flags, flags);
        }

        // Inspect the raw split PT entries directly to confirm no sentinel global bit remains.
        {
            ksync::lock!(
                let _guard = pt.lock_lock_policy_with::<MutexOrderedPolicy>(pt.lock_order())
            );
            // SAFETY: `pt` is initialized and `pt.lock` is held.
            let root = unsafe { X86PageTable::<TestSplitPolicy>::table_from_ptr(pt.virt()) };
            let pml4_e = root[X86PageTable::<TestSplitPolicy>::vaddr_to_index(
                PageTableLevel::Pml4L,
                VADDR_BASE,
            )]
            .load(Ordering::Relaxed);
            expect_true!(is_page_present(pml4_e));
            expect_false!(is_large_page(pml4_e));
            if is_page_present(pml4_e) && !is_large_page(pml4_e) {
                // SAFETY: `pml4_e` was checked present and non-large and is owned by `pt` under
                // `pt.lock`.
                let pdp =
                    unsafe { X86PageTable::<TestSplitPolicy>::get_next_table_from_entry(pml4_e) };
                let pdp_e = pdp[X86PageTable::<TestSplitPolicy>::vaddr_to_index(
                    PageTableLevel::PdpL,
                    VADDR_BASE,
                )]
                .load(Ordering::Relaxed);
                expect_true!(is_page_present(pdp_e));
                expect_false!(is_large_page(pdp_e));
                if is_page_present(pdp_e) && !is_large_page(pdp_e) {
                    // SAFETY: `pdp_e` was checked present and non-large and is owned by `pt` under
                    // `pt.lock`.
                    let pd = unsafe {
                        X86PageTable::<TestSplitPolicy>::get_next_table_from_entry(pdp_e)
                    };
                    let pd_e = pd[X86PageTable::<TestSplitPolicy>::vaddr_to_index(
                        PageTableLevel::PdL,
                        VADDR_BASE,
                    )]
                    .load(Ordering::Relaxed);
                    expect_true!(is_page_present(pd_e));
                    expect_false!(is_large_page(pd_e));
                    if is_page_present(pd_e) && !is_large_page(pd_e) {
                        // SAFETY: `pd_e` was checked present and non-large and points to the split
                        // PT under `pt.lock`.
                        let split_pt = unsafe {
                            X86PageTable::<TestSplitPolicy>::get_next_table_from_entry(pd_e)
                        };
                        for (i, slot) in split_pt.iter().enumerate() {
                            let raw = slot.load(Ordering::Relaxed);
                            expect_eq!(0u64, raw & X86_MMU_PG_G);
                            expect_eq!((PADDR_BASE.0 + i * page::SIZE) as u64, raw & X86_PG_FRAME);
                        }
                    }
                }
            }
        }

        // Unmap the entire 2 MiB region and confirm all lower page table pages are freed.
        // SAFETY: `pt` is initialized and non-unified, and `ARCH_UNMAP_OPTION_NONE` does not
        // harvest accessed bits.
        assert_ok!(unsafe { pt.unmap_pages(VADDR_BASE, LARGE_PAGE_COUNT, ARCH_UNMAP_OPTION_NONE) });
        expect_eq!(3u32, pt.policy().last_non_terminal_count.load(Ordering::Relaxed));
        expect_true!(pt.policy().last_full_shootdown.load(Ordering::Relaxed));
        expect_eq!(1usize, pt.pages.load(Ordering::Relaxed));
    }

    /// Verifies `PteKind::NonTerminal` is reported when emptying a `PtL` unlinks `PdL`.
    #[test]
    fn unmap_reports_non_terminal_invalidation() {
        const VADDR_PD1_PAGE0: VAddr = VAddr(1usize << PD_SHIFT);
        const VADDR_PD1_PAGE1: VAddr = VAddr((1usize << PD_SHIFT) + page::SIZE);
        const VADDR_PD2_ANCHOR: VAddr = VAddr(2usize << PD_SHIFT);
        const PADDR_0: PAddr = PAddr(0x10_0000);
        const PADDR_1: PAddr = PAddr(0x10_1000);
        const PADDR_2: PAddr = PAddr(0x10_2000);

        let policy = TestSplitPolicy::new();
        // SAFETY: `test_paf` is `None`.
        stack_pin_init!(let pt = unsafe { X86PageTable::new_init(policy, None) });
        // SAFETY: Single-threaded test initialization; `ptr::dangling::<()>()` is valid for ZST
        // `TestSplitPolicy::Context = ()`.
        assert_ok!(unsafe { pt.init(ptr::dangling()) });
        let mut cleanup = zr::defer(|| {
            // SAFETY: Single-threaded early-exit teardown of inactive `pt`
            // (`ARCH_UNMAP_OPTION_NONE` never looks up synthetic physical addresses in PMM).
            unsafe {
                let _ = pt.unmap_pages(VADDR_PD1_PAGE0, 2, ARCH_UNMAP_OPTION_NONE);
                let _ = pt.unmap_pages(VADDR_PD2_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE);
                pt.destroy(VAddr(0), 1usize << PML4_SHIFT);
            }
        });

        let flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, and never loaded into CR3.
        assert_ok!(unsafe {
            pt.map_pages(VADDR_PD1_PAGE0, &[PADDR_0, PADDR_1], flags, ExistingEntryAction::Error)
        });
        // SAFETY: Same as above; mapping in `PD[2]` pins `PD`/`PDP`/`PML4`.
        assert_ok!(unsafe {
            pt.map_pages(VADDR_PD2_ANCHOR, &[PADDR_2], flags, ExistingEntryAction::Error)
        });
        expect_eq!(5usize, pt.pages.load(Ordering::Relaxed));

        // Unmap 1 of 2 leaf entries in `PD[1]`: `PtL` stays non-empty (1 terminal, 0 non-terminal).
        // SAFETY: `pt` is initialized, non-unified, inactive, and does not harvest accessed bits.
        assert_ok!(unsafe { pt.unmap_pages(VADDR_PD1_PAGE0, 1, ARCH_UNMAP_OPTION_NONE) });
        expect_eq!(1u32, pt.policy().last_terminal_count.load(Ordering::Relaxed));
        expect_eq!(0u32, pt.policy().last_non_terminal_count.load(Ordering::Relaxed));
        expect_false!(pt.policy().last_full_shootdown.load(Ordering::Relaxed));
        expect_eq!(5usize, pt.pages.load(Ordering::Relaxed));

        // Unmap the final leaf entry in `PD[1]`: `PtL` empties and unlinks `PD[1]` at `PdL` while
        // `PD[2]` keeps `PD`/`PDP`/`PML4` alive -> 1 terminal + 1 non-terminal, no `Pml4L`.
        // SAFETY: Same as above.
        assert_ok!(unsafe { pt.unmap_pages(VADDR_PD1_PAGE1, 1, ARCH_UNMAP_OPTION_NONE) });
        expect_eq!(1u32, pt.policy().last_terminal_count.load(Ordering::Relaxed));
        expect_eq!(1u32, pt.policy().last_non_terminal_count.load(Ordering::Relaxed));
        expect_false!(pt.policy().last_full_shootdown.load(Ordering::Relaxed));
        expect_eq!(4usize, pt.pages.load(Ordering::Relaxed));

        cleanup.cancel();
        // SAFETY: Same as above.
        expect_ok!(unsafe { pt.unmap_pages(VADDR_PD2_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE) });
        expect_eq!(1usize, pt.pages.load(Ordering::Relaxed));
        // SAFETY: Single-threaded teardown of empty inactive `pt`.
        unsafe { pt.destroy(VAddr(0), 1usize << PML4_SHIFT) };
    }

    /// Verifies `is_valid_vaddr` rejects all addresses on a zero-sized `(VAddr(0), 0)` aspace.
    #[test]
    fn zero_sized_aspace_is_valid_vaddr() {
        // SAFETY: `(VAddr(0), 0, 0)` is the valid unified-aspace sentinel permitted by
        // `X86ArchVmAspace::new_init`, and `test_paf` is `None`.
        stack_pin_init!(let aspace = unsafe {
            X86ArchVmAspace::new_init(VAddr(0), 0, 0, None)
        });
        expect_false!(aspace.is_valid_vaddr(VAddr(0)));
        expect_false!(aspace.is_valid_vaddr(VAddr(page::SIZE)));
        expect_false!(aspace.is_valid_vaddr(VAddr(usize::MAX)));
    }
}
