// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMU stage-1 device address space.

use core::pin::Pin;
use core::sync::atomic::Ordering;

use fbl::UniquePtr;
use kalloc::prelude::*;
use region_alloc::{AllowIncomplete, AllowOverlap, RegionSpan};
use zx_status::Status;

use super::constants::{PAGE_MASK, PAGE_SHIFT, PAGE_SIZE, PAGE_SIZE_USIZE};
use super::env::{PinnedVmoSource, SmmuEnv, SmmuPage, SmmuPinnedVmo, SmmuRawMutex};
use super::page_cache::PageCache;
use super::translation_table::{StartLevel, TranslationTableHelper, table_slice};
use super::vmsav8_64::{
    assert_table_page_addressable, get_table_entry_paddr, is_table_entry, is_valid_addr,
    is_valid_entry, make_page_entry, write_pte, zero_table_page,
};

/// Default maximum number of cached translation table pages retained by a [`DeviceAspace`] (`4`).
///
/// Try to keep around 4 pages in our page cache at all times. This way, if someone is frequently
/// pinning and unpinning a reasonably sized region (less than `2^18` pages), we'll always find the
/// pages we need in the cache (once the cache is hot), even if the mapping ends up straddling a
/// level 3 boundary. Note, this is assuming that our allocation does not also straddle a level 2
/// or level 1 boundary.
///
/// If that is ever a problem, one option would be to increase the cache to 6 pages total to avoid
/// the worst case thrash.
pub const DEFAULT_MAX_PAGE_CACHE_ENTRIES: u32 = 4;

type Region = region_alloc::Region<SmmuRawMutex>;
type RegionAllocator = region_alloc::RegionAllocator<SmmuRawMutex>;

/// An allocation in a device's aspace is a `UniquePtr` to a region from our region allocator.
type Allocation = UniquePtr<Region>;

/// Linear token representing an active stage-1 mapping in a [`DeviceAspace`].
///
/// Dropping the underlying region allocation directly would return its IOVA range to the region
/// allocator while leaving valid page-table descriptors and cached TLB entries in place. A
/// `MappingAllocation` can only be created by [`DeviceAspace::map`] and can only be disarmed by
/// [`DeviceAspace::unmap`] (either directly or after storing inside a [`MappedPin`] and extracting
/// via [`MappedPin::unmap`]).
///
/// # Panics
///
/// Dropping an unconsumed `MappingAllocation` panics via `assert!` in all build configurations.
#[must_use = "a MappingAllocation must be passed to DeviceAspace::unmap or MappedPin::new"]
pub struct MappingAllocation(Option<Allocation>);

impl MappingAllocation {
    #[inline]
    fn new(alloc: Allocation) -> Self {
        Self(Some(alloc))
    }

    /// Base device virtual address (IOVA) of this mapping.
    #[inline]
    pub fn base(&self) -> u64 {
        self.0.as_ref().expect("MappingAllocation must hold a region").base()
    }

    /// Size in bytes of this mapping.
    #[inline]
    pub fn size(&self) -> u64 {
        self.0.as_ref().expect("MappingAllocation must hold a region").size()
    }

    #[inline]
    fn into_raw(mut self) -> Allocation {
        self.0.take().expect("MappingAllocation must hold a region")
    }
}

impl Drop for MappingAllocation {
    fn drop(&mut self) {
        assert!(self.0.is_none(), "MappingAllocation dropped without calling DeviceAspace::unmap");
    }
}

/// Pinned memory, together with the mapping (if any) through which a device reaches it.
///
/// The memory goes back to its VMO, and from there to the PMM, when the [`SmmuPinnedVmo`] is
/// dropped. That must not happen while a device can still reach it. So the pin cannot be taken
/// out of this type on its own: the only way to it is [`MappedPin::unmap`], which first hands the
/// mapping to the caller's closure and only then gives up the pin, as an [`UnmappedPin`]. Because
/// the mapping is a linear [`MappingAllocation`], the closure itself cannot accidentally drop it
/// without calling [`DeviceAspace::unmap`].
///
/// What this does not cover is a BTI which bypasses translation: there is no mapping, and what
/// keeps a device from memory released by a leaked pin is the BTI having been put into fault
/// mode first. That order is still kept by the order of statements (and checked by the host
/// hardware models).
///
/// # Panics
///
/// Dropping a `MappedPin` panics (via `assert!`, including in release builds) if a mapping is
/// still attached -- including when overwriting an existing value (for example `*pin_mut() = ...`)
/// or discarding the result of [`MappedPin::take`]. Always consume an attached mapping through
/// [`MappedPin::unmap`] first.
#[derive(Default)]
pub struct MappedPin {
    vmo: SmmuPinnedVmo,
    mapping: Option<MappingAllocation>,
}

impl MappedPin {
    /// Constructs a `MappedPin` holding nothing.
    pub const fn empty() -> Self {
        Self { vmo: SmmuPinnedVmo::empty(), mapping: None }
    }

    /// Joins a pin to the mapping made for it (`None` for a BTI which does not translate).
    pub fn new(vmo: SmmuPinnedVmo, mapping: Option<MappingAllocation>) -> Self {
        Self { vmo, mapping }
    }

