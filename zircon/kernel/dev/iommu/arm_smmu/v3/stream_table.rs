// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The SMMUv3 stream table: the in-memory table, indexed by StreamID, which tells the hardware
//! what to do with each stream (Arm IHI 0070H.a sections 3.3.1, 5.1 and 5.2).
//!
//! A [`StreamTable`] is owned by its [`SmmuV3`](super::smmu::SmmuV3) and guarded by
//! `SmmuV3::lock`. It owns every page of the table for the life of the `SmmuV3`: second-level
//! ("leaf") pages are allocated on demand and never freed before the table itself is dropped.
//! That is what lets a [`StreamGroup`](super::stream_group::StreamGroup) keep pointers to its
//! entries.
//!
//! The table itself only ever writes an entry while initializing a new leaf, before the leaf is
//! reachable by the hardware. After that, an entry is written only by the `StreamGroup` which
//! claims it.
//!
//! The one exception is a table built before its hardware could be looked at, for an SMMU which
//! is off at boot ([`StreamTable::init_provisional`]). It is always built with a level 1 table,
//! which costs nothing to get wrong: a leaf is the same page of entries whichever format the
//! hardware turns out to use. [`StreamTable::finalize`] then makes it what the hardware needs,
//! while the hardware is still disabled.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use zx_status::Status;

use super::registers::{STRTAB_FMT_2LEVEL, STRTAB_FMT_LINEAR, StrtabBase, StrtabBaseCfg};
use super::structures::{
    CFG_STRUCT_DWORDS, CFG_STRUCTS_PER_PAGE, CfgStruct, L1_DESCS_PER_PAGE, L1Std, STRTAB_SPLIT,
    SteDw0, SteDw1, cfg_struct_in_page, clean_dwords, page_dwords, store_dw, zero_and_clean_page,
};
use super::utils::MAX_STREAM_ID_BITS;
use crate::arm_smmu::common::env::{HwStructKind, SmmuEnv};
use crate::arm_smmu::common::vmsav8_64::assert_table_page_addressable;
use crate::arm_smmu::common::{PAGE_SHIFT, PAGE_SIZE, PAGE_SIZE_USIZE};

/// The in-memory stream table of one SMMU.
pub struct StreamTable {
    // Number of StreamID bits the table covers (`SMMU_STRTAB_BASE_CFG.LOG2SIZE`).
    sid_bits: u32,
    // Whether there is a level 1 table. If not, the table is linear and a single leaf page.
    two_level: bool,
    // Physical address of the level 1 table (two-level) or of the only leaf (linear). Zero
    // until `init`.
    root_paddr: u64,
    // Number of contiguous pages at `root_paddr`.
    root_pages: usize,
    // Zero, or the leaf which the hardware uses as a linear table although we have a level 1
    // table of our own: a provisional table whose hardware turned out to need the linear format.
    // The level 1 table is then only our index of the leaves, and the hardware never sees it.
    linear_leaf_paddr: u64,
    // The constant doubleword 1 written to every entry.
    ste_dw1: SteDw1,
}

impl Default for StreamTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamTable {
    /// Constructs a stream table with no memory. [`StreamTable::init`] makes it usable.
    pub const fn new() -> Self {
        Self {
            sid_bits: 0,
            two_level: false,
            root_paddr: 0,
            root_pages: 0,
            linear_leaf_paddr: 0,
            ste_dw1: SteDw1::from_value(0),
        }
    }

    /// Allocates a table for hardware which cannot be looked at yet, covering `sid_bits`
    /// StreamID bits with `ste_dw1` in every entry for now.
    ///
    /// Leaves are added, and entries claimed, as for any table. [`StreamTable::finalize`] must be
    /// called before the hardware is given the table.
    pub fn init_provisional(&mut self, sid_bits: u32, ste_dw1: SteDw1) -> Result<(), Status> {
        // Always with a level 1 table, however few StreamID bits are wanted.
        self.init(sid_bits.max(STRTAB_SPLIT + 1), true, ste_dw1)?;
        self.sid_bits = sid_bits;
        Ok(())
    }