    /// Returns the pin, to look at but not to take.
    #[inline]
    pub fn vmo(&self) -> &SmmuPinnedVmo {
        &self.vmo
    }

    /// Returns `true` if this holds pinned memory.
    #[inline]
    pub fn has_vmo(&self) -> bool {
        self.vmo.has_vmo()
    }

    /// Returns the mapping, if there is one.
    #[inline]
    pub fn mapping(&self) -> Option<&MappingAllocation> {
        self.mapping.as_ref()
    }

    /// Returns `true` if a mapping is attached.
    #[inline]
    pub fn has_mapping(&self) -> bool {
        self.mapping.is_some()
    }

    /// Takes the contents, leaving this empty.
    #[inline]
    pub fn take(&mut self) -> Self {
        core::mem::take(self)
    }

    /// Removes the mapping, then gives up the pin.
    ///
    /// `unmap` is called with the mapping, if there is one. It must not return until no device
    /// can reach the memory through it: the descriptors cleared and cleaned, and the TLB
    /// invalidation completed (`DeviceAspace::unmap` with the BTI's invalidator).
    pub fn unmap(mut self, unmap: impl FnOnce(MappingAllocation)) -> UnmappedPin {
        if let Some(mapping) = self.mapping.take() {
            unmap(mapping);
        }
        UnmappedPin(self.vmo.take())
    }
}

impl Drop for MappedPin {
    fn drop(&mut self) {
        // Dropping a mapping would give its address range back while leaving the device able to
        // reach memory which is about to be unpinned. `unmap` is the only way out.
        assert!(self.mapping.is_none(), "MappedPin dropped with its mapping still attached");
    }
}

/// Pinned memory which no mapping reaches any more. See [`MappedPin`].
pub struct UnmappedPin(SmmuPinnedVmo);

impl UnmappedPin {
    /// Returns `true` if this holds pinned memory.
    #[inline]
    pub fn has_vmo(&self) -> bool {
        self.0.has_vmo()
    }

    /// Returns the pin, which the caller may now release.
    #[inline]
    pub fn into_vmo(self) -> SmmuPinnedVmo {
        self.0
    }
}

/// Trait implemented by SMMU context bank TLB invalidation helpers passed into
/// [`DeviceAspace::map`], [`DeviceAspace::unmap`], [`DeviceAspace::finalize_provisional_bits`],
/// and [`DeviceAspace::free_translation_tables`].
pub trait TlbInvalidator {
    /// Invalidates cached TLB entries covering `[base, base + size)` in this device address space,
    /// or the entire address space when `size == 0`.
    fn invalidate(&mut self, base: u64, size: u64);

    /// Invalidates all cached TLB entries associated with this device address space.
    #[inline]
    fn invalidate_all(&mut self) {
        self.invalidate(0, 0);
    }
}

/// No-op [`TlbInvalidator`] for teardown or unpowered/test address spaces where no live hardware
/// context bank can walk the translation tables.
pub(crate) struct NoOpTlbInvalidator;

impl TlbInvalidator for NoOpTlbInvalidator {
    fn invalidate(&mut self, _base: u64, _size: u64) {}
}

/// Manages a 3-level or 4-level VMSAv8-64 stage-1 translation table tree and IOVA region allocator
/// for an SMMU context bank.
pub struct DeviceAspace {
    aspace_start: u64,
    aspace_len: u64,
    /// Architectural VMSAv8-64 level of `root_tt_page` (`L1` for `<= 39`-bit input spaces, `L0`
    /// for `40..=48`-bit input spaces and provisional off-at-boot address spaces).
    start_level: StartLevel,
    max_cache_pages: u32,
    /// Reserved upper IOVA range (`[1 << provisional_bits, 1 << max_bits)`) held while an
    /// off-at-boot SMMUv2 has not yet been probed for `IDR2.UBS`.
    ///
    /// **Drop order**: declared before `avail_regions` (and explicitly cleared in `Drop::drop`) so
    /// the reserved region is always returned to `avail_regions` before `avail_regions` drops.
    provisional_cap: Option<Allocation>,
    // TODO(johngro): This is currently doing all of its bookkeeping using direct
    // heap allocations. Consider switching it to use a RegionPool slab allocator
    // instead.
    //
    // In Zircon Rust, `RegionAllocator` requires `PinInit` initialization because its internal
    // intrusive WAVL trees hold self-referential node pointers; storing it in a
    // `Pin<kalloc::Box<RegionAllocator>>` keeps `RegionAllocator` pinned at a stable heap address
    // while allowing `DeviceAspace` itself to be constructed and moved into a `kalloc::Box`.
    avail_regions: Pin<kalloc::Box<RegionAllocator>>,
    page_cache: PageCache,
    /// An instance of a helper class which holds state for us when we are
    /// performing operations like mapping/unmapping.
    tt_helper: TranslationTableHelper,
    /// We currently only use the VMSAv8-64 translation table format with 4k
    /// granules. This means that we have 3 or 4 levels of translation table
    /// (`L1..=L3` for `<= 39`-bit input spaces, `L0..=L3` for `40..=48`-bit
    /// input spaces), each with 512 64-bit table entries.
    ///
    /// As long as we are operating, we always hold onto (at least) the root page,
    /// which we model as an `SmmuPage` whose 4 KiB physical page contains 512
    /// 64-bit entries in the translation table.
    root_tt_page: Option<SmmuPage>,
}

impl DeviceAspace {
    /// Returns the architectural VMSAv8-64 4 KiB granule start level (`L1` for `<= 39`-bit input
    /// spaces, `L0` for `40..=48`-bit input spaces).
    #[inline]
    pub(crate) const fn start_level_for_end(aspace_end: u64) -> StartLevel {
        if aspace_end <= (1u64 << 39) { StartLevel::L1 } else { StartLevel::L0 }
    }

    /// Creates and initializes a new [`DeviceAspace`] covering `[aspace_start, aspace_start +
    /// aspace_len)` with up to `max_cache_pages` cached translation table pages.
    ///
    /// Note, the inclusive length of the address space should always fit within a 64-bit unsigned
    /// integer since the maximum coverage of a set of VMSAv8-64 page tables is 48 bits.
    pub fn create(
        aspace_start: u64,
        aspace_len: u64,
        max_cache_pages: u32,
    ) -> Result<kalloc::Box<Self>, Status> {
        // Address spaces must have a non-zero length, may not wrap, and must fit within the
        // 48-bit VMSAv8-64 input address range.
        let Some(aspace_end) = aspace_start.checked_add(aspace_len) else {
            return Err(Status::INVALID_ARGS);
        };
        if aspace_len == 0 || aspace_end > (1u64 << 48) {
            return Err(Status::INVALID_ARGS);
        }
        let start_level = Self::start_level_for_end(aspace_end);

        // Pre-allocate the `DeviceAspace` and `RegionAllocator` boxes and add the initial valid
        // address space region to `avail_regions` before checking out `root_tt_page` from
        // `PageCache`. Because `PageCache::drop` debug-asserts `in_flight_pages == 0`, allocating
        // `root_tt_page` last ensures no fallible step can drop `page_cache` while `root_tt_page`
        // is in flight.
        let mut uninit_aspace =
            kalloc::Box::<Self>::try_new_uninit().map_err(|_| Status::NO_MEMORY)?;

        let avail_regions =
            kalloc::Box::try_pin_init(RegionAllocator::init()).map_err(|_| Status::NO_MEMORY)?;

        // Attempt to add the region representing our valid address space to our
        // region allocator.
        avail_regions
            .add_region(RegionSpan { base: aspace_start, size: aspace_len }, AllowOverlap::No)?;

        // Allocate a page from the PMM to serve as the root translation table page.
        let mut page_cache = PageCache::new();
        let root_tt_page = page_cache.get_page()?;
        // The root table is named by `TTBR0` (SMMUv2) or a context descriptor (SMMUv3), not by
        // a table descriptor, so `make_table_entry` never sees it.
        assert_table_page_addressable(root_tt_page.paddr());

        uninit_aspace.write(Self {
            aspace_start,
            aspace_len,
            start_level,
            max_cache_pages,
            provisional_cap: None,
            avail_regions,
            page_cache,
            tt_helper: TranslationTableHelper::new(),
            root_tt_page: Some(root_tt_page),
        });
        // SAFETY: `uninit_aspace` was initialized by `MaybeUninit::write` above.
        let aspace = unsafe { uninit_aspace.assume_init() };

        Ok(aspace)
    }