    /// Makes a provisional table fit its hardware, which must be disabled: it covers
    /// `sid_bits` StreamID bits, supports two-level tables or not, and needs `ste_dw1` in every
    /// entry.
    ///
    /// `sid_bits` may be smaller than the table was built for. Entries beyond it stay where
    /// they are, claimed by whoever claimed them; the hardware is never told of them.
    ///
    /// May be called again after a failure (`NO_MEMORY`, or `NOT_SUPPORTED` for hardware which
    /// needs a two-level table and has none).
    pub fn finalize(
        &mut self,
        sid_bits: u32,
        two_level_supported: bool,
        ste_dw1: SteDw1,
    ) -> Result<(), Status> {
        assert!(self.is_initialized() && self.two_level);
        if sid_bits > STRTAB_SPLIT && !two_level_supported {
            return Err(Status::NOT_SUPPORTED);
        }
        if sid_bits > STRTAB_SPLIT {
            assert!((1usize << (sid_bits - STRTAB_SPLIT)) <= self.l1_capacity());
        }
        // The linear format is one leaf, the first. Make sure there is one.
        if sid_bits <= STRTAB_SPLIT {
            self.ensure_leaf(0)?;
        }
        // Nothing has read any entry yet, so doubleword 1 can simply be stored again. Leaves
        // made from here on get the new value.
        if ste_dw1 != self.ste_dw1 {
            self.ste_dw1 = ste_dw1;
            for index in 0..self.l1_capacity() {
                let l1 = L1Std::from_value(self.l1_slot_at(index).load(Ordering::Relaxed));
                if !l1.is_valid() {
                    continue;
                }
                // SAFETY: The leaf is a page-aligned (and thus 8-byte-aligned), fully initialized
                // 4 KiB PMM page owned by `self` that stays allocated until `self` is dropped. No
                // `&mut` references to this page exist: `StreamGroup` only accesses `ste[0]` via
                // shared `&CfgStruct` (`&[AtomicU64; 8]`), while we only write disjoint `ste[1]`
                // elements via `&AtomicU64` with the SMMU hardware disabled.
                let dwords = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(l1.leaf_paddr())) };
                for ste in dwords.as_chunks::<CFG_STRUCT_DWORDS>().0 {
                    store_dw(&ste[1], HwStructKind::StreamEntry, ste_dw1.reg_value());
                }
                // Not relied on for its `dsb sy`: the hardware is disabled, and is only enabled
                // again by a register write which has a barrier of its own before it.
                clean_dwords(dwords);
            }
        }
        if sid_bits <= STRTAB_SPLIT {
            self.linear_leaf_paddr = self.leaf_paddr(0).expect("leaf 0 was ensured above");
        }
        self.sid_bits = sid_bits;
        Ok(())
    }

    /// Allocates the table for `sid_bits` bits of StreamID.
    ///
    /// With at most 6 bits the table is linear and a single page. Otherwise it is two-level,
    /// which the hardware must support (`two_level_supported`); the architecture requires that
    /// of any SMMU with more than 6 StreamID bits. `ste_dw1` is the constant doubleword 1 for
    /// every entry.
    ///
    /// Does not touch the hardware: the caller programs the registers from
    /// [`StreamTable::base_reg`] and [`StreamTable::cfg_reg`] while the SMMU is disabled.
    pub fn init(
        &mut self,
        sid_bits: u32,
        two_level_supported: bool,
        ste_dw1: SteDw1,
    ) -> Result<(), Status> {
        assert_eq!(self.root_paddr, 0);
        if sid_bits > MAX_STREAM_ID_BITS {
            return Err(Status::INVALID_ARGS);
        }
        if sid_bits <= STRTAB_SPLIT {
            let pa = SmmuEnv::alloc_contiguous(1, PAGE_SHIFT as u8)?;
            assert_table_page_addressable(pa);
            self.ste_dw1 = ste_dw1;
            // SAFETY: `pa` was just allocated and nothing else references it.
            unsafe {
                self.init_leaf(pa);
            }
            self.sid_bits = sid_bits;
            self.two_level = false;
            self.root_paddr = pa;
            self.root_pages = 1;
            return Ok(());
        }
        if !two_level_supported {
            return Err(Status::NOT_SUPPORTED);
        }
        let l1_entries = 1usize << (sid_bits - STRTAB_SPLIT);
        let pages = l1_entries.div_ceil(L1_DESCS_PER_PAGE);
        // The table must be aligned to its size.
        let align_log2 = PAGE_SHIFT + pages.next_power_of_two().trailing_zeros();
        let pa = SmmuEnv::alloc_contiguous(pages, align_log2 as u8)?;
        for i in 0..pages {
            let page_pa = pa + (i as u64) * PAGE_SIZE;
            assert_table_page_addressable(page_pa);
            let vaddr = SmmuEnv::paddr_to_physmap(page_pa);
            // SAFETY: The page was just allocated and nothing else references it. An all-zero
            // level 1 descriptor is invalid (`Span == 0`).
            unsafe {
                zero_and_clean_page(vaddr);
            }
        }
        self.sid_bits = sid_bits;
        self.two_level = true;
        self.root_paddr = pa;
        self.root_pages = pages;
        self.ste_dw1 = ste_dw1;
        Ok(())
    }

    /// Returns `true` once [`StreamTable::init`] has succeeded.
    #[inline]
    pub fn is_initialized(&self) -> bool {
        self.root_paddr != 0
    }

    /// Returns the number of StreamID bits the table covers.
    #[inline]
    pub fn sid_bits(&self) -> u32 {
        self.sid_bits
    }

    /// Returns `true` if the table is two-level.
    #[inline]
    pub fn is_two_level(&self) -> bool {
        self.two_level && self.linear_leaf_paddr == 0
    }

    /// Returns the value to program into `SMMU_STRTAB_BASE`.
    pub fn base_reg(&self) -> StrtabBase {
        let mut reg = StrtabBase::from_value(0);
        let paddr =
            if self.linear_leaf_paddr != 0 { self.linear_leaf_paddr } else { self.root_paddr };
        reg.set_ra(1).set_addr(paddr >> 6);
        reg
    }

    /// Returns the value to program into `SMMU_STRTAB_BASE_CFG`.
    pub fn cfg_reg(&self) -> StrtabBaseCfg {
        let mut reg = StrtabBaseCfg::from_value(0);
        reg.set_log2size(self.sid_bits);
        if self.is_two_level() {
            reg.set_fmt(STRTAB_FMT_2LEVEL).set_split(STRTAB_SPLIT);
        } else {
            reg.set_fmt(STRTAB_FMT_LINEAR);
        }
        reg
    }

    #[inline]
    fn in_range(&self, stream_id: u32) -> bool {
        self.is_initialized() && (self.sid_bits >= 32 || (stream_id >> self.sid_bits) == 0)
    }

    /// Puts every entry of the fresh, unreachable leaf page at `leaf_paddr` in the resting state:
    /// valid, abort, no event recorded.
    ///
    /// # Safety
    ///
    /// `leaf_paddr` must be the physical address of an allocated 4 KiB page owned by this table
    /// (remaining allocated until `self` is dropped), with no live references or concurrent
    /// readers or writers (CPU or SMMU).
    unsafe fn init_leaf(&self, leaf_paddr: u64) {
        let vaddr = SmmuEnv::paddr_to_physmap(leaf_paddr);
        // SAFETY: Guaranteed by the caller.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
                0,
                PAGE_SIZE_USIZE,
            );
        }
        // SAFETY: Guaranteed by the caller; the page stays allocated until `self` is dropped.
        let dwords = unsafe { page_dwords(vaddr) };
        for ste in dwords.as_chunks::<CFG_STRUCT_DWORDS>().0 {
            store_dw(&ste[1], HwStructKind::StreamEntry, self.ste_dw1.reg_value());
            store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::quiet_abort().reg_value());
        }
        // The `dsb sy` which ends this clean is relied on. `ensure_leaf` next stores the level 1
        // descriptor which makes this page reachable, and the hardware may read any entry here
        // as soon as that descriptor is in memory, before any command is issued. Every entry
        // must be in memory, at rest, by then.
        clean_dwords(dwords);
    }

    // Returns the number of level 1 descriptors there is room for.
    #[inline]
    fn l1_capacity(&self) -> usize {
        if self.two_level { self.root_pages * L1_DESCS_PER_PAGE } else { 0 }
    }

    // Returns the level 1 descriptor slot covering `stream_id` of a two-level table.
    fn l1_slot(&self, stream_id: u32) -> &core::sync::atomic::AtomicU64 {
        assert!(self.two_level && self.in_range(stream_id));
        self.l1_slot_at((stream_id >> STRTAB_SPLIT) as usize)
    }

    // Returns level 1 descriptor slot `index`.
    fn l1_slot_at(&self, index: usize) -> &core::sync::atomic::AtomicU64 {
        assert!(index < self.l1_capacity());
        let page_pa = self.root_paddr + ((index / L1_DESCS_PER_PAGE) as u64) * PAGE_SIZE;
        // SAFETY: The level 1 table pages stay allocated until `self` is dropped.
        let dwords = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(page_pa)) };
        &dwords[index % L1_DESCS_PER_PAGE]
    }

    // Returns the physical address of the leaf holding `stream_id`'s entry, if there is one.
    fn leaf_paddr(&self, stream_id: u32) -> Option<u64> {
        if !self.in_range(stream_id) {
            return None;
        }
        if !self.two_level {
            return Some(self.root_paddr);
        }
        let l1 = L1Std::from_value(self.l1_slot(stream_id).load(Ordering::Relaxed));
        l1.is_valid().then(|| l1.leaf_paddr())
    }

    /// Makes sure a leaf page exists for `stream_id`.
    ///
    /// Returns `Ok(true)` if a new leaf was linked into the level 1 table. The hardware may
    /// have cached the old, invalid level 1 descriptor, so the caller must then issue
    /// `CMD_CFGI_STE(stream_id, Leaf = 0)` and `CMD_SYNC` before relying on any entry of the
    /// new leaf. Returns `Ok(false)` if the leaf already existed.
    ///
    /// Fails with `OUT_OF_RANGE` if `stream_id` is beyond the table, or `NO_MEMORY`.
    pub fn ensure_leaf(&mut self, stream_id: u32) -> Result<bool, Status> {
        if !self.in_range(stream_id) {
            return Err(Status::OUT_OF_RANGE);
        }
        if self.leaf_paddr(stream_id).is_some() {
            return Ok(false);
        }
        let leaf_pa = SmmuEnv::alloc_contiguous(1, PAGE_SHIFT as u8)?;
        assert_table_page_addressable(leaf_pa);
        // The leaf is complete, and cleaned, before the descriptor which makes it reachable is
        // stored.
        //
        // SAFETY: `leaf_pa` was just allocated, stays allocated until `self` is dropped, and is
        // not yet linked into the level 1 table.
        unsafe {
            self.init_leaf(leaf_pa);
        }
        let slot = self.l1_slot(stream_id);
        store_dw(slot, HwStructKind::L1StreamDesc, L1Std::for_leaf(leaf_pa).reg_value());
        // Not relied on for its `dsb sy`: the caller invalidates the old descriptor next (or,
        // with the SMMU still disabled, empties every cache before enabling it), and
        // `CommandQueue::publish` has a barrier of its own.
        clean_dwords(core::slice::from_ref(slot));
        Ok(true)
    }

    /// Returns a pointer to the stream table entry of `stream_id`, or `None` if `stream_id` is
    /// beyond the table or its leaf has not been allocated.
    ///
    /// The pointer stays valid until this table is dropped: leaves are never freed earlier.
    pub fn ste(&self, stream_id: u32) -> Option<NonNull<CfgStruct>> {
        let leaf_pa = self.leaf_paddr(stream_id)?;
        let index = (stream_id as usize) % CFG_STRUCTS_PER_PAGE;
        // SAFETY: The leaf stays allocated until `self` is dropped.
        let ste = unsafe { cfg_struct_in_page(SmmuEnv::paddr_to_physmap(leaf_pa), index) };
        Some(NonNull::from(ste))
    }

    /// Returns the current doubleword 0 of `stream_id`'s entry, for diagnostics and assertions.
    pub fn ste_dw0(&self, stream_id: u32) -> Option<SteDw0> {
        // SAFETY: `ste` returns a pointer which is valid while `self` is.
        self.ste(stream_id).map(|ste| unsafe { ste.as_ref() }[0].load(Ordering::Relaxed).into())
    }

    /// Zeroes and cleans one page of the table before returning it to the allocator.
    ///
    /// # Safety
    ///
    /// `pa` must be the physical address of a 4 KiB page owned by this table, and neither the
    /// hardware nor any other caller may read or write it concurrently.
    unsafe fn release_page(pa: u64) {
        let vaddr = SmmuEnv::paddr_to_physmap(pa);
        // SAFETY: Guaranteed by the caller. Pages go back to the PMM zeroed.
        unsafe {
            zero_and_clean_page(vaddr);
        }
    }
}

impl Drop for StreamTable {
    fn drop(&mut self) {
        if !self.is_initialized() {
            return;
        }
        // The owner disabled the SMMU before dropping us, so the hardware no longer reads the
        // table and no `StreamGroup` still points into it.
        if self.two_level {
            // Every slot there is room for, not only those `sid_bits` covers: a provisional
            // table may hold leaves beyond what its hardware turned out to implement.
            for index in 0..self.l1_capacity() {
                let slot = self.l1_slot_at(index);
                let l1 = L1Std::from_value(slot.load(Ordering::Relaxed));
                if l1.is_valid() {
                    // SAFETY: The leaf is ours and unreachable; see above.
                    unsafe {
                        Self::release_page(l1.leaf_paddr());
                        SmmuEnv::free_contiguous(l1.leaf_paddr(), 1);
                    }
                }
            }
        }
        for i in 0..self.root_pages {
            // SAFETY: The root pages are ours and unreachable; see above.
            unsafe { Self::release_page(self.root_paddr + (i as u64) * PAGE_SIZE) };
        }
        // SAFETY: As above.
        unsafe { SmmuEnv::free_contiguous(self.root_paddr, self.root_pages) };
        self.root_paddr = 0;
    }
}