    /// Creates a provisional [`DeviceAspace`] for an off-at-boot SMMUv2 whose upstream bus width
    /// (`IDR2.UBS`) is not yet known.
    ///
    /// The underlying allocator spans `[aspace_start, 1 << max_bits)` with a 4-level (`L0`) root
    /// (requiring `max_bits > 39`), while `[1 << provisional_bits, 1 << max_bits)` is reserved in
    /// `provisional_cap` so pre-probe allocations stay strictly within
    /// `[aspace_start, 1 << provisional_bits)` (guaranteed valid for any architectural
    /// `IDR2.UBS >= 32`). Because the provisional `TCR.T0SZ = 32` paired with an `L0` root would
    /// mis-walk on live hardware (`T0SZ` in `25..=33` starts at `L1`), this state must exist only
    /// in `RegShadow` while the instance is unpowered. On first power-on,
    /// [`Self::finalize_provisional_bits`] releases the cap and trims the unneeded tail in-place
    /// without allocating memory, promoting `L0[0]` to `L1` if `actual_bits <= 39`, before
    /// `hw_replay_bank` writes the shadow to hardware.
    pub fn create_provisional(
        aspace_start: u64,
        provisional_bits: u32,
        max_bits: u32,
        max_cache_pages: u32,
    ) -> Result<kalloc::Box<Self>, Status> {
        if provisional_bits < 32 || max_bits <= 39 || provisional_bits >= max_bits || max_bits > 48
        {
            return Err(Status::INVALID_ARGS);
        }
        let provisional_end = 1u64 << provisional_bits;
        let max_end = 1u64 << max_bits;
        if provisional_end <= aspace_start {
            return Err(Status::INVALID_ARGS);
        }
        let start_level = Self::start_level_for_end(max_end);

        let mut uninit_aspace =
            kalloc::Box::<Self>::try_new_uninit().map_err(|_| Status::NO_MEMORY)?;

        // Declare `avail_regions` before `provisional_cap` so local LIFO drop on any error below
        // returns `provisional_cap` to `avail_regions` before `avail_regions` drops.
        let avail_regions =
            kalloc::Box::try_pin_init(RegionAllocator::init()).map_err(|_| Status::NO_MEMORY)?;

        avail_regions.add_region(
            RegionSpan { base: aspace_start, size: max_end - aspace_start },
            AllowOverlap::No,
        )?;
        let provisional_cap = avail_regions.get_region_specific(RegionSpan {
            base: provisional_end,
            size: max_end - provisional_end,
        })?;

        let mut page_cache = PageCache::new();
        let root_tt_page = page_cache.get_page()?;
        assert_table_page_addressable(root_tt_page.paddr());

        uninit_aspace.write(Self {
            aspace_start,
            aspace_len: provisional_end - aspace_start,
            start_level,
            max_cache_pages,
            provisional_cap: Some(provisional_cap),
            avail_regions,
            page_cache,
            tt_helper: TranslationTableHelper::new(),
            root_tt_page: Some(root_tt_page),
        });
        // SAFETY: `uninit_aspace` was initialized by `MaybeUninit::write` above.
        let aspace = unsafe { uninit_aspace.assume_init() };

        Ok(aspace)
    }

    /// Maps `pinned_vmo` into this device address space with `perms`, optionally at the specific
    /// IOVA `location`.
    pub fn map(
        &mut self,
        pinned_vmo: &impl PinnedVmoSource,
        perms: u32,
        tlb_inval_op: &mut impl TlbInvalidator,
        location: Option<u64>,
    ) -> Result<MappingAllocation, Status> {
        // All requests have to be:
        //
        // 1) page aligned.
        // 2) integer multiple of our page size.
        // 3) for at least one page.
        let mut offset = pinned_vmo.offset();
        let size = pinned_vmo.size();
        if (offset & PAGE_MASK) != 0 || (size & PAGE_MASK) != 0 || size == 0 {
            return Err(Status::INVALID_ARGS);
        }

        if let Some(loc) = location
            && (loc & PAGE_MASK) != 0
        {
            return Err(Status::INVALID_ARGS);
        }

        // I'm not sure what a legit maximum allocation size is, but 2^32 pages is too
        // much.
        if (size >> PAGE_SHIFT) > (u32::MAX as u64) {
            return Err(Status::INVALID_ARGS);
        }

        // First, attempt to reserve a region in our address space bookkeeping. If
        // our user has asked for a specific location, try to allocate the region
        // there. Otherwise, just ask for any region which can fit our mapping.
        let alloc = if let Some(loc) = location {
            // If the base + size overflows the address space, then this is an invalid
            // request.
            let Some(exclusive_end) = loc.checked_add(size) else {
                return Err(Status::INVALID_ARGS);
            };

            // If the proposed region lies outside the aspace valid address range in any
            // way, return `INVALID_ARGS` instead of `ALREADY_EXISTS`, to make it clear that
            // the request was malformed, not that it collided with an existing
            // allocation.
            debug_assert!(exclusive_end > 0);
            if loc < self.first_valid_address() || (exclusive_end - 1) > self.last_valid_address() {
                return Err(Status::INVALID_ARGS);
            }

            self.avail_regions.get_region_specific(RegionSpan { base: loc, size }).map_err(
                |status| {
                    // When the region allocator library cannot find a place for our
                    // allocation, it will return `ZX_ERR_NOT_FOUND`. If this happens when our
                    // user is managing their own address space, return `ZX_ERR_ALREADY_EXISTS`
                    // instead, to more clearly indicate a collision.
                    if status == Status::NOT_FOUND { Status::ALREADY_EXISTS } else { status }
                },
            )?
        } else {
            self.avail_regions.get_region(size, PAGE_SIZE)?
        };

        // Now use our `TranslationTableHelper` helper to populate our translation
        // tables. If something goes wrong during this process, hand our allocation
        // off to `unmap` to undo the changes we have made before we get out.
        let alloc = MappingAllocation::new(alloc);
        let root_tt_page = self.root_tt_page.expect("root_tt_page must be valid during map");
        let alloc_base = alloc.base();
        let page_total = (size >> PAGE_SHIFT) as u32;

        let populate_res: Result<(), Status> = (|| {
            for i in 0..page_total {
                // Start by looking up the physical address at our current offset.
                let phys_tgt = pinned_vmo.lookup_contiguous(offset, PAGE_SIZE)?;

                // A page descriptor holds a 48-bit output address, and `make_page_entry` masks
                // to it. A page above that would be mapped as some other, lower page, which is
                // a device given memory it was never granted, so refuse it instead. (No system
                // this runs on has RAM there; one with 52-bit physical addresses would, and
                // this driver does not do the descriptor format which reaches it.)
                if !is_valid_addr(phys_tgt) {
                    core::hint::cold_path();
                    return Err(Status::NOT_SUPPORTED);
                }

                // If this is the first page, we need to initialize our helper with the
                // starting device virtual address. Otherwise, we need to advance it.
                //
                // SAFETY: `root_tt_page` is a root translation table page at `self.start_level`,
                // `alloc_base` is page-aligned and within the input range of `self.start_level`,
                // and all intermediate table pages reachable from it are valid, live 4 KiB
                // translation table pages checked out from `self.page_cache` and exclusively
                // managed by `self`.
                unsafe {
                    if i == 0 {
                        self.tt_helper.initialize_for_map(
                            self.start_level,
                            alloc_base,
                            root_tt_page,
                            &mut self.page_cache,
                        )?;
                    } else {
                        self.tt_helper.advance(
                            self.aspace_start,
                            self.aspace_len,
                            &self.avail_regions,
                            &mut self.page_cache,
                        )?;
                    }

                    // Success. Create our new entry and advance our offset by a page.
                    self.tt_helper.assign_page_entry(make_page_entry(phys_tgt, perms));
                }
                offset += PAGE_SIZE;
            }
            Ok(())
        })();

        if let Err(err) = populate_res {
            self.unmap(alloc, tlb_inval_op);
            return Err(err);
        }

        // We're done and success is now guaranteed. Finish the operation, flushing
        // the pages for any levels which still have dirty entries from CPU cache to
        // physical memory.
        //
        // SAFETY: `self.tt_helper` was initialized above and all table pages referenced by it are
        // live 4 KiB translation table pages owned by `self`.
        unsafe {
            self.tt_helper.finish_operation(
                self.aspace_start,
                self.aspace_len,
                &self.avail_regions,
                &mut self.page_cache,
            );
        }

        // Deliberately no TLB or walk-cache invalidation here (`tlb_inval_op` is only used on the
        // `populate_res` rollback path above):
        // - Every descriptor written by `map` transitions strictly from invalid (`0`) to valid
        //   inside a freshly reserved IOVA region, using zero-initialized table pages from
        //   `self.page_cache`, and `finish_operation` has cleaned all dirty cache lines (ending
        //   with `dsb sy`).
        // - Neither SMMUv2 (IHI 0062D.c section 5.4.1) nor SMMUv3 (IHI 0070H.a section 3.21.1)
        //   permits caching invalid/faulting translation table or walk-cache entries ("the TLBs
        //   must not hold entries that directly cause Translation faults, Address Size faults, or
        //   Access Flag faults").
        // - Prior mappings at any overlapping IOVA or reclaimed table page were already cleared,
        //   cache-cleaned, and non-leaf TLB-invalidated in `DeviceAspace::unmap` before the IOVA
        //   region was returned to `avail_regions` or any table page was returned to `page_cache`.
        Ok(alloc)
    }

    /// Unmaps `alloc` from this device address space, invalidating TLB entries via `tlb_inval_op`
    /// before trimming the page cache.
    pub fn unmap(&mut self, alloc: MappingAllocation, tlb_inval_op: &mut impl TlbInvalidator) {
        let alloc = alloc.into_raw();
        // Start by caching our allocation's device virtual address and size. Then
        // return the allocation to the region allocator.
        //
        // Every time we remove a translation table entry from one of the translation
        // levels, we will mark the level as being dirty. Every time we finish with
        // a page at a given level, either because we advance to the next page or
        // because we are at the end of the operation, we can test the region map to
        // see if the virtual address range covered by the page level is available for
        // allocation. If it is, we know that the translation table page is no longer
        // in use by any other allocation, and we can put it on the list to return to
        // the PMM after TLB invalidation.
        debug_assert_eq!(alloc.base() & PAGE_MASK, 0);
        debug_assert_eq!(alloc.size() & PAGE_MASK, 0);

        let base = alloc.base();
        let size = alloc.size();
        let mut addr = base;
        drop(alloc);

        // We don't permit mappings of 2^32 pages or more (and even that would be
        // pretty extreme). `map` refuses anything above `u32::MAX` pages, so nothing larger can
        // be here to unmap.
        debug_assert!((size >> PAGE_SHIFT) <= (u32::MAX as u64));

        let root_tt_page = self.root_tt_page.expect("root_tt_page must be valid during unmap");
        // SAFETY: `root_tt_page` is a root translation table page at `self.start_level`, `addr` is
        // page-aligned and within the input range of `self.start_level`, and all intermediate
        // table pages reachable from it are valid, live 4 KiB translation table pages checked out
        // from `self.page_cache` and exclusively managed by `self`.
        let init_res = unsafe {
            self.tt_helper.initialize_for_unmap(
                self.start_level,
                addr,
                root_tt_page,
                &mut self.page_cache,
            )
        };
        debug_assert_eq!(init_res, Ok(())); // Init for an unmap can never fail.

        debug_assert!(base.checked_add(size).is_some_and(|end| end > base));
        let last = base + size;
        while addr < last {
            // If we have pages for all active translation levels, then go ahead and
            // invalidate the entry for this page, then advance the indices.
            //
            // Otherwise, we should be finished. Why? Because when we perform any map
            // operation, there are only two options.
            //
            // 1) We succeeded and we had pages in the translation table which cover the
            //    entire region from `[map.start, map.end)`.
            // 2) We failed, and we only have pages covering `[map.start, X)` where
            //    `X < map.end`.
            //
            // In the case of #1 (a successful mapping), we should never hit a point in
            // the translation table where we are missing a page. In the case of #2 (we
            // are cleaning up after a failed mapping), as soon as we hit either a
            // missing page, or a non-valid Page entry, we have to be done.
            //
            // SAFETY: `self.tt_helper` was initialized above and all table pages referenced by it
            // are valid, live 4 KiB translation table pages owned by `self`.
            unsafe {
                if self.tt_helper.current_page_entry_valid() {
                    self.tt_helper.assign_page_entry(0);
                    addr += PAGE_SIZE;
                    // Move on to the next page of the mapping, if there is one. We never advance
                    // past our own mapping (nor does `map`): the tables this mapping used are
                    // flushed and reclaimed by `finish_operation` below, and there is nothing to
                    // step to after a mapping which ends at the very top of the address space.
                    if addr < last {
                        let advance_res = self.tt_helper.advance(
                            self.aspace_start,
                            self.aspace_len,
                            &self.avail_regions,
                            &mut self.page_cache,
                        );
                        // Advance during an unmap can never fail.
                        debug_assert_eq!(advance_res, Ok(()));
                    }
                } else {
                    break;
                }
            }
        }

        // Finish the operation (flushing the CPU cache where needed), then invalidate
        // the TLBs for the region we just unmapped. After this, there should be no
        // entries (either in physical memory or in TLB cache) which refer to any of
        // the pages we may have returned to the page cache. We can now trim the page
        // cache and be done.
        //
        // SAFETY: `self.tt_helper` was initialized above and all table pages referenced by it are
        // valid, live 4 KiB translation table pages owned by `self`.
        unsafe {
            self.tt_helper.finish_operation(
                self.aspace_start,
                self.aspace_len,
                &self.avail_regions,
                &mut self.page_cache,
            );
        }
        tlb_inval_op.invalidate(base, size);
        self.page_cache.trim(self.max_cache_pages);
    }

    /// Finalizes a provisional [`DeviceAspace`] created by [`Self::create_provisional`] once an
    /// off-at-boot SMMUv2 is powered on for the first time and probes `IDR2.UBS`.
    ///
    /// Releases `provisional_cap`, trims any unused tail `[1 << actual_bits, max_end)` in place
    /// (zero heap allocations, infallible for any valid `actual_bits` in `provisional_bits..=max_bits`),
    /// and promotes `L0[0]` to the root `L1` table when `actual_bits <= 39`, returning the old
    /// `L0` page to the page cache.
    ///
    /// # Safety
    ///
    /// No live hardware context bank may walk the previous `L0` root table (or hold cached walk
    /// entries referencing it) until the caller rewrites `TTBR0`/`TCR.T0SZ` to the finalized root
    /// (for example, the bank is not live in `RegShadow` and a global `TLBIALL` has drained the
    /// TLB before `hw_replay_bank`).
    pub(crate) unsafe fn finalize_provisional_bits(
        &mut self,
        actual_bits: u32,
        tlb_inval_op: &mut impl TlbInvalidator,
    ) -> Result<(), Status> {
        if !(32..=48).contains(&actual_bits) {
            return Err(Status::INVALID_ARGS);
        }
        let new_end = 1u64 << actual_bits;
        if new_end <= self.aspace_start {
            return Err(Status::INVALID_ARGS);
        }
        let Some(cap) = self.provisional_cap.as_ref() else {
            return Err(Status::BAD_STATE);
        };
        let cap_base = cap.base();
        let max_end = cap_base + cap.size();
        if new_end < cap_base || new_end > max_end {
            return Err(Status::INVALID_ARGS);
        }

        // Release `[cap_base, max_end)` back into `avail_regions`, then trim `[new_end, max_end)`
        // off the end. Because `provisional_cap` exclusively held `[cap_base, max_end)`, no active
        // allocation can exist there and `[new_end, max_end)` is guaranteed to match or trim the
        // tail of a single available region without heap allocation.
        let cap = self.provisional_cap.take().unwrap();
        drop(cap);
        if new_end < max_end {
            self.avail_regions
                .subtract_region(
                    RegionSpan { base: new_end, size: max_end - new_end },
                    AllowIncomplete::No,
                )
                .expect("provisional cap tail subtraction is infallible");
        }
        self.aspace_len = new_end - self.aspace_start;

        let new_start_level = Self::start_level_for_end(new_end);
        if new_start_level == StartLevel::L1 && self.start_level == StartLevel::L0 {
            let old_root =
                self.root_tt_page.expect("root_tt_page must be valid in finalize_provisional_bits");
            let old_root_vaddr = SmmuEnv::paddr_to_physmap(old_root.paddr());
            let maybe_l1_pa = {
                // SAFETY: `old_root` is a live 4 KiB translation table page checked out from
                // `self.page_cache` and exclusively owned by `self`, so `old_root_vaddr` is
                // non-zero, 4 KiB-aligned (hence 8-byte aligned), and valid for atomic 64-bit
                // accesses for the duration of this block (which ends before `return_page`/`trim`).
                let l0_table = unsafe { table_slice(old_root_vaddr) };
                // `provisional_cap` prevented any allocation at or above `cap_base <= 512 GiB`
                // (`L0[1]`), so `L0[1..512]` are guaranteed zero.
                for (idx, slot) in l0_table.iter().enumerate().skip(1) {
                    assert_eq!(slot.load(Ordering::Relaxed), 0, "non-zero L0[{idx}]");
                }
                let e0 = l0_table[0].load(Ordering::Relaxed);
                if is_valid_entry(e0) {
                    assert!(is_table_entry(e0));
                    let l1_pa = get_table_entry_paddr(e0);
                    write_pte(&l0_table[0], 0, 0);
                    Some(l1_pa)
                } else {
                    assert_eq!(e0, 0);
                    None
                }
            };
            if let Some(l1_pa) = maybe_l1_pa {
                let l1_page = SmmuEnv::paddr_to_page(l1_pa)
                    .expect("valid L0[0] table descriptor must point to a valid SmmuPage");
                // SAFETY: `old_root_vaddr` is the valid physmap address of `old_root`; only
                // `L0[0]` (the first 8 bytes) was modified, and `L0[1..512]` were already zero
                // and PoC-clean from `PageCache`.
                unsafe {
                    SmmuEnv::clean_dcache_range(old_root_vaddr, core::mem::size_of::<u64>());
                }
                tlb_inval_op.invalidate_all();
                // SAFETY: `old_root` was checked out from `self.page_cache`, is unlinked, its
                // 4 KiB contents are zeroed and cleaned to the PoC, and by our `# Safety`
                // precondition no live hardware context bank can walk `old_root` (or retain
                // cached walks referencing it) before `TTBR0` is rewritten.
                unsafe {
                    self.page_cache.return_page(old_root);
                }
                self.page_cache.trim(self.max_cache_pages);
                self.root_tt_page = Some(l1_page);
            }
            self.start_level = StartLevel::L1;
        }
        Ok(())
    }

    /// Recursively walks all translation table pages and returns them to the PMM, invalidating all
    /// TLB entries via `tlb_inval_op` and trimming the [`PageCache`] to zero pages.
    ///
    /// This must be done exactly once in the life of a [`DeviceAspace`] object, just before
    /// shutdown.
    pub fn free_translation_tables(&mut self, tlb_inval_op: &mut impl TlbInvalidator) {
        // Recursively zero-out all of the PTE levels.
        let root_page =
            self.root_tt_page.expect("root_tt_page must be non-null in free_translation_tables");
        self.free_translation_tables_helper(root_page, self.start_level.as_usize() as u32);

        // Then invalidate the TLBs and finally return all of the pages from the cache
        // to the PMM.
        tlb_inval_op.invalidate_all();
        self.page_cache.trim(0);
    }

    /// The internal helper which performs the actual recursive walk. Note that
    /// this is true recursion (actual stack levels and everything), but is
    /// considered to be OK in the kernel as the max recursion depth is only 4.
    fn free_translation_tables_helper(&mut self, table_page: SmmuPage, level: u32) {
        // Never recurse past the Table/Block descriptors level of things (levels [0-2]).
        debug_assert!(level < 3);

        // Our page is a table of 512 64-bit entries. Set up an alias to easily
        // access the entries.
        let table_vaddr = SmmuEnv::paddr_to_physmap(table_page.paddr());
        // SAFETY: `table_vaddr` is the valid physmap virtual address of an L0..L2 table page.
        let table = unsafe { table_slice(table_vaddr) };

        // Check all of the entries in this page. If any of them are valid, recurse
        // into the page if we have not hit the leaf-node level of things, and then
        // (either way) return the page to the PMM.
        for (i, slot) in table.iter().enumerate() {
            let e = slot.load(Ordering::Relaxed);
            if is_valid_entry(e) {
                debug_assert!(is_table_entry(e));

                let next_pa = get_table_entry_paddr(e);
                let next_va = SmmuEnv::paddr_to_physmap(next_pa);
                let next_vm_page = SmmuEnv::paddr_to_page(next_pa)
                    .expect("valid table descriptor must point to a valid SmmuPage");

                // Descend if needed.
                if level < 2 {
                    self.free_translation_tables_helper(next_vm_page, level + 1);
                } else {
                    // This is a level 2 entry pointing to a level 3 page. We are not going
                    // to walk every entry in the level 3 page, so explicitly zero out the
                    // level 3 page before proceeding.
                    //
                    // `PageCache::return_page` requires (`# Safety`) that every returned page be
                    // zeroed and cleaned to the Point of Coherency so the cache can hand it out
                    // again as-is. In this teardown path every page goes straight back to the PMM
                    // in `free_translation_tables` after TLB invalidation (so nothing is reused
                    // from the cache here), and no table page is freed before that invalidation;
                    // the zero and clean are kept to uphold `return_page`'s safety precondition
                    // without carving out an exception.
                    debug_assert_eq!(level, 2);
                    // SAFETY: `next_va` is the valid physmap virtual address of an L3 page table
                    // page.
                    unsafe {
                        zero_table_page(next_va);
                    }
                }

                // Zero out the entry.
                write_pte(slot, 0, level);

                // Flush the (now zero) page, and add the page to our page cache. We will
                // free the entire page cache all at once when we are done. Note: the
                // fact that we are flushing all of this from leaf -> root is just an
                // artifact of our recursive depth first traversal, it is not important
                // for correctness. Also note, this is rooted in the fact that we will never
                // return translation table pages to the PMM until after we have finished and
                // invalidated the TLBs. Even if a TLB entry, or stale PTE entry
                // references a page, that page will be in the cache, not the PMM pool.
                // SAFETY: `next_vm_page` was checked out from `self.page_cache`, is unlinked, and
                // its 4 KiB contents at `next_va` are zeroed and cleaned to the PoC.
                unsafe {
                    SmmuEnv::clean_dcache_range(next_va, PAGE_SIZE_USIZE);
                    self.page_cache.return_page(next_vm_page);
                }
            } else {
                // If an entry is not valid, we should have stored all zeros there.
                debug_assert_eq!(
                    e, 0,
                    "Bad Invalid Entry {e:#010x} (table {table_vaddr:#x}, level {level}, index {i})"
                );
            }
        }

        // If this is the top level, then the page we were given should be the root
        // page. Flush it out of the CPU cache and add it back to the page cache,
        // then zero out the bookkeeping.
        if level == self.start_level.as_usize() as u32 {
            debug_assert_eq!(self.root_tt_page, Some(table_page));
            // SAFETY: `table_page` is `self.root_tt_page` checked out from `self.page_cache`, is
            // unlinked, and its 4 KiB contents at `table_vaddr` are zeroed and cleaned to the PoC.
            unsafe {
                SmmuEnv::clean_dcache_range(table_vaddr, PAGE_SIZE_USIZE);
                self.page_cache.return_page(table_page);
            }
            self.root_tt_page = None;
        }
    }

    /// Returns the architectural VMSAv8-64 level of `root_tt_page` (`0` or `1`).
    #[inline]
    pub const fn start_level(&self) -> usize {
        self.start_level.as_usize()
    }

    /// Returns the physical address of the root (`L0` or `L1`) translation table page.
    ///
    /// Must not be called after [`DeviceAspace::free_translation_tables`]: it is a (debug-asserted)
    /// error to ask for the root table of an address space which no longer has one. Release builds
    /// return `0` in that case.
    #[inline]
    pub fn root_tt_paddr(&self) -> u64 {
        debug_assert!(self.root_tt_page.is_some());
        self.root_tt_page.map_or(0, |page| page.paddr())
    }

    /// Returns a reference to this address space's [`PageCache`].
    #[inline]
    pub const fn page_cache(&self) -> &PageCache {
        &self.page_cache
    }

    /// Limits the number of further translation table pages this address space may fetch from the
    /// PMM. See [`PageCache::set_test_alloc_budget`].
    #[cfg(any(ktest, not(is_kernel)))]
    #[inline]
    pub fn set_test_alloc_budget(&mut self, budget: Option<u32>) {
        self.page_cache.set_test_alloc_budget(budget);
    }

    /// Returns a reference to this address space's [`RegionAllocator`].
    #[cfg(any(ktest, not(is_kernel)))]
    #[inline]
    pub fn avail_regions(&self) -> &RegionAllocator {
        &self.avail_regions
    }

    /// Returns the translation granule shift in bits (`12` for 4 KiB pages).
    #[inline]
    pub const fn granule_size_bits(&self) -> u32 {
        PAGE_SHIFT
    }

    /// Returns the first valid IOVA in this device address space (`aspace_start`).
    #[inline]
    pub const fn first_valid_address(&self) -> u64 {
        self.aspace_start
    }

    /// Returns the inclusive last valid IOVA in this device address space
    /// (`aspace_start + aspace_len - 1`).
    #[inline]
    pub const fn last_valid_address(&self) -> u64 {
        debug_assert!(self.aspace_len > 0);
        self.aspace_start + self.aspace_len - 1
    }

    /// Returns the length in bytes of this device address space.
    #[inline]
    pub const fn aspace_len(&self) -> u64 {
        self.aspace_len
    }
}

impl Drop for DeviceAspace {
    fn drop(&mut self) {
        // Release any unfinalized provisional cap back into `avail_regions` before `avail_regions`
        // drops (in addition to field declaration order).
        self.provisional_cap = None;
        // By the time that we destruct, our translation tables must have already been freed.
        debug_assert!(self.root_tt_page.is_none());
        debug_assert_eq!(self.page_cache.cache_entries(), 0);
        debug_assert_eq!(self.page_cache.in_flight_pages(), 0);
    }
}
