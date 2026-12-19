// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Architecture-version-agnostic Stage-1 simulation model (`SimPhysMem`,
//! `SimStage1TlbAndPwc`, `AbstractIommuSpec`, and `SmmuUnderTest`)
//! shared by SMMUv2 and future SMMUv3 model-based tests.
//!
//! This module depends only on `common/` and contains zero imports from `v2/`. Its
//! [`SmmuUnderTest`] trait is also free of SMMUv2 concepts: it speaks of streams, device
//! accesses and translation contexts. Operations in terms of stream match registers, context
//! banks and SMMUv2 fault registers live in `v2::test_model::SmmuV2UnderTest`.

pub mod concurrent;
pub mod sequences;

use core::ffi::c_char;
use core::fmt;

use debug::dprintf;
use zx_status::Status;

use super::constants::{
    ArmSmmuMode, DEFAULT_TTBR0_ADDR_SPACE_SZ, IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ,
    IOMMU_FLAG_PERM_WRITE, PAGE_MASK, PAGE_SHIFT, PAGE_SIZE, QueryAddressResult, ZX_MAX_NAME_LEN,
};
use super::env::SmmuEnv;
use super::host_env;

// The model decodes VMSAv8-64 descriptors with the definitions below, written from the Arm ARM
// (DDI 0487, "VMSAv8-64 translation table format descriptors" and "Data access permissions for
// stage 1 translations"). It deliberately does not import the driver's encode/decode helpers from
// `common::vmsav8_64`: the model is the oracle for that code, and a consistent mistake in a
// shared helper would be invisible.

/// Descriptor bit 0: valid, at every level.
const VALID_ENTRY_BIT: u64 = 1 << 0;
/// Descriptor bit 1 at levels 0-2: table (1) or block (0).
const TABLE_ENTRY_BIT: u64 = 1 << 1;
/// Table descriptor bits [63:59]: `NSTable`, `APTable`, `UXNTable`, `PXNTable`. The model does not
/// apply hierarchical attributes, so a table descriptor must leave them all zero.
const TABLE_HIER_ATTR_MASK: u64 = 0x1f << 59;
/// Descriptor bit 1 at level 3: must be 1 for a page descriptor.
const PAGE_ENTRY_BIT: u64 = 1 << 1;
/// Leaf descriptor bits [7:6]: `AP[2:1]`.
const LEAF_AP_SHIFT: u32 = 6;
/// Leaf descriptor bits [9:8]: shareability (`SH`), Inner Shareable (`0b11`).
const LEAF_SH_MASK: u64 = 0b11 << 8;
/// Leaf descriptor bit 10: Access Flag.
const PAGE_ENTRY_ACCESS_FLAG_BIT: u64 = 1 << 10;
/// Leaf descriptor bit 51: Dirty Bit Modifier.
const PAGE_ENTRY_DBM_BIT: u64 = 1 << 51;
/// Leaf descriptor bit 11: not Global (nG).
const PAGE_ENTRY_NOT_GLOBAL_BIT: u64 = 1 << 11;
/// Leaf descriptor bit 53: Privileged Execute Never.
const LEAF_PXN_BIT: u64 = 1 << 53;
/// Leaf descriptor bit 54: Unprivileged Execute Never.
const LEAF_UXN_BIT: u64 = 1 << 54;
/// Output / next-level table address field for the 4KB granule with 48-bit addresses: bits
/// [47:12]. Also the `BADDR` field of `TTBR0`.
pub const VALID_ADDR_MASK: u64 = ((1u64 << 48) - 1) & !0xfff;

/// Returns `true` if a valid level 0-2 descriptor is a table descriptor.
#[inline]
const fn is_table_entry(desc: u64) -> bool {
    (desc & TABLE_ENTRY_BIT) != 0
}

/// Returns the next-level table address (or page output address) held in `desc`.
#[inline]
const fn get_table_entry_paddr(desc: u64) -> u64 {
    desc & VALID_ADDR_MASK
}

/// Returns `true` if stage 1 leaf descriptor `pte` permits every access in `perms`
/// (`IOMMU_FLAG_PERM_*`) for a transaction of the given privilege, with `WXN` clear.
///
/// `AP[2:1]`: `00` privileged read/write only; `01` read/write at both; `10` privileged
/// read-only; `11` read-only at both. Unprivileged execute needs `UXN == 0`. Privileged execute
/// needs `PXN == 0`, and is never permitted for memory that is writable by unprivileged accesses.
const fn leaf_permits(pte: u64, perms: u32, privileged: bool) -> bool {
    let ap = (pte >> LEAF_AP_SHIFT) & 0x3;
    let unpriv_accessible = (ap & 0x1) != 0;
    let read_only = (ap & 0x2) != 0;
    let (can_read, can_write, can_exec) = if privileged {
        (true, !read_only, (pte & LEAF_PXN_BIT) == 0 && !(unpriv_accessible && !read_only))
    } else {
        (unpriv_accessible, unpriv_accessible && !read_only, (pte & LEAF_UXN_BIT) == 0)
    };
    !(((perms & IOMMU_FLAG_PERM_READ) != 0 && !can_read)
        || ((perms & IOMMU_FLAG_PERM_WRITE) != 0 && !can_write)
        || ((perms & IOMMU_FLAG_PERM_EXECUTE) != 0 && !can_exec))
}

/// Maximum number of physical pages tracked per [`SimPhysMem`] instance.
pub const MAX_SIM_ALLOCATED_PAGES: usize = 8192;

/// Maximum number of context banks supported by [`SimStage1TlbAndPwc`].
pub const MAX_SIM_CONTEXT_BANKS: usize = 128;

/// Maximum number of active translation table pages tracked by [`SimStage1TlbAndPwc`].
pub const MAX_TRACKED_TABLES: usize = 2048;

/// Number of open-addressed hash slots in the [`SimStage1TlbAndPwc`] PWC/IOTLB (must be a power
/// of two). The simulated cache is conceptually unbounded; exceeding 3/4 of this is reported as a
/// hazard rather than silently evicting.
pub const MAX_CACHE_SLOTS: usize = 1 << 15;

/// Maximum number of TLB invalidations which can be posted but not yet completed. Exceeding it is
/// reported as a hazard (the model never silently widens or drops an invalidation).
pub const MAX_PENDING_INVALS: usize = 1024;

/// Largest mapping, in pages, for which [`AbstractIommuSpec::verify_all_mappings`] checks every
/// page rather than a sample.
pub const VERIFY_EXHAUSTIVE_MAX_PAGES: u64 = 2048;

/// Maximum number of translation table pages which can be retired to a page cache and still
/// await their invalidation at one time.
pub const MAX_RETIRED_TABLES: usize = 2048;

/// Maximum number of BTI instances tracked by [`AbstractIommuSpec`] and harnesses.
pub const MAX_MODEL_BTIS: usize = 16;

/// Maximum number of PMT instances tracked by [`AbstractIommuSpec`] and harnesses.
///
/// Must exceed the maximum simultaneous open PMTs across all active BTIs in
/// `sequences::run_randomized_mini_stress` (`6` BTIs * (`12` pinned + `1` unpinned-open) = `78`).
pub const MAX_MODEL_PMTS: usize = 96;

/// Maximum number of discontiguous pages per PMT in [`AbstractIommuSpec`].
pub const MAX_DISCONTIG_PAGES: usize = 64;

/// Maximum number of hazard records retained by a [`HazardLog`] (later hazards are still counted
/// and printed, but their text is not retained).
pub const MAX_HAZARD_RECORDS: usize = 32;

/// Maximum number of bytes of formatted text retained per [`HazardRecord`].
pub const MAX_HAZARD_TEXT: usize = 224;

/// One formatted hardware-model hazard report.
#[derive(Clone, Copy)]
pub(crate) struct HazardRecord {
    len: usize,
    text: [u8; MAX_HAZARD_TEXT],
}

impl HazardRecord {
    /// Returns the formatted text of this hazard.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.text[..self.len]).unwrap_or("<hazard text is not UTF-8>")
    }
}

impl fmt::Debug for HazardRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HazardRecord").field(&self.as_str()).finish()
    }
}

impl fmt::Write for HazardRecord {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Truncate (rather than fail) when the record is full, so a long report still yields its
        // leading context.
        let room = MAX_HAZARD_TEXT - self.len;
        let take = s.len().min(room);
        self.text[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

/// Fixed-capacity log of every hazard detected by a hardware model.
///
/// Uses fixed storage so that hazards can be recorded from PMM and MMIO observer callbacks without
/// allocating while driver locks are held.
pub struct HazardLog {
    total: usize,
    records: [HazardRecord; MAX_HAZARD_RECORDS],
}

impl fmt::Debug for HazardLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HazardLog").field("total", &self.total).finish_non_exhaustive()
    }
}

impl HazardLog {
    /// Removes every recorded hazard.
    pub fn clear(&mut self) {
        self.total = 0;
        for record in &mut self.records {
            record.len = 0;
        }
    }

    /// Records (and prints) one hazard.
    pub fn record(&mut self, args: fmt::Arguments<'_>) {
        dprintf!(INFO, "[SMMU model HAZARD #{}] {}\n", self.total, args);
        if self.total < MAX_HAZARD_RECORDS {
            let record = &mut self.records[self.total];
            record.len = 0;
            let _ = fmt::Write::write_fmt(record, args);
        }
        self.total += 1;
    }

    /// Returns the total number of hazards detected, including any whose text was not retained.
    #[inline]
    pub const fn count(&self) -> usize {
        self.total
    }

    /// Returns `true` if any retained hazard's text contains `needle`.
    pub fn contains(&self, needle: &str) -> bool {
        (0..self.total.min(MAX_HAZARD_RECORDS)).any(|i| self.records[i].as_str().contains(needle))
    }

    /// Returns the text of hazard `idx`, if it was retained.
    pub fn get(&self, idx: usize) -> Option<&str> {
        if idx < self.total.min(MAX_HAZARD_RECORDS) {
            Some(self.records[idx].as_str())
        } else {
            None
        }
    }
}

/// Classification of simulated DMA translation faults.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaFaultType {
    /// Translation succeeded without fault.
    None = 0,
    /// No active stream mapping matched the transaction's Stream ID (`USF`).
    UnmappedStream = 1,
    /// Multiple active stream match registers matched the transaction's Stream ID (`SMC`).
    StreamMatchConflict = 2,
    /// Translation table walk encountered an invalid descriptor, `EPD0 == 1` (with no stale
    /// cached leaf entry), or out-of-range IOVA (`TF`).
    TranslationFault = 3,
    /// Leaf descriptor permissions denied the requested access (`PF`).
    PermissionFault = 4,
    /// Valid descriptor had Access Flag `AF == 0` (`AFF`).
    AccessFlagFault = 5,
    /// Not a hardware fault: PoC DRAM holds an invalid descriptor but a valid version is still
    /// cached, so hardware could still translate (missing TLBI/TLBSYNC).
    StaleTlbHit = 6,
    /// Not a hardware fault class the driver expects: the cache holds a version that disagrees
    /// with PoC DRAM, so hardware could use either (TLB conflict).
    TlbConflict = 7,
    /// A next-level table address or page output address does not fit the configured stage 1
    /// output address size.
    AddressSizeFault = 8,
}

/// Outcome of a simulated DMA translation through [`SimStage1TlbAndPwc`] or [`AbstractIommuSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaTranslationResult {
    /// Fault classification (`DmaFaultType::None` on success).
    pub fault: DmaFaultType,
    /// Translated physical address when `fault == DmaFaultType::None` (or `0` on fault).
    pub paddr: u64,
}

impl DmaTranslationResult {
    /// Constructs a successful [`DmaTranslationResult`] translating to `paddr`.
    #[inline]
    pub const fn ok(paddr: u64) -> Self {
        Self { fault: DmaFaultType::None, paddr }
    }

    /// Constructs a faulting [`DmaTranslationResult`] with `fault`.
    #[inline]
    pub const fn fault(fault: DmaFaultType) -> Self {
        Self { fault, paddr: 0 }
    }

    /// Returns `true` if the DMA translation succeeded (`fault == DmaFaultType::None`).
    #[inline]
    pub const fn is_ok(&self) -> bool {
        matches!(self.fault, DmaFaultType::None)
    }
}

/// Simulated physical memory and CPU-cache vs. PoC-DRAM split-view tracker.
///
/// Tracks per-instance physical page allocations, `clean_dcache_range` invocations, and a
/// per-harness PMM allocation limit.
pub struct SimPhysMem {
    allocated_pages: [u64; MAX_SIM_ALLOCATED_PAGES],
    allocated_count: usize,
    cache_clean_count: usize,
    pmm_alloc_limit: Option<u64>,
    /// Set if more pages were allocated than this tracker has room for. The hardware model
    /// reports it as a hazard, so that the test fails cleanly rather than aborting.
    tracking_overflowed: bool,
    /// A page the hardware writes and the CPU only reads (an SMMUv3 event queue), or zero. Its
    /// two views differ by design until the CPU reads a record, so it is left out of
    /// [`SimPhysMem::first_uncleaned_store`].
    device_written_page: u64,
}

impl SimPhysMem {
    /// Initializes a zeroed [`SimPhysMem`] in place at `ptr`.
    ///
    /// Takes a raw pointer `ptr: *mut Self` so callers can initialize this multi-KiB struct
    /// directly inside heap `MaybeUninit<Self>` storage without materializing large temporary
    /// model structs (such as the ~1 MiB [`SimStage1TlbAndPwc`]) on host thread stacks.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid, writable, and properly aligned for `SimPhysMem`.
    pub unsafe fn init_in_place(ptr: *mut Self) {
        // SAFETY: All fields of `SimPhysMem` are valid when zero-initialized; `pmm_alloc_limit`
        // is explicitly initialized to `None`.
        unsafe {
            core::ptr::write_bytes(ptr.cast::<u8>(), 0, core::mem::size_of::<Self>());
            (&raw mut (*ptr).pmm_alloc_limit).write(None);
        }
    }

    /// Names the one page which the hardware writes and the CPU only reads, or zero for none.
    pub fn set_device_written_page(&mut self, page_pa: u64) {
        self.device_written_page = page_pa;
    }

    /// Looks for a store the driver made and never cleaned: a page it allocated whose contents as
    /// the CPU has them differ from memory. Returns the page, the offset of the first differing
    /// 64-bit word, and the two values (CPU's, memory's).
    ///
    /// Every page the driver allocates is one the hardware reads, so between operations each
    /// must be the same in both views. Without this, an uncleaned store is only noticed if the
    /// hardware model happens to read that word, or when the page is eventually freed.
    pub fn first_uncleaned_store(&self) -> Option<(u64, usize, u64, u64)> {
        self.allocated_pages.iter().take(self.allocated_count).find_map(|&pa| {
            if pa == self.device_written_page {
                return None;
            }
            SmmuEnv::host_pmm_first_view_mismatch(pa).map(|(off, cpu, poc)| (pa, off, cpu, poc))
        })
    }

    /// Resets all tracked page allocations, counters, and allocation limits.
    pub fn reset(&mut self) {
        self.device_written_page = 0;
        self.allocated_count = 0;
        self.cache_clean_count = 0;
        self.pmm_alloc_limit = None;
        self.tracking_overflowed = false;
    }

    /// Records a physical page allocation of `page_pa` by the currently active driver instance.
    pub fn on_page_alloc(&mut self, page_pa: u64) {
        for &pa in self.allocated_pages.iter().take(self.allocated_count) {
            if pa == page_pa {
                return;
            }
        }
        if self.allocated_count >= MAX_SIM_ALLOCATED_PAGES {
            self.tracking_overflowed = true;
            return;
        }
        self.allocated_pages[self.allocated_count] = page_pa;
        self.allocated_count += 1;
    }

    /// Returns `true` if more pages were allocated than this tracker has room for
    /// (`MAX_SIM_ALLOCATED_PAGES`), in which case the model's view of memory is incomplete.
    #[inline]
    pub const fn tracking_overflowed(&self) -> bool {
        self.tracking_overflowed
    }

    /// Removes `page_pa` from this instance's allocated set, returning `true` if it was owned by
    /// this instance.
    pub fn on_page_free(&mut self, page_pa: u64) -> bool {
        for i in 0..self.allocated_count {
            if self.allocated_pages[i] == page_pa {
                self.allocated_count -= 1;
                self.allocated_pages[i] = self.allocated_pages[self.allocated_count];
                if self.device_written_page == page_pa {
                    self.device_written_page = 0;
                }
                return true;
            }
        }
        false
    }

    /// Returns `true` if `page_pa` is currently allocated by this instance.
    pub fn is_page_allocated(&self, page_pa: u64) -> bool {
        for &pa in self.allocated_pages.iter().take(self.allocated_count) {
            if pa == page_pa {
                return true;
            }
        }
        false
    }

    /// Returns the number of physical pages currently allocated by this instance.
    #[inline]
    pub const fn allocated_page_count(&self) -> usize {
        self.allocated_count
    }

    /// Records a `clean_dcache_range` operation.
    #[inline]
    pub fn on_cache_clean(&mut self) {
        self.cache_clean_count += 1;
    }

    /// Returns the total number of `clean_dcache_range` calls observed by this instance.
    #[inline]
    pub const fn cache_clean_count(&self) -> usize {
        self.cache_clean_count
    }

    /// Reads a 64-bit word from PoC DRAM at physical address `pa`.
    #[inline]
    pub fn read_poc_dram64(&self, pa: u64) -> Option<u64> {
        SmmuEnv::host_pmm_read_poc_dram64(pa)
    }

    /// Reads an entire 4 KiB page (512 64-bit words) from PoC DRAM at page-aligned `page_pa`.
    #[inline]
    pub fn read_poc_dram_page(
        &self,
        page_pa: u64,
    ) -> Option<[u64; crate::arm_smmu::common::PAGE_SIZE_USIZE / 8]> {
        SmmuEnv::host_pmm_read_poc_dram_page(page_pa)
    }

    /// Reads a 64-bit word from the CPU L1/L2 cache view at physical address `pa`.
    #[inline]
    pub fn read_cpu_cache64(&self, pa: u64) -> Option<u64> {
        SmmuEnv::host_pmm_read_cpu_cache64(pa)
    }

    /// Sets the PMM allocation limit for this instance.
    #[inline]
    pub fn set_allocation_limit(&mut self, limit: u64) {
        self.pmm_alloc_limit = Some(limit);
    }

    /// Returns the PMM allocation limit for this instance, if it has one.
    #[inline]
    pub fn allocation_limit(&self) -> Option<u64> {
        self.pmm_alloc_limit
    }

    /// Clears the PMM allocation limit for this instance.
    #[inline]
    pub fn clear_allocation_limit(&mut self) {
        self.pmm_alloc_limit = None;
    }

    /// Restores this instance's PMM allocation limit into the active `host_env`.
    #[inline]
    pub fn activate_allocation_limit(&self) {
        match self.pmm_alloc_limit {
            Some(limit) => SmmuEnv::host_pmm_set_allocation_limit(limit),
            None => SmmuEnv::host_pmm_clear_allocation_limit(),
        }
    }

    /// Saves the current remaining PMM allocation limit from `host_env`.
    #[inline]
    pub fn save_allocation_limit(&mut self) {
        self.pmm_alloc_limit = SmmuEnv::host_pmm_get_allocation_limit();
    }
}

impl fmt::Debug for SimPhysMem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimPhysMem")
            .field("allocated_count", &self.allocated_count)
            .field("cache_clean_count", &self.cache_clean_count)
            .field("pmm_alloc_limit", &self.pmm_alloc_limit)
            .finish_non_exhaustive()
    }
}

/// Stage-1 context bank configuration snapshot used by [`SimStage1TlbAndPwc`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Stage1CbConfig {
    /// Whether Stage-1 translation is enabled for this context.
    pub enabled: bool,
    /// Whether 64-bit VMSAv8-64 format is configured.
    pub va64: bool,
    /// Whether `TCR.EPD0 == 1` disables TTBR0 translation table walks (`BtiMode::Fault`).
    pub epd0: bool,
    /// Root translation table physical base address (`TTBR0 & VALID_ADDR_MASK`).
    pub ttbr0_paddr: u64,
    /// VMID tagging translations from this context (`CBAR.VMID` in SMMUv2, `0` when Stage-2 is
    /// absent).
    pub vmid: u16,
    /// 16-bit effective ASID for this context.
    pub asid: u16,
    /// `TCR.T0SZ` input address size offset (`64 - T0SZ` bits).
    pub t0sz: u32,
    /// `TCR.TG0` translation granule (`0` = 4 KiB).
    pub tg0: u32,
    /// Whether walks of the upper (`TTBR1`) region are disabled (`EPD1 == 1`). The model does
    /// not walk a second root, so a live context must have this set.
    pub epd1: bool,
    /// `T1SZ`: the upper region is the top `2^(64 - T1SZ)` bytes of the input address space.
    pub t1sz: u32,
    /// Whether hardware Access flag updates are enabled (`HA`). Must be clear on a live context:
    /// the driver relies on the SMMU never writing translation tables.
    pub ha: bool,
    /// Whether hardware dirty state updates are enabled (`HD`). Must be clear on a live context.
    pub hd: bool,
    /// Configured stage 1 output address size in bits, or `None` if the adapter does not (yet)
    /// enforce it. When set, a next-level table address or page output address which does not
    /// fit is an address size fault.
    pub output_addr_bits: Option<u32>,
    /// Whether `ttbr0_paddr` was freshly written on a context whose walks are not yet enabled
    /// (`!enabled || epd0`) and has not been enabled, freed, or retired since. Distinguishes a
    /// pre-enable root setup from a stale `TTBR0` value left in a disabled register across bank
    /// stop, reset, or page reuse.
    pub track_disabled_root: bool,
}

/// Privilege of a transaction as seen by the stage 1 permission check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessPrivilege {
    /// The stream is forced to unprivileged.
    Unprivileged,
    /// The stream is forced to privileged.
    Privileged,
    /// The transaction keeps whatever privilege the device presents, which the model cannot
    /// know. An access is treated as permitted if either privilege would permit it, so a driver
    /// that relies on unprivileged permissions without forcing the stream to unprivileged is
    /// caught when a probe that should be denied is not.
    AsPresented,
}

/// One cached translation table descriptor in [`SimStage1TlbAndPwc`].
///
/// The simulated cache holds descriptors from every level of the walk: levels `0..=2` model the
/// Page Walk Cache (PWC) and level `3` models the IOTLB. It is multi-version: two entries may
/// share `(vmid, asid, level, iova_prefix)` and differ in `pte`, which is itself a hazard
/// (hardware could use either).
#[derive(Clone, Copy, Debug, Default)]
struct CacheEntry {
    /// Whether this hash slot is currently occupied.
    occupied: bool,
    /// Translation table level (`0..=3`) the descriptor was read at.
    level: u8,
    /// VMID of the context that loaded this descriptor.
    vmid: u16,
    /// 16-bit ASID of the context that loaded this descriptor.
    asid: u16,
    /// Input address covered by the descriptor, aligned down to the level's span.
    iova_prefix: u64,
    /// The cached descriptor value.
    pte: u64,
    /// Physical address of the translation table page the descriptor was read from.
    table_pa: u64,
}

/// Ownership metadata for a physical page currently linked into a Stage-1 translation table tree.
#[derive(Clone, Copy, Debug, Default)]
struct TableOwnership {
    /// Whether this table-ownership slot is currently occupied.
    occupied: bool,
    /// Physical address of the 4 KiB translation table page.
    table_pa: u64,
    /// VMID of the owning context bank.
    vmid: u16,
    /// 16-bit ASID of the owning context bank.
    asid: u16,
    /// Index of the owning context bank.
    cb_idx: u32,
    /// Translation table level (`0..=3`).
    level: u32,
    /// Base IOVA covered by index `0` of this translation table page.
    base_iova: u64,
    /// Speculative-walk generation during which this slot was last visited.
    last_walk_gen: u64,
}

/// What a posted TLB invalidation covers.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InvalKind {
    /// Unused slot.
    #[default]
    None = 0,
    /// Every cached entry.
    All,
    /// Every cached entry tagged with a VMID (`SMMU_CBn_TLBIALL`).
    Vmid,
    /// Every cached entry tagged with an ASID.
    Asid,
    /// The leaf entry and every walk-cache entry covering one address, for one ASID.
    Va,
    /// Only the leaf entry for one address, for one ASID ("last level" invalidation). Walk-cache
    /// entries covering the address survive.
    VaLeaf,
}

/// A TLB invalidation which has been posted but whose completion has not yet been observed.
#[derive(Clone, Copy, Debug, Default)]
struct PendingInval {
    kind: InvalKind,
    /// Set once a sync covering this invalidation has begun.
    syncing: bool,
    /// Bitmask of threads (`1u16 << host_env::concurrent_thread_id()`) that began a sync covering
    /// this invalidation.
    syncers: u16,
    /// Opaque tag naming the invalidation resource the operation was posted to. Its meaning
    /// belongs to the architecture-version adapter (for SMMUv2: a context bank index, or a
    /// value meaning "the global register space").
    scope: u32,
    vmid: u16,
    asid: u16,
    va: u64,
    /// Number of 4 KiB pages covered starting at `va` (`1` for single-page invalidations).
    pages: u64,
}

const _: () = assert!(host_env::MAX_CONCURRENT_THREADS < u16::BITS as usize);

/// Selects which posted invalidations a sync operation covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncScope {
    /// Only invalidations posted with this scope tag.
    Only(u32),
    /// Every posted invalidation.
    All,
}

impl SyncScope {
    #[inline]
    const fn covers(self, scope: u32) -> bool {
        match self {
            SyncScope::Only(s) => s == scope,
            SyncScope::All => true,
        }
    }
}

/// The `level` reported with a descriptor write when the writer did not say which level it
/// believes the table is at (a bulk zero-fill of a table).
pub const DESCRIPTOR_LEVEL_UNKNOWN: u32 = u32::MAX;

/// Returns the number of input address bits below the span of one descriptor at `level`.
#[inline]
const fn level_shift(level: u32) -> u32 {
    12 + (3 - level) * 9
}

/// Returns `iova` aligned down to the span of one descriptor at `level`.
#[inline]
const fn level_prefix(iova: u64, level: u32) -> u64 {
    iova & !((1u64 << level_shift(level)) - 1)
}

/// Simulated Stage-1 VMSAv8-64 4-level translation table walker, Page Walk Cache (PWC), and
/// IOTLB.
///
/// Uses fixed-capacity `no_std` arrays (`cbs`, `cache`, `table_ownership`) so PMM and MMIO
/// observer callbacks execute with zero dynamic heap allocations while driver locks are held.
///
/// Always walks `poc_dram_view` (never `cpu_cache_view`) and actively verifies:
/// 1. Break-Before-Make (BBM) ordering on valid descriptor updates at every level.
/// 2. Hardware-writable PTE hazards (`AF == 1` and `DBM == 0` on all valid leaf descriptors).
/// 3. Non-coherent page-table updates (missing `clean_dcache_range` before DMA or `TLBSYNC`).
/// 4. Unsynced TLB invalidations (`queue_inval_*` only take effect once a sync that covers them
///    has been begun and then observed to complete).
/// 5. Dirty or premature page-table page frees while still referenced by cached PWC/IOTLB
///    entries, at any level.
/// 6. Pinned pages released while a leaf descriptor, in memory or cached, still translates to
///    them.
/// 7. A page cache trimmed, or a page taken back out of one, while a table retired to it still
///    awaits its invalidation (the driver reports what its page caches do).
/// 8. A store into any page the driver allocated which has not been cleaned by the end of the
///    operation which made it.
///
#[derive(Clone, Copy)]
struct RetiredTable {
    page_pa: u64,
    cache: usize,
}

pub struct SimStage1TlbAndPwc {
    cbs: [Stage1CbConfig; MAX_SIM_CONTEXT_BANKS],
    cache: [CacheEntry; MAX_CACHE_SLOTS],
    cache_count: usize,
    cache_min_slot: usize,
    cache_max_slot: usize,
    cache_overflowed: bool,
    table_ownership: [TableOwnership; MAX_TRACKED_TABLES],
    tables_overflowed: bool,
    pending: [PendingInval; MAX_PENDING_INVALS],
    pending_count: usize,
    pending_overflowed: bool,
    /// Table pages the driver has unlinked and put in a page cache, which the PWC/IOTLB still
    /// referred to when it did and whose invalidation has not completed since; and which cache
    /// each was put in.
    retired: [RetiredTable; MAX_RETIRED_TABLES],
    retired_count: usize,
    tlb_inval_count: usize,
    tlb_sync_count: usize,
    descriptor_write_count: usize,
    /// Translation table level at which the most recent [`Self::translate_stage1`] ended.
    last_walk_level: u32,
    /// Monotonic generation incremented at the start of each speculative walk pass to detect
    /// a single table page being reached at two different `(asid, level, base_iova)` positions.
    walk_gen: u64,
    /// See [`Self::set_mid_operation`].
    mid_operation: bool,
    hazards: HazardLog,
}

impl fmt::Debug for SimStage1TlbAndPwc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimStage1TlbAndPwc")
            .field("cache_count", &self.cache_count)
            .field("pending_count", &self.pending_count)
            .field("retired_count", &self.retired_count)
            .field("hazards", &self.hazards)
            .finish_non_exhaustive()
    }
}

/// Returns the architectural VMSAv8-64 4 KiB granule start level (`0` for `16..=24`, `1` for
/// `25..=33`), or `None` for `T0SZ` values outside `16..=33`.
#[inline]
const fn t0sz_start_level(t0sz: u32) -> Option<u32> {
    if t0sz >= 16 && t0sz <= 24 {
        Some(0)
    } else if t0sz >= 25 && t0sz <= 33 {
        Some(1)
    } else {
        None
    }
}

impl SimStage1TlbAndPwc {
    /// Initializes a zeroed [`SimStage1TlbAndPwc`] in place at `ptr`.
    ///
    /// Takes a raw pointer `ptr: *mut Self` so callers can initialize this large struct directly
    /// inside heap `MaybeUninit<Self>` storage without materializing a temporary `Self` on the
    /// stack.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid, writable, and properly aligned for `SimStage1TlbAndPwc`.
    pub unsafe fn init_in_place(ptr: *mut Self) {
        // SAFETY: All array/integer/bool/repr(u8) fields are valid when zeroed, and each
        // `Option<u32>` in `cbs` is explicitly written before the caller assumes initialization.
        unsafe {
            core::ptr::write_bytes(ptr.cast::<u8>(), 0, core::mem::size_of::<Self>());
            for i in 0..MAX_SIM_CONTEXT_BANKS {
                (&raw mut (*ptr).cbs[i].output_addr_bits).write(None);
            }
        }
    }

    #[inline]
    fn clear_cache_all(&mut self) {
        if self.cache_count != 0 {
            self.cache[self.cache_min_slot..=self.cache_max_slot].fill(CacheEntry::default());
            self.cache_count = 0;
        }
    }

    #[inline]
    fn occupied_cache_slice(&self) -> &[CacheEntry] {
        if self.cache_count == 0 {
            &[]
        } else {
            &self.cache[self.cache_min_slot..=self.cache_max_slot]
        }
    }

    /// Resets all cached PWC/IOTLB state, tracked tables, pending invalidations, and counters.
    pub fn reset(&mut self) {
        self.cbs.fill(Stage1CbConfig::default());
        self.clear_cache_all();
        self.cache_overflowed = false;
        self.table_ownership.fill(TableOwnership::default());
        self.tables_overflowed = false;
        self.pending_count = 0;
        self.pending_overflowed = false;
        self.retired_count = 0;
        self.tlb_inval_count = 0;
        self.tlb_sync_count = 0;
        self.descriptor_write_count = 0;
        self.walk_gen = 0;
        self.mid_operation = false;
        self.last_walk_level = 0;
        self.hazards.clear();
    }

    /// Records a hardware-model hazard described by a fixed string.
    pub fn record_hazard(&mut self, reason: &str) {
        self.hazards.record(format_args!("{reason}"));
    }

    /// Records a hardware-model hazard with formatted context (addresses, ASID, level, values).
    pub fn record_hazard_fmt(&mut self, args: fmt::Arguments<'_>) {
        self.hazards.record(args);
    }

    /// Clears any recorded hazard state (used by self-tests that intentionally trigger hazards).
    pub fn clear_hazard(&mut self) {
        self.hazards.clear();
    }

    /// Returns `true` if an ordering or coherency hazard has been detected.
    #[inline]
    pub const fn has_hazard(&self) -> bool {
        self.hazards.count() != 0
    }

    /// Returns the description of the first detected hazard, or `""` if none.
    #[inline]
    pub fn hazard_reason(&self) -> &str {
        self.hazards.get(0).unwrap_or("")
    }

    /// Returns every hazard detected since the last reset or clear.
    #[inline]
    pub const fn hazards(&self) -> &HazardLog {
        &self.hazards
    }

    /// Returns the total number of queued TLB invalidation operations.
    #[inline]
    pub const fn tlb_inval_count(&self) -> usize {
        self.tlb_inval_count
    }

    /// Returns the total number of initiated TLB synchronization operations.
    #[inline]
    pub const fn tlb_sync_count(&self) -> usize {
        self.tlb_sync_count
    }

    /// Returns the number of descriptor stores observed in translation tables owned by this
    /// instance. A zero-fill of a table counts once for each descriptor it clears.
    #[inline]
    pub const fn descriptor_write_count(&self) -> usize {
        self.descriptor_write_count
    }

    /// Returns the translation table level at which the most recent [`Self::translate_stage1`]
    /// ended (the level a fault would be reported at).
    #[inline]
    pub const fn last_walk_level(&self) -> u32 {
        self.last_walk_level
    }

    /// Returns the number of descriptors currently held in the simulated PWC/IOTLB.
    #[inline]
    pub const fn cached_entry_count(&self) -> usize {
        self.cache_count
    }

    /// Updates the Stage-1 configuration snapshot for context bank `cb_idx`, registers its root
    /// translation table page when `TTBR0` is active (or freshly installed prior to enabling), and
    /// performs an initial speculative walk if translation is enabled.
    pub fn update_cb_config(&mut self, phys_mem: &SimPhysMem, cb_idx: u32, cfg: Stage1CbConfig) {
        let idx = cb_idx as usize;
        if idx >= MAX_SIM_CONTEXT_BANKS {
            return;
        }
        self.cbs[idx] = cfg;
        if cfg.va64 && cfg.ttbr0_paddr != 0 {
            let root_level = t0sz_start_level(cfg.t0sz).unwrap_or(0);
            if cfg.enabled && !cfg.epd0 {
                self.walk_gen = self.walk_gen.wrapping_add(1);
                self.track_table(cfg.ttbr0_paddr, cfg.vmid, cfg.asid, cb_idx, root_level, 0);
                self.speculative_walk_cb(phys_mem, cb_idx);
            } else if cfg.track_disabled_root && phys_mem.is_page_allocated(cfg.ttbr0_paddr) {
                self.track_table(cfg.ttbr0_paddr, cfg.vmid, cfg.asid, cb_idx, root_level, 0);
            }
        }
    }

    /// Forgets every cached entry, pending invalidation and retired table, without counting it
    /// as an invalidation: the hardware has stopped translating, or has lost power, and what it
    /// held can no longer be used. A model which calls this is responsible for requiring a full
    /// invalidation before translation starts again.
    pub fn discard_all_cached(&mut self) {
        self.clear_cache_all();
        self.pending_count = 0;
        self.retired_count = 0;
    }

    /// Posts an invalidation of every cached entry, to the invalidation resource `scope`. It has
    /// no effect until a sync covering `scope` is begun and then completes.
    pub fn queue_inval_all(&mut self, scope: u32) {
        self.post_inval(PendingInval {
            kind: InvalKind::All,
            syncing: false,
            syncers: 0,
            scope,
            vmid: 0,
            asid: 0,
            va: 0,
            pages: 0,
        });
    }

    /// Posts a VMID-wide invalidation (`SMMU_CBn_TLBIALL`) to the invalidation resource `scope`. It
    /// has no effect until a sync covering `scope` is begun and then completes.
    pub fn queue_inval_vmid(&mut self, scope: u32, vmid: u16) {
        self.post_inval(PendingInval {
            kind: InvalKind::Vmid,
            syncing: false,
            syncers: 0,
            scope,
            vmid,
            asid: 0,
            va: 0,
            pages: 0,
        });
    }

    /// Posts an ASID-wide invalidation to the invalidation resource `scope`. It has no effect
    /// until a sync covering `scope` is begun and then completes.
    pub fn queue_inval_asid(&mut self, scope: u32, vmid: u16, asid: u16) {
        self.post_inval(PendingInval {
            kind: InvalKind::Asid,
            syncing: false,
            syncers: 0,
            scope,
            vmid,
            asid,
            va: 0,
            pages: 0,
        });
    }

    /// Posts an invalidation by address (leaf and walk-cache entries) to the invalidation
    /// resource `scope`. It has no effect until a sync covering `scope` is begun and then
    /// completes.
    pub fn queue_inval_va(&mut self, scope: u32, vmid: u16, asid: u16, iova_page: u64) {
        let va = iova_page & !PAGE_MASK;
        self.post_inval(PendingInval {
            kind: InvalKind::Va,
            syncing: false,
            syncers: 0,
            scope,
            vmid,
            asid,
            va,
            pages: 1,
        });
    }

    /// Posts a "last level only" invalidation by address to the invalidation resource `scope`:
    /// it discards the leaf entry but leaves walk-cache entries in place. It has no effect until
    /// a sync covering `scope` is begun and then completes.
    pub fn queue_inval_va_leaf(&mut self, scope: u32, vmid: u16, asid: u16, iova_page: u64) {
        let va = iova_page & !PAGE_MASK;
        self.post_inval(PendingInval {
            kind: InvalKind::VaLeaf,
            syncing: false,
            syncers: 0,
            scope,
            vmid,
            asid,
            va,
            pages: 1,
        });
    }

    /// Posts a range invalidation covering `pages` 4 KiB pages starting at `iova_page` (`leaf`
    /// selects leaf-only vs. walk-cache + leaf). Handled as one [`PendingInval`] so large SMMUv3
    /// RIL ranges do not overflow [`MAX_PENDING_INVALS`] or iterate page-by-page.
    pub fn queue_inval_va_range(
        &mut self,
        scope: u32,
        vmid: u16,
        asid: u16,
        iova_page: u64,
        pages: u64,
        leaf: bool,
    ) {
        if pages == 0 {
            return;
        }
        let va = iova_page & !PAGE_MASK;
        let kind = if leaf { InvalKind::VaLeaf } else { InvalKind::Va };
        self.post_inval(PendingInval {
            kind,
            syncing: false,
            syncers: 0,
            scope,
            vmid,
            asid,
            va,
            pages,
        });
    }

    fn post_inval(&mut self, op: PendingInval) {
        self.tlb_inval_count += 1;
        if self.pending_count < MAX_PENDING_INVALS {
            self.pending[self.pending_count] = op;
            self.pending_count += 1;
        } else if !self.pending_overflowed {
            self.pending_overflowed = true;
            self.record_hazard_fmt(format_args!(
                "Model capacity exceeded: more than {MAX_PENDING_INVALS} TLB invalidations posted \
                 without a completed sync (raise MAX_PENDING_INVALS)"
            ));
        }
    }

    /// Begins a sync covering every invalidation already posted within `scope`. Invalidations
    /// posted afterwards are not covered. Nothing is invalidated until [`Self::complete_sync`].
    pub fn begin_sync(&mut self, scope: SyncScope) {
        let syncer = host_env::concurrent_thread_id();
        for op in self.pending.iter_mut().take(self.pending_count) {
            if scope.covers(op.scope) {
                op.syncing = true;
                op.syncers |= 1u16 << syncer;
            }
        }
    }

    /// Completes the sync(s) begun for `scope`: applies every covered invalidation, then performs
    /// an eager speculative walk of `poc_dram_view` across all enabled Stage-1 contexts.
    ///
    /// The adapter calls this at the moment the driver can first observe completion (for SMMUv2,
    /// the status register reading as idle), not when the sync is requested. A driver that
    /// requests a sync and does not wait therefore still has every stale entry cached.
    pub fn complete_sync(&mut self, phys_mem: &SimPhysMem, scope: SyncScope) {
        self.tlb_sync_count += 1;
        let mut kept = 0;
        for i in 0..self.pending_count {
            let op = self.pending[i];
            if !(op.syncing && scope.covers(op.scope)) {
                self.pending[kept] = op;
                kept += 1;
                continue;
            }
            match op.kind {
                InvalKind::None => {}
                InvalKind::All => self.clear_cache_all(),
                InvalKind::Vmid => self.remove_cache_entries_where(|e| e.vmid == op.vmid),
                InvalKind::Asid => {
                    self.remove_cache_entries_where(|e| e.vmid == op.vmid && e.asid == op.asid)
                }
                InvalKind::Va => {
                    // An invalidation by VA that is not "last level only" discards the leaf entry
                    // and every cached walk-cache descriptor that covers the address or range.
                    if op.pages <= 1 {
                        for level in 0..4u32 {
                            self.remove_cache_key(
                                op.vmid,
                                op.asid,
                                level,
                                level_prefix(op.va, level),
                            );
                        }
                    } else {
                        let start = op.va;
                        let end = start.saturating_add(op.pages.saturating_mul(PAGE_SIZE));
                        self.remove_cache_entries_where(|e| {
                            if e.vmid != op.vmid || e.asid != op.asid {
                                return false;
                            }
                            let span = 1u64 << level_shift(e.level as u32);
                            e.iova_prefix < end && e.iova_prefix.saturating_add(span) > start
                        });
                    }
                }
                InvalKind::VaLeaf => {
                    if op.pages <= 1 {
                        self.remove_cache_key(op.vmid, op.asid, 3, level_prefix(op.va, 3));
                    } else {
                        let start = op.va;
                        let end = start.saturating_add(op.pages.saturating_mul(PAGE_SIZE));
                        self.remove_cache_entries_where(|e| {
                            e.vmid == op.vmid
                                && e.asid == op.asid
                                && e.level == 3
                                && e.iova_prefix >= start
                                && e.iova_prefix < end
                        });
                    }
                }
            }
        }
        self.pending_count = kept;

        // Immediately re-walk PoC DRAM. If a cleared descriptor was never cleaned to the PoC, the
        // old valid value is still there and is reloaded here, as hardware would.
        self.eager_speculative_walk_all(phys_mem);

        // A retired table nothing refers to any more has had its invalidation.
        let mut kept = 0;
        for i in 0..self.retired_count {
            let entry = self.retired[i];
            if self.cache_reference_to(entry.page_pa).is_some() {
                self.retired[kept] = entry;
                kept += 1;
            }
        }
        self.retired_count = kept;
    }

    /// Returns a cached descriptor which points at `page_pa` as a next-level table, or which was
    /// read out of `page_pa`.
    fn cache_reference_to(&self, page_pa: u64) -> Option<CacheEntry> {
        self.occupied_cache_slice()
            .iter()
            .find(|slot| {
                slot.occupied
                    && ((slot.level < 3 && get_table_entry_paddr(slot.pte) == page_pa)
                        || slot.table_pa == page_pa)
            })
            .copied()
    }

    /// Observes the driver unlinking the table page at `page_pa` and putting it in a page cache.
    ///
    /// That is safe before the invalidation which covers it, because the page stays allocated
    /// and unchanged. What is not safe is anything leaving the cache before that invalidation
    /// has completed; see [`Self::on_table_reused`] and [`Self::on_table_cache_trim`].
    pub fn on_table_retired(&mut self, page_pa: u64, cache: usize) {
        if self.cache_reference_to(page_pa).is_none() {
            // Nothing can walk into it: its context was torn down and invalidated first.
            return;
        }
        if self.retired[..self.retired_count].iter().any(|r| r.page_pa == page_pa) {
            return;
        }
        if self.retired_count >= MAX_RETIRED_TABLES {
            self.record_hazard_fmt(format_args!(
                "Model capacity exceeded: more than {MAX_RETIRED_TABLES} retired table pages \
                 awaiting invalidation (raise MAX_RETIRED_TABLES)"
            ));
            return;
        }
        self.retired[self.retired_count] = RetiredTable { page_pa, cache };
        self.retired_count += 1;
    }

    /// Observes the driver taking the page at `page_pa` out of a page cache to use as a table
    /// again. Its contents are about to change, so nothing may still be able to walk into it,
    /// and no other table retired to the same cache may still await its invalidation.
    pub fn on_table_reused(&mut self, page_pa: u64, cache: usize) {
        if let Some(e) = self.cache_reference_to(page_pa) {
            self.record_hazard_fmt(format_args!(
                "Table page {:#x} taken out of the page cache for reuse before TLBI/TLBSYNC: still \
                 referenced by cached descriptor [asid {:#x} level {} iova {:#x}: pte {:#x} read \
                 from table {:#x}]",
                page_pa, e.asid, e.level, e.iova_prefix, e.pte, e.table_pa
            ));
        } else if let Some((n, first)) = self.retired_to_cache(cache) {
            self.record_hazard_fmt(format_args!(
                "Table page {page_pa:#x} taken out of the page cache while {n} retired table \
                 page(s) still await their invalidation (first {first:#x})"
            ));
        }
        self.untrack_table(page_pa);
    }

    /// How many tables retired to `cache` still await their invalidation, and the first of them.
    /// (Tables retired to another cache are another operation's, on another address space,
    /// which may be halfway through on another thread.)
    fn retired_to_cache(&self, cache: usize) -> Option<(usize, u64)> {
        let mut mine = self.retired[..self.retired_count].iter().filter(|r| r.cache == cache);
        let first = mine.next()?;
        Some((1 + mine.count(), first.page_pa))
    }

    /// Observes the driver starting to trim a page cache, whether or not the trim frees anything.
    /// Every table retired since the last invalidation must have had its own by now: the pages a
    /// trim frees are whichever happen to be oldest, and the driver cannot rely on those not
    /// being the ones just retired.
    pub fn on_table_cache_trim(&mut self, cache: usize) {
        if let Some((n, first)) = self.retired_to_cache(cache) {
            self.record_hazard_fmt(format_args!(
                "Page cache trimmed while {n} retired table page(s) still await their invalidation \
                 (first {first:#x}): the trim must come after TLBI/TLBSYNC"
            ));
        }
    }

    /// Returns `true` if any invalidation within `scope` has been posted and not yet completed
    /// (whether or not a sync covering it has begun).
    pub fn has_incomplete_inval(&self, scope: SyncScope) -> bool {
        self.pending.iter().take(self.pending_count).any(|op| scope.covers(op.scope))
    }

    /// Says whether devices may be making accesses in the middle of the driver's operations,
    /// as they do when a test has other threads running them, or only between operations.
    ///
    /// Between operations, an access which finds the caches holding something memory no longer
    /// does is the driver's mistake: it returned without invalidating. In the middle of one it
    /// is what an unmap looks like between its store and its invalidation, and is reported to
    /// the caller ([`DmaFaultType::StaleTlbHit`]) but not as a hazard.
    pub fn set_mid_operation(&mut self, mid_operation: bool) {
        self.mid_operation = mid_operation;
    }

    /// Returns `true` if a sync within `scope` has begun and has not yet completed.
    pub fn sync_in_progress(&self, scope: SyncScope) -> bool {
        self.pending.iter().take(self.pending_count).any(|op| op.syncing && scope.covers(op.scope))
    }

    /// Observes a CPU write to a 64-bit PTE slot at `(page_pa, entry_idx)` at `level`.
    pub fn on_pte_write(
        &mut self,
        phys_mem: &SimPhysMem,
        page_pa: u64,
        entry_idx: u32,
        old_cpu_val: u64,
        new_val: u64,
        level: u32,
    ) {
        if !phys_mem.is_page_allocated(page_pa) {
            return;
        }

        // The driver says which level it believes it is writing. The model knows the level of
        // every table it has seen linked into a tree; when it does, it trusts its own view and
        // reports a disagreement.
        self.descriptor_write_count += 1;
        let claimed_level = level;
        let owner = self.find_table_owner(page_pa);
        let level = match owner {
            Some(owner) => {
                if claimed_level != DESCRIPTOR_LEVEL_UNKNOWN && owner.level != claimed_level {
                    self.record_hazard_fmt(format_args!(
                        "Descriptor write claims level {} but table {:#x} is linked at level {} \
                         [index {}: new {:#x}]",
                        claimed_level, page_pa, owner.level, entry_idx, new_val
                    ));
                }
                owner.level
            }
            None => claimed_level,
        };

        // Check malformed VMSAv8-64 descriptor encodings and hardware-writable PTE attribute
        // hazards.
        if (new_val & VALID_ENTRY_BIT) == 0 {
            if new_val != 0 {
                self.record_hazard_fmt(format_args!(
                    "Wrote non-zero invalid descriptor [table {:#x} index {} level {}: old {:#x} \
                     -> new {:#x}]",
                    page_pa, entry_idx, level, old_cpu_val, new_val
                ));
            }
        } else if level < 3 {
            if !is_table_entry(new_val) {
                self.record_hazard_fmt(format_args!(
                    "Wrote valid non-table descriptor at intermediate level [table {:#x} index {} \
                     level {}: new {:#x}]",
                    page_pa, entry_idx, level, new_val
                ));
            } else if (new_val & TABLE_HIER_ATTR_MASK) != 0 {
                self.record_hazard_fmt(format_args!(
                    "Wrote table descriptor with hierarchical attribute bits [63:59] set, which \
                     the model does not apply [table {:#x} index {} level {}: new {:#x}]",
                    page_pa, entry_idx, level, new_val
                ));
            }
        } else if level == 3 {
            if (new_val & PAGE_ENTRY_BIT) == 0 {
                self.record_hazard_fmt(format_args!(
                    "Wrote valid L3 descriptor missing PAGE_ENTRY_BIT [table {:#x} index {}: \
                     new {:#x}]",
                    page_pa, entry_idx, new_val
                ));
            }
            if (new_val & PAGE_ENTRY_ACCESS_FLAG_BIT) == 0 {
                self.record_hazard_fmt(format_args!(
                    "Valid leaf PTE written with AF=0 (hardware PTE update hazard) [table {:#x} \
                     index {}: new {:#x}]",
                    page_pa, entry_idx, new_val
                ));
            }
            if (new_val & PAGE_ENTRY_DBM_BIT) != 0 {
                self.record_hazard_fmt(format_args!(
                    "Valid leaf PTE written with DBM=1 (hardware dirty-bit update hazard) \
                     [table {:#x} index {}: new {:#x}]",
                    page_pa, entry_idx, new_val
                ));
            }
            // The cache this model keeps is tagged by context, so it cannot itself show what a
            // global TLB entry does: be used by another context with the same VMID, and survive
            // an invalidation by ASID. A driver which depends on neither must never write one.
            if (new_val & PAGE_ENTRY_NOT_GLOBAL_BIT) == 0 {
                self.record_hazard_fmt(format_args!(
                    "Valid leaf PTE written with nG=0 (a global TLB entry is not confined to its \
                     address space) [table {:#x} index {}: new {:#x}]",
                    page_pa, entry_idx, new_val
                ));
            }
            if (new_val & LEAF_SH_MASK) != LEAF_SH_MASK {
                self.record_hazard_fmt(format_args!(
                    "Valid leaf PTE written with SH != 0b11 (translated DMA would not be Inner \
                     Shareable) [table {:#x} index {}: new {:#x}]",
                    page_pa, entry_idx, new_val
                ));
            }
        }

        let pa = page_pa + (entry_idx as u64) * 8;
        let poc_val = phys_mem.read_poc_dram64(pa).unwrap_or(0);
        let prev_val = if (old_cpu_val & VALID_ENTRY_BIT) != 0 { old_cpu_val } else { poc_val };

        // Break-Before-Make check: overwriting a valid descriptor with a different valid
        // descriptor without an intermediate invalid state (`0`) + cache clean + TLBI + TLBSYNC
        // is an architectural hazard. A valid value that is still in PoC DRAM (cleared in the CPU
        // view but never cleaned) counts as "old".
        if (prev_val & VALID_ENTRY_BIT) != 0
            && (new_val & VALID_ENTRY_BIT) != 0
            && prev_val != new_val
        {
            self.record_hazard_fmt(format_args!(
                "Break-Before-Make violation: valid descriptor overwritten with a different valid \
                 descriptor [table {:#x} index {} level {}: cpu old {:#x}, poc {:#x} -> new {:#x}]",
                page_pa, entry_idx, level, old_cpu_val, poc_val, new_val
            ));
        }

        let Some(owner) = owner else {
            return;
        };
        if (new_val & VALID_ENTRY_BIT) == 0 {
            return;
        }

        let entry_iova = owner.base_iova + ((entry_idx as u64) << level_shift(owner.level));

        // The CPU cache may write this line back at any instant. If the PWC/IOTLB still holds a
        // different valid descriptor for the same `(vmid, asid, level, iova)` because an earlier
        // break was never invalidated and synced, hardware could use either one.
        if let Some(stale) =
            self.find_other_version(owner.vmid, owner.asid, owner.level, entry_iova, new_val)
        {
            self.record_hazard_fmt(format_args!(
                "Break-Before-Make violation: valid descriptor written while a different \
                 un-invalidated version is still cached (missing TLBI/TLBSYNC) [asid {:#x} \
                 level {} iova {:#x}: cached {:#x} vs new {:#x}]",
                owner.asid, owner.level, entry_iova, stale, new_val
            ));
        }

        // The dirty line may already have been written back and walked by any enabled context
        // sharing `(owner.vmid, owner.asid)`. From this instant the new descriptor counts as cached
        // until it is invalidated and synced, even if the driver clears it again before ever
        // cleaning it.
        if self.cbs.iter().any(|cb| {
            cb.enabled
                && cb.va64
                && !cb.epd0
                && cb.ttbr0_paddr != 0
                && cb.vmid == owner.vmid
                && cb.asid == owner.asid
        }) {
            self.load_descriptor(owner.vmid, owner.asid, owner.level, entry_iova, new_val, page_pa);
        }

        if owner.level < 3 && is_table_entry(new_val) {
            let child_pa = get_table_entry_paddr(new_val);
            self.track_table(
                child_pa,
                owner.vmid,
                owner.asid,
                owner.cb_idx,
                owner.level + 1,
                entry_iova,
            );
        }
    }

    /// Observes a `clean_dcache_range` call and performs an eager speculative walk over PoC DRAM
    /// for any enabled Stage-1 context whose tracked translation tables overlap `[start_pa,
    /// start_pa + len)`.
    pub fn on_cache_clean(&mut self, phys_mem: &SimPhysMem, start_pa: u64, len: usize) {
        if len == 0 {
            return;
        }
        let first_page = start_pa & !PAGE_MASK;
        let last_page = start_pa.saturating_add((len - 1) as u64) & !PAGE_MASK;
        const _: () = assert!(MAX_SIM_CONTEXT_BANKS <= u128::BITS as usize);
        let mut cbs_to_walk = 0u128;
        let mut page_pa = first_page;
        loop {
            if phys_mem.is_page_allocated(page_pa) {
                for slot in &self.table_ownership {
                    if slot.occupied && slot.table_pa == page_pa {
                        for (cb_idx, cb) in self.cbs.iter().enumerate() {
                            if cb.enabled
                                && (cb_idx as u32 == slot.cb_idx
                                    || (cb.vmid == slot.vmid && cb.asid == slot.asid))
                            {
                                cbs_to_walk |= 1u128 << cb_idx;
                            }
                        }
                    }
                }
                for (cb_idx, cb) in self.cbs.iter().enumerate() {
                    if cb.enabled && cb.ttbr0_paddr == page_pa {
                        cbs_to_walk |= 1u128 << cb_idx;
                    }
                }
            }
            if page_pa >= last_page {
                break;
            }
            page_pa += PAGE_SIZE;
        }
        while cbs_to_walk != 0 {
            let cb_idx = cbs_to_walk.trailing_zeros();
            cbs_to_walk &= cbs_to_walk - 1;
            self.speculative_walk_cb(phys_mem, cb_idx);
        }
    }

    /// Observes a physical page free of `page_pa`, verifying that no dirty cache lines, active
    /// TTBR0 roots, or cached PWC/IOTLB references remain.
    pub fn on_page_free(&mut self, phys_mem: &mut SimPhysMem, page_pa: u64) {
        if !phys_mem.on_page_free(page_pa) {
            return;
        }

        // Freeing translation table memory while a sync is still in progress means the driver
        // requested the sync but did not wait for it to complete. (A sync another thread began
        // is that thread's to wait for: it is in the middle of an operation of its own.)
        let me = host_env::concurrent_thread_id();
        if self
            .pending
            .iter()
            .take(self.pending_count)
            .any(|op| op.syncing && (op.syncers & (1u16 << me)) != 0)
        {
            self.record_hazard_fmt(format_args!(
                "Page {page_pa:#x} freed while a TLB sync is still in progress (completion was not \
                 awaited)"
            ));
        }

        // Verify that `page_pa` is not still installed as the active `TTBR0` root of any enabled
        // Context Bank.
        for cb_idx in 0..MAX_SIM_CONTEXT_BANKS {
            let cb = self.cbs[cb_idx];
            if cb.enabled && !cb.epd0 && cb.ttbr0_paddr == page_pa {
                self.record_hazard_fmt(format_args!(
                    "Use-after-free hazard: page {:#x} freed while installed as TTBR0 of enabled \
                     context {}",
                    page_pa, cb_idx
                ));
                break;
            }
        }

        // Verify that no dirty CPU cache lines remain uncleaned relative to PoC DRAM.
        // (`host_env::pmm_free_page` asserts both views are zero right after this observer
        // returns; checking here records explicit hazard-log context before that panic.)
        let mut offset = 0u64;
        while offset < PAGE_SIZE {
            let pa = page_pa + offset;
            let cpu = phys_mem.read_cpu_cache64(pa);
            let poc = phys_mem.read_poc_dram64(pa);
            if cpu != poc {
                self.record_hazard_fmt(format_args!(
                    "Page {:#x} freed with dirty CPU cache lines not cleaned to PoC [offset {:#x}: \
                     cpu {:?} vs poc {:?}]",
                    page_pa, offset, cpu, poc
                ));
                break;
            }
            offset += 8;
        }

        // Verify that the PWC/IOTLB holds no descriptor that points at `page_pa` as a next-level
        // table, and no descriptor that was read out of `page_pa`. Either means the page is being
        // freed before its invalidation was issued and synced.
        if let Some(e) = self.cache_reference_to(page_pa) {
            self.record_hazard_fmt(format_args!(
                "Premature page-table free before TLBI/TLBSYNC: page {:#x} still referenced by \
                 cached descriptor [asid {:#x} level {} iova {:#x}: pte {:#x} read from \
                 table {:#x}]",
                page_pa, e.asid, e.level, e.iova_prefix, e.pte, e.table_pa
            ));
        }

        self.untrack_table(page_pa);
        if let Some(i) =
            self.retired[..self.retired_count].iter().position(|r| r.page_pa == page_pa)
        {
            self.retired_count -= 1;
            self.retired[i] = self.retired[self.retired_count];
        }
    }

    /// Observes the last pin of the page at `page_pa` being released: the page goes back to its
    /// VMO and from there to the PMM, which may hand it to anyone. Any descriptor which still
    /// translates to it, in memory or cached, lets a device reach whatever the page holds next.
    ///
    /// Every valid descriptor hardware can reach is in the cache (it is loaded eagerly), so the
    /// cache is all that needs checking.
    pub fn on_page_unpinned(&mut self, page_pa: u64) {
        let found = self
            .occupied_cache_slice()
            .iter()
            .find(|e| e.occupied && e.level == 3 && get_table_entry_paddr(e.pte) == page_pa)
            .copied();
        if let Some(e) = found {
            self.record_hazard_fmt(format_args!(
                "Pinned page {:#x} released while a device can still reach it (unmap, TLBI and \
                 TLBSYNC must come first) [asid {:#x} iova {:#x}: pte {:#x} read from table {:#x}]",
                page_pa, e.asid, e.iova_prefix, e.pte, e.table_pa
            ));
        }
    }

    /// Simulates a Stage-1 DMA translation for `(cb_idx, iova, perms)` using only `poc_dram_view`
    /// and the simulated PWC/IOTLB.
    pub fn translate_stage1(
        &mut self,
        phys_mem: &SimPhysMem,
        cb_idx: u32,
        iova: u64,
        perms: u32,
        privilege: AccessPrivilege,
    ) -> DmaTranslationResult {
        self.last_walk_level = 0;
        let idx = cb_idx as usize;
        if idx >= MAX_SIM_CONTEXT_BANKS || !self.cbs[idx].enabled {
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }
        let cfg = self.cbs[idx];
        // Verify Stage-1 AArch64 4KB granule configuration (`va64 == true`, `tg0 == 0`).
        if !cfg.va64 || cfg.tg0 != 0 {
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }
        // When `EPD0 == 1`, new table walks are disabled, but a previously cached leaf TLB entry
        // can still hit if the driver did not invalidate and sync the TLB.
        if cfg.epd0 {
            let iova_page = iova & !PAGE_MASK;
            if let Some(stale) = self.find_other_version(cfg.vmid, cfg.asid, 3, iova_page, 0) {
                self.record_hazard_fmt(format_args!(
                    "Stale IOTLB hit with EPD0=1 (missing TLBI/TLBSYNC) [cb {} asid {:#x} iova {:#x}: cached {:#x}]",
                    cb_idx, cfg.asid, iova, stale
                ));
                return DmaTranslationResult::fault(DmaFaultType::StaleTlbHit);
            }
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }
        if cfg.ttbr0_paddr == 0 {
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }
        // Check `TCR.T0SZ`: this 3/4-level walker models VMSAv8-64 4KB input spaces with
        // `16 <= T0SZ <= 33` (`2^(64 - T0SZ)` bytes: Level 0 start for `16..=24`, Level 1 start
        // for `25..=33`). Report a model hazard if a translating context uses an unsupported `T0SZ`.
        let Some(start_level) = t0sz_start_level(cfg.t0sz) else {
            self.record_hazard_fmt(format_args!(
                "Translating context configured with unsupported T0SZ {} (3/4-level 4KB walker \
                 requires 16..=33) [cb {} iova {:#x}]",
                cfg.t0sz, cb_idx, iova
            ));
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        };
        if (iova >> (64 - cfg.t0sz)) != 0 {
            // Outside the lower region. Addresses in the upper region are resolved through a
            // second root unless that is disabled, and the model has no second root.
            let upper_start = if cfg.t1sz == 0 {
                0
            } else if cfg.t1sz >= 64 {
                u64::MAX
            } else {
                0u64.wrapping_sub(1u64 << (64 - cfg.t1sz))
            };
            if !cfg.epd1 && cfg.t1sz < 64 && iova >= upper_start {
                self.record_hazard_fmt(format_args!(
                    "Access to the upper input address region with EPD1 == 0: hardware would walk \
                     the second translation table root, which the driver never sets up [cb {} \
                     iova {:#x}]",
                    cb_idx, iova
                ));
            }
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }

        let iova_page = iova & !PAGE_MASK;
        let page_offset = iova & PAGE_MASK;
        let vmid = cfg.vmid;
        let asid = cfg.asid;

        let mut table_pa = cfg.ttbr0_paddr;
        for level in start_level..4u32 {
            self.last_walk_level = level;
            let prefix = level_prefix(iova_page, level);
            let slot_idx = (iova_page >> level_shift(level)) & 0x1ff;
            let Some(pte) = phys_mem.read_poc_dram64(table_pa + slot_idx * 8) else {
                return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
            };

            if (pte & VALID_ENTRY_BIT) == 0 {
                // PoC DRAM says "no translation". If a valid version is still cached, hardware
                // can still translate through it.
                if let Some(stale) = self.find_other_version(vmid, asid, level, prefix, pte) {
                    if !self.mid_operation {
                        self.record_hazard_fmt(format_args!(
                            "Stale PWC/IOTLB hit on a descriptor that is invalid in PoC DRAM \
                             (missing TLBI/TLBSYNC) [cb {} asid {:#x} level {} iova {:#x}: \
                             cached {:#x}]",
                            cb_idx, asid, level, iova, stale
                        ));
                    }
                    return DmaTranslationResult::fault(DmaFaultType::StaleTlbHit);
                }
                return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
            }

            if let Some(other) = self.find_other_version(vmid, asid, level, prefix, pte) {
                self.record_hazard_fmt(format_args!(
                    "PWC/IOTLB holds a version that disagrees with PoC DRAM (missing cache \
                     clean or TLBI/TLBSYNC) [cb {} asid {:#x} level {} iova {:#x}: \
                     cached {:#x} vs poc {:#x}]",
                    cb_idx, asid, level, iova, other, pte
                ));
                return DmaTranslationResult::fault(DmaFaultType::TlbConflict);
            }
            self.load_descriptor(vmid, asid, level, prefix, pte, table_pa);

            if level < 3 {
                if !is_table_entry(pte) {
                    return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
                }
                table_pa = get_table_entry_paddr(pte);
                if cfg.output_addr_bits.is_some_and(|bits| bits < 64 && (table_pa >> bits) != 0) {
                    return DmaTranslationResult::fault(DmaFaultType::AddressSizeFault);
                }
                continue;
            }

            if (pte & PAGE_ENTRY_BIT) == 0 {
                return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
            }
            let out_pa = get_table_entry_paddr(pte);
            if cfg.output_addr_bits.is_some_and(|bits| bits < 64 && (out_pa >> bits) != 0) {
                return DmaTranslationResult::fault(DmaFaultType::AddressSizeFault);
            }
            if (pte & PAGE_ENTRY_ACCESS_FLAG_BIT) == 0 {
                self.record_hazard_fmt(format_args!(
                    "Hardware walked valid leaf PTE with AF=0 [cb {} asid {:#x} iova {:#x}: \
                     pte {:#x}]",
                    cb_idx, asid, iova, pte
                ));
                return DmaTranslationResult::fault(DmaFaultType::AccessFlagFault);
            }
            if (pte & PAGE_ENTRY_DBM_BIT) != 0 {
                self.record_hazard_fmt(format_args!(
                    "Hardware walked valid leaf PTE with DBM=1 [cb {} asid {:#x} iova {:#x}: \
                     pte {:#x}]",
                    cb_idx, asid, iova, pte
                ));
            }

            let permitted = match privilege {
                AccessPrivilege::Unprivileged => leaf_permits(pte, perms, false),
                AccessPrivilege::Privileged => leaf_permits(pte, perms, true),
                AccessPrivilege::AsPresented => {
                    leaf_permits(pte, perms, false) || leaf_permits(pte, perms, true)
                }
            };
            if !permitted {
                return DmaTranslationResult::fault(DmaFaultType::PermissionFault);
            }
            return DmaTranslationResult::ok(out_pa | page_offset);
        }
        DmaTranslationResult::fault(DmaFaultType::TranslationFault)
    }

    /// Checks the invariants that must hold whenever no driver operation is in progress, recording
    /// a hazard for each violation. Returns `true` if no hazard is recorded (now or earlier).
    ///
    /// 1. No TLB invalidation is posted but not yet synced.
    /// 2. Every cached PWC/IOTLB descriptor is still what a fresh walk of PoC DRAM from an enabled
    ///    context with that ASID would read. Anything else is a stale entry: the driver changed or
    ///    removed a translation and returned without completing its invalidation.
    ///
    /// Without this, a missing invalidation is only noticed if a later step happens to reuse or
    /// probe the same input address.
    pub fn verify_quiescent(&mut self, phys_mem: &SimPhysMem) -> bool {
        if self.pending_count != 0 {
            let syncing =
                self.pending.iter().take(self.pending_count).filter(|op| op.syncing).count();
            let posted = self.pending_count;
            self.record_hazard_fmt(format_args!(
                "TLB invalidation posted but not synced to completion at the end of an operation \
                 [{posted} posted, of which {syncing} have a sync in progress]"
            ));
        }

        if self.retired_count != 0 {
            let (n, first) = (self.retired_count, self.retired[0].page_pa);
            self.record_hazard_fmt(format_args!(
                "{n} table page(s) retired to a page cache were never invalidated by the end of \
                 the operation (first {first:#x})"
            ));
        }

        if let Some((page_pa, offset, cpu, poc)) = phys_mem.first_uncleaned_store() {
            self.record_hazard_fmt(format_args!(
                "Page {page_pa:#x} holds a store which was not cleaned to PoC by the end of the \
                 operation [offset {offset:#x}: cpu {cpu:#x} vs poc {poc:#x}]"
            ));
        }

        if phys_mem.tracking_overflowed() {
            self.record_hazard_fmt(format_args!(
                "Model capacity exceeded: more than {MAX_SIM_ALLOCATED_PAGES} pages allocated \
                 (raise MAX_SIM_ALLOCATED_PAGES)"
            ));
        }

        // Every context which is translating must be configured the way the model (and the
        // driver's own reasoning) assumes.
        for cb_idx in 0..MAX_SIM_CONTEXT_BANKS {
            let cb = self.cbs[cb_idx];
            if !cb.enabled || cb.epd0 {
                continue;
            }
            if !cb.va64 {
                self.record_hazard_fmt(format_args!(
                    "Context {cb_idx} is translating with VA64 == false (only VMSAv8-64 is \
                     supported)"
                ));
                continue;
            }
            if cb.ttbr0_paddr == 0 {
                continue;
            }
            if !cb.epd1 {
                self.record_hazard_fmt(format_args!(
                    "Context {cb_idx} is translating with EPD1 == 0: upper-region addresses would \
                     walk a second translation table root which the driver never sets up"
                ));
            }
            if cb.ha || cb.hd {
                self.record_hazard_fmt(format_args!(
                    "Context {} is translating with hardware translation table updates enabled \
                     (HA={}, HD={})",
                    cb_idx, cb.ha, cb.hd
                ));
            }
            if cb.tg0 != 0 {
                self.record_hazard_fmt(format_args!(
                    "Context {} is translating with TG0={} (only the 4KB granule is supported)",
                    cb_idx, cb.tg0
                ));
            }
            if t0sz_start_level(cb.t0sz).is_none() {
                self.record_hazard_fmt(format_args!(
                    "Context {cb_idx} is translating with unsupported T0SZ={} (3/4-level 4KB \
                     walker requires 16..=33)",
                    cb.t0sz
                ));
            }
        }

        // Collect a bounded number of violations first; recording needs `&mut self`.
        const MAX_REPORTED: usize = 4;
        let mut stale = [(CacheEntry::default(), None::<u64>); MAX_REPORTED];
        let mut stale_count = 0usize;
        for slot in self.occupied_cache_slice() {
            if !slot.occupied {
                continue;
            }
            let current = self.walk_poc_to_level(
                phys_mem,
                slot.vmid,
                slot.asid,
                slot.level as u32,
                slot.iova_prefix,
            );
            if current != Some(slot.pte) {
                if stale_count < MAX_REPORTED {
                    stale[stale_count] = (*slot, current);
                }
                stale_count += 1;
            }
        }
        for (e, current) in stale.iter().take(stale_count.min(MAX_REPORTED)) {
            self.record_hazard_fmt(format_args!(
                "Stale cached descriptor at the end of an operation (missing TLBI/TLBSYNC) \
                 [asid {:#x} level {} iova {:#x}: cached {:#x} read from table {:#x}, PoC walk now \
                 yields {:x?}; {} stale in total]",
                e.asid, e.level, e.iova_prefix, e.pte, e.table_pa, current, stale_count
            ));
        }

        !self.has_hazard()
    }

    /// Walks PoC DRAM from the root of the enabled context using `(vmid, asid)` and returns the
    /// descriptor a walk for `iova` reads at `level`, or `None` if no enabled context uses
    /// `(vmid, asid)` or the walk cannot reach that level.
    fn walk_poc_to_level(
        &self,
        phys_mem: &SimPhysMem,
        vmid: u16,
        asid: u16,
        level: u32,
        iova: u64,
    ) -> Option<u64> {
        let cb = self.cbs.iter().find(|cb| {
            cb.enabled
                && cb.va64
                && !cb.epd0
                && cb.ttbr0_paddr != 0
                && t0sz_start_level(cb.t0sz).is_some()
                && cb.vmid == vmid
                && cb.asid == asid
        })?;
        let start_level = t0sz_start_level(cb.t0sz)?;
        if level < start_level || iova >= (1u64 << (64 - cb.t0sz)) {
            return None;
        }
        let mut table_pa = cb.ttbr0_paddr;
        for l in start_level..=level {
            let idx = (iova >> level_shift(l)) & 0x1ff;
            let pte = phys_mem.read_poc_dram64(table_pa + idx * 8)?;
            if l == level {
                return Some(pte);
            }
            if (pte & VALID_ENTRY_BIT) == 0 || !is_table_entry(pte) {
                return None;
            }
            table_pa = get_table_entry_paddr(pte);
        }
        None
    }

    fn eager_speculative_walk_all(&mut self, phys_mem: &SimPhysMem) {
        self.walk_gen = self.walk_gen.wrapping_add(1);
        for cb_idx in 0..(MAX_SIM_CONTEXT_BANKS as u32) {
            if self.cbs[cb_idx as usize].enabled {
                self.speculative_walk_cb(phys_mem, cb_idx);
            }
        }
    }

    fn speculative_walk_cb(&mut self, phys_mem: &SimPhysMem, cb_idx: u32) {
        let cfg = self.cbs[cb_idx as usize];
        if !cfg.enabled || !cfg.va64 || cfg.epd0 || cfg.ttbr0_paddr == 0 {
            return;
        }
        let Some(start_level) = t0sz_start_level(cfg.t0sz) else {
            self.record_hazard_fmt(format_args!(
                "Translating context configured with unsupported T0SZ {} (3/4-level 4KB walker \
                 requires 16..=33) [cb {}]",
                cfg.t0sz, cb_idx
            ));
            return;
        };
        let max_iova_excl = 1u64 << (64 - cfg.t0sz);
        self.speculative_walk_table(
            phys_mem,
            cfg.vmid,
            cfg.asid,
            cb_idx,
            cfg.ttbr0_paddr,
            start_level,
            0,
            max_iova_excl,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn speculative_walk_table(
        &mut self,
        phys_mem: &SimPhysMem,
        vmid: u16,
        asid: u16,
        cb_idx: u32,
        table_pa: u64,
        level: u32,
        base_iova: u64,
        max_iova_excl: u64,
    ) {
        // A table descriptor that is valid in PoC DRAM but points at memory which is not an
        // allocated page means hardware can walk freed (or never-owned) memory.
        let Some(entries) = phys_mem.read_poc_dram_page(table_pa) else {
            self.record_hazard_fmt(format_args!(
                "Speculative walk reached unallocated table page {:#x} [asid {:#x} level {} base \
                 iova {:#x}]",
                table_pa, asid, level, base_iova
            ));
            return;
        };

        self.track_table(table_pa, vmid, asid, cb_idx, level, base_iova);
        let shift = level_shift(level);

        for (idx_usize, &pte) in entries.iter().enumerate() {
            let idx = idx_usize as u64;
            let entry_iova = base_iova + (idx << shift);
            if entry_iova >= max_iova_excl {
                if pte != 0 {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found non-zero PTE outside T0SZ input range [asid {:#x} \
                         table {:#x} level {} index {} iova {:#x} >= {:#x}: pte {:#x}]",
                        asid, table_pa, level, idx, entry_iova, max_iova_excl, pte
                    ));
                }
                continue;
            }
            if (pte & VALID_ENTRY_BIT) == 0 {
                if pte != 0 {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found non-zero invalid PTE in PoC DRAM [asid {:#x} \
                         table {:#x} level {} index {}: pte {:#x}]",
                        asid, table_pa, level, idx, pte
                    ));
                }
                continue;
            }

            // Hardware may load any valid descriptor it can reach. A second, different version
            // for the same `(vmid, asid, level, iova)` means an earlier one was never invalidated.
            if let Some(other) = self.find_other_version(vmid, asid, level, entry_iova, pte) {
                // Report each conflicting pair once, when the new version is first loaded.
                if !self.has_version(vmid, asid, level, entry_iova, pte) {
                    self.record_hazard_fmt(format_args!(
                        "Multi-version PWC/IOTLB conflict: new descriptor loaded while a different \
                         version is still cached [asid {:#x} level {} iova {:#x}: cached {:#x} vs \
                         loaded {:#x}]",
                        asid, level, entry_iova, other, pte
                    ));
                }
            }
            self.load_descriptor(vmid, asid, level, entry_iova, pte, table_pa);

            if level < 3 {
                if !is_table_entry(pte) {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found valid non-table descriptor at intermediate level \
                         [asid {:#x} table {:#x} level {} index {}: pte {:#x}]",
                        asid, table_pa, level, idx, pte
                    ));
                    continue;
                }
                if (pte & TABLE_HIER_ATTR_MASK) != 0 {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found table descriptor with hierarchical attribute bits \
                         [63:59] set [asid {:#x} table {:#x} level {} index {}: pte {:#x}]",
                        asid, table_pa, level, idx, pte
                    ));
                }
                self.speculative_walk_table(
                    phys_mem,
                    vmid,
                    asid,
                    cb_idx,
                    get_table_entry_paddr(pte),
                    level + 1,
                    entry_iova,
                    max_iova_excl,
                );
            } else if (pte & PAGE_ENTRY_BIT) == 0 {
                self.record_hazard_fmt(format_args!(
                    "Speculative walk found valid L3 descriptor missing PAGE_ENTRY_BIT [asid {:#x} \
                     table {:#x} index {}: pte {:#x}]",
                    asid, table_pa, idx, pte
                ));
            } else {
                if (pte & PAGE_ENTRY_ACCESS_FLAG_BIT) == 0 {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found valid leaf PTE with AF=0 [asid {:#x} table {:#x} \
                         index {}: pte {:#x}]",
                        asid, table_pa, idx, pte
                    ));
                }
                if (pte & PAGE_ENTRY_DBM_BIT) != 0 {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found valid leaf PTE with DBM=1 [asid {:#x} table {:#x} \
                         index {}: pte {:#x}]",
                        asid, table_pa, idx, pte
                    ));
                }
                if (pte & LEAF_SH_MASK) != LEAF_SH_MASK {
                    self.record_hazard_fmt(format_args!(
                        "Speculative walk found valid leaf PTE with SH != 0b11 [asid {:#x} table \
                         {:#x} index {}: pte {:#x}]",
                        asid, table_pa, idx, pte
                    ));
                }
            }
        }
    }

    fn track_table(
        &mut self,
        table_pa: u64,
        vmid: u16,
        asid: u16,
        cb_idx: u32,
        level: u32,
        base_iova: u64,
    ) {
        let walk_gen = self.walk_gen;
        for i in 0..self.table_ownership.len() {
            let slot = self.table_ownership[i];
            if slot.occupied && slot.table_pa == table_pa {
                if slot.last_walk_gen == walk_gen
                    && (slot.vmid != vmid
                        || slot.asid != asid
                        || slot.level != level
                        || slot.base_iova != base_iova)
                {
                    self.record_hazard_fmt(format_args!(
                        "Translation table page {:#x} aliased within one walk pass: \
                         (vmid {:#x}, asid {:#x}, level {}, base {:#x}) vs (vmid {:#x}, asid {:#x}, level {}, base {:#x})",
                        table_pa,
                        slot.vmid,
                        slot.asid,
                        slot.level,
                        slot.base_iova,
                        vmid,
                        asid,
                        level,
                        base_iova
                    ));
                }
                let slot = &mut self.table_ownership[i];
                slot.vmid = vmid;
                slot.asid = asid;
                slot.cb_idx = cb_idx;
                slot.level = level;
                slot.base_iova = base_iova;
                slot.last_walk_gen = walk_gen;
                return;
            }
        }
        for slot in &mut self.table_ownership {
            if !slot.occupied {
                *slot = TableOwnership {
                    occupied: true,
                    table_pa,
                    vmid,
                    asid,
                    cb_idx,
                    level,
                    base_iova,
                    last_walk_gen: walk_gen,
                };
                return;
            }
        }
        // The model is meant to be unbounded; running out of storage is reported as a hazard so
        // the test fails cleanly.
        if !self.tables_overflowed {
            self.tables_overflowed = true;
            self.record_hazard_fmt(format_args!(
                "Model capacity exceeded: more than {MAX_TRACKED_TABLES} translation table pages \
                 in use (raise MAX_TRACKED_TABLES)"
            ));
        }
    }

    fn untrack_table(&mut self, table_pa: u64) {
        for slot in &mut self.table_ownership {
            if slot.occupied && slot.table_pa == table_pa {
                *slot = TableOwnership::default();
            }
        }
    }

    fn find_table_owner(&self, table_pa: u64) -> Option<TableOwnership> {
        for slot in &self.table_ownership {
            if slot.occupied && slot.table_pa == table_pa {
                return Some(*slot);
            }
        }
        None
    }

    #[inline]
    fn cache_hash(asid: u16, level: u32, iova_prefix: u64) -> usize {
        let key = (iova_prefix >> PAGE_SHIFT)
            ^ ((asid as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
            ^ ((level as u64) << 61);
        let mixed = key.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        ((mixed ^ (mixed >> 29)) as usize) & (MAX_CACHE_SLOTS - 1)
    }

    /// Returns `true` if the cache holds exactly `pte` for `(vmid, asid, level, iova_prefix)`.
    fn has_version(&self, vmid: u16, asid: u16, level: u32, iova_prefix: u64, pte: u64) -> bool {
        if self.cache_count == 0 {
            return false;
        }
        let mut idx = Self::cache_hash(asid, level, iova_prefix);
        // Linear probing with backward-shift deletion: a probe chain never contains a hole.
        while self.cache[idx].occupied {
            let e = &self.cache[idx];
            if e.vmid == vmid
                && e.asid == asid
                && e.level as u32 == level
                && e.iova_prefix == iova_prefix
                && e.pte == pte
            {
                return true;
            }
            idx = (idx + 1) & (MAX_CACHE_SLOTS - 1);
        }
        false
    }

    /// Returns a cached descriptor for `(vmid, asid, level, iova_prefix)` whose value differs from
    /// `pte`, if any.
    fn find_other_version(
        &self,
        vmid: u16,
        asid: u16,
        level: u32,
        iova_prefix: u64,
        pte: u64,
    ) -> Option<u64> {
        if self.cache_count == 0 {
            return None;
        }
        let mut idx = Self::cache_hash(asid, level, iova_prefix);
        while self.cache[idx].occupied {
            let e = &self.cache[idx];
            if e.vmid == vmid
                && e.asid == asid
                && e.level as u32 == level
                && e.iova_prefix == iova_prefix
                && e.pte != pte
            {
                return Some(e.pte);
            }
            idx = (idx + 1) & (MAX_CACHE_SLOTS - 1);
        }
        None
    }

    /// Adds `pte` to the set of cached versions for `(vmid, asid, level, iova_prefix)`.
    fn load_descriptor(
        &mut self,
        vmid: u16,
        asid: u16,
        level: u32,
        iova_prefix: u64,
        pte: u64,
        table_pa: u64,
    ) {
        let mut idx = Self::cache_hash(asid, level, iova_prefix);
        while self.cache[idx].occupied {
            let e = &mut self.cache[idx];
            if e.vmid == vmid
                && e.asid == asid
                && e.level as u32 == level
                && e.iova_prefix == iova_prefix
                && e.pte == pte
            {
                e.table_pa = table_pa;
                return;
            }
            idx = (idx + 1) & (MAX_CACHE_SLOTS - 1);
        }
        // Keep the table at most 3/4 full so probe chains stay short and always terminate. The
        // simulated cache is meant to be unbounded; running out of model storage is reported as a
        // hazard so the test fails cleanly instead of silently dropping entries.
        if self.cache_count >= (MAX_CACHE_SLOTS / 4) * 3 {
            if !self.cache_overflowed {
                self.cache_overflowed = true;
                self.record_hazard_fmt(format_args!(
                    "Model capacity exceeded: more than {} cached descriptors (raise \
                     MAX_CACHE_SLOTS)",
                    (MAX_CACHE_SLOTS / 4) * 3
                ));
            }
            return;
        }
        if self.cache_count == 0 {
            self.cache_min_slot = idx;
            self.cache_max_slot = idx;
        } else {
            self.cache_min_slot = self.cache_min_slot.min(idx);
            self.cache_max_slot = self.cache_max_slot.max(idx);
        }
        self.cache[idx] = CacheEntry {
            occupied: true,
            level: level as u8,
            vmid,
            asid,
            iova_prefix,
            pte,
            table_pa,
        };
        self.cache_count += 1;
    }

    /// Removes the entry in slot `hole`, shifting later members of its probe chain back so that
    /// no chain is left with a gap.
    fn remove_cache_slot(&mut self, mut hole: usize) {
        let mask = MAX_CACHE_SLOTS - 1;
        self.cache[hole] = CacheEntry::default();
        self.cache_count -= 1;
        let mut probe = hole;
        loop {
            probe = (probe + 1) & mask;
            if !self.cache[probe].occupied {
                return;
            }
            let e = self.cache[probe];
            let home = Self::cache_hash(e.asid, e.level as u32, e.iova_prefix);
            // The entry at `probe` may stay only if its home slot lies cyclically in
            // `(hole, probe]`; otherwise its chain passes through `hole` and it must move back.
            let stays = if hole <= probe {
                hole < home && home <= probe
            } else {
                hole < home || home <= probe
            };
            if !stays {
                self.cache[hole] = e;
                self.cache[probe] = CacheEntry::default();
                hole = probe;
            }
        }
    }

    /// Removes every cached version for `(vmid, asid, level, iova_prefix)`.
    fn remove_cache_key(&mut self, vmid: u16, asid: u16, level: u32, iova_prefix: u64) {
        if self.cache_count == 0 {
            return;
        }
        let mut idx = Self::cache_hash(asid, level, iova_prefix);
        while self.cache[idx].occupied {
            let e = &self.cache[idx];
            if e.vmid == vmid
                && e.asid == asid
                && e.level as u32 == level
                && e.iova_prefix == iova_prefix
            {
                // Removal may shift another member of the chain into `idx`; examine it again.
                self.remove_cache_slot(idx);
            } else {
                idx = (idx + 1) & (MAX_CACHE_SLOTS - 1);
            }
        }
    }

    /// Removes every cached entry for which `pred` returns `true`.
    fn remove_cache_entries_where(&mut self, pred: impl Fn(&CacheEntry) -> bool) {
        if self.cache_count == 0 {
            return;
        }
        let mut idx = self.cache_min_slot;
        while idx <= self.cache_max_slot && self.cache_count != 0 {
            if self.cache[idx].occupied && pred(&self.cache[idx]) {
                // Removal may shift a later entry into `idx`; examine it again.
                self.remove_cache_slot(idx);
            } else {
                idx += 1;
            }
        }
    }
}

/// Abstract BTI entry in [`AbstractIommuSpec`].
#[derive(Clone, Copy, Default)]
pub(crate) struct SpecBti {
    /// Whether this BTI slot is currently occupied by an open harness handle.
    pub occupied: bool,
    /// Whether the final user-mode dispatcher handle to this BTI has been closed.
    pub dispatcher_closed: bool,
    /// Whether this BTI outlived its last user handle because it still held active PMTs (or, in
    /// `Passthru` mode, quarantined PMTs) and has not yet reached `on_end_of_life`.
    pub orphaned: bool,
    /// Whether this BTI is currently in `BtiMode::Fault`.
    pub in_fault: bool,
    /// Whether every stream of this BTI has been aborted because its device did something no
    /// correct device does (SMMUv3). Implies `in_fault`, and is cleared with it.
    pub streams_aborted: bool,
    /// Canonicalized `bti_id` in the backend's encoding.
    pub bti_id: u64,
    /// Stream ID value (`sid & !mask`).
    pub sid_val: u32,
    /// Stream ID don't-care mask.
    pub sid_mask: u32,
    /// NUL-padded BTI debug name buffer.
    pub name: [u8; ZX_MAX_NAME_LEN],
}

impl SpecBti {
    /// Returns `true` if `stream_id` matches this BTI's `(sid_val, sid_mask)`.
    #[inline]
    pub const fn matches_stream_id(&self, stream_id: u32) -> bool {
        ((stream_id ^ self.sid_val) & !self.sid_mask) == 0
    }
}

impl fmt::Debug for SpecBti {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpecBti")
            .field("occupied", &self.occupied)
            .field("dispatcher_closed", &self.dispatcher_closed)
            .field("orphaned", &self.orphaned)
            .field("in_fault", &self.in_fault)
            .field("bti_id", &self.bti_id)
            .finish_non_exhaustive()
    }
}

/// Abstract PMT entry in [`AbstractIommuSpec`].
#[derive(Clone, Copy)]
pub(crate) struct SpecPmt {
    /// Whether this PMT slot is currently occupied.
    pub occupied: bool,
    /// Index of the owning BTI in `AbstractIommuSpec::btis`.
    pub bti_idx: usize,
    /// Whether this PMT's IOVA mapping is currently active/pinned.
    pub pinned: bool,
    /// Whether this PMT was leaked (`on_zero_handles` while pinned) and is quarantined.
    pub quarantined: bool,
    /// Base IOVA allocated for this PMT mapping.
    pub iova_base: u64,
    /// Size in bytes of this PMT mapping.
    pub size: u64,
    /// `IOMMU_FLAG_PERM_*` permission mask for this PMT mapping.
    pub perms: u32,
    /// Whether the backing physical memory is a single contiguous physical range.
    pub is_contiguous: bool,
    /// Base physical address when `is_contiguous` is `true`.
    pub contig_base_pa: u64,
    /// Per-page physical addresses when `is_contiguous` is `false`.
    pub discontig_pas: [u64; MAX_DISCONTIG_PAGES],
    /// Number of valid entries in `discontig_pas`.
    pub discontig_count: usize,
}

impl fmt::Debug for SpecPmt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpecPmt")
            .field("occupied", &self.occupied)
            .field("bti_idx", &self.bti_idx)
            .field("pinned", &self.pinned)
            .field("quarantined", &self.quarantined)
            .field("iova_base", &self.iova_base)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl SpecPmt {
    /// Resets all fields of this [`SpecPmt`] in place without constructing a large temporary
    /// on the stack.
    pub fn clear(&mut self) {
        self.occupied = false;
        self.bti_idx = 0;
        self.pinned = false;
        self.quarantined = false;
        self.iova_base = 0;
        self.size = 0;
        self.perms = 0;
        self.is_contiguous = true;
        self.contig_base_pa = 0;
        self.discontig_pas.fill(0);
        self.discontig_count = 0;
    }
}

/// Reference IOMMU state-machine specification.
///
/// Tracks the abstract state of BTIs, active and quarantined PMTs, and `[iova, iova + size) ->
/// (pa, perms)` mappings to check against [`SimStage1TlbAndPwc`] after every transition.
pub struct AbstractIommuSpec {
    mode: ArmSmmuMode,
    enforced_aspace_size: u64,
    smmu_created: bool,
    /// Set when the driver reported something the reference specification cannot be true of any
    /// correct driver (see [`Self::check_new_mapping`]).
    violated: bool,
    btis: [SpecBti; MAX_MODEL_BTIS],
    pmts: [SpecPmt; MAX_MODEL_PMTS],
}

impl fmt::Debug for AbstractIommuSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbstractIommuSpec")
            .field("mode", &self.mode)
            .field("smmu_created", &self.smmu_created)
            .field("violated", &self.violated)
            .finish_non_exhaustive()
    }
}

impl AbstractIommuSpec {
    /// Initializes a zeroed [`AbstractIommuSpec`] in place at `ptr`.
    ///
    /// Takes a raw pointer `ptr: *mut Self` so callers can initialize this large struct
    /// directly inside heap `MaybeUninit<Self>` storage without materializing large temporary
    /// model structs (such as the ~1 MiB [`SimStage1TlbAndPwc`]) on host thread stacks.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid, writable, and properly aligned for `AbstractIommuSpec`.
    pub unsafe fn init_in_place(ptr: *mut Self) {
        // SAFETY: All fields of `AbstractIommuSpec` are valid when zero-initialized (`Disabled`
        // has discriminant `0`).
        unsafe {
            core::ptr::write_bytes(ptr.cast::<u8>(), 0, core::mem::size_of::<Self>());
            (&raw mut (*ptr).mode).write(ArmSmmuMode::Disabled);
            (&raw mut (*ptr).enforced_aspace_size).write(DEFAULT_TTBR0_ADDR_SPACE_SZ);
        }
    }

    /// Resets the reference specification to an uncreated state with `mode`.
    pub fn reset(&mut self, mode: ArmSmmuMode) {
        self.mode = mode;
        self.enforced_aspace_size = DEFAULT_TTBR0_ADDR_SPACE_SZ;
        self.smmu_created = false;
        self.violated = false;
        self.btis.fill(SpecBti::default());
        for pmt in &mut self.pmts {
            pmt.clear();
        }
    }

    /// Overrides the expected BTI address-space size in `Enforced` mode (`1 << max_iova_bits`).
    #[inline]
    pub fn set_enforced_aspace_size(&mut self, size: u64) {
        self.enforced_aspace_size = size;
    }

    /// Updates the expected operating mode.
    #[inline]
    pub fn set_mode(&mut self, mode: ArmSmmuMode) {
        self.mode = mode;
    }

    /// Returns the expected operating mode.
    #[inline]
    pub const fn mode(&self) -> ArmSmmuMode {
        self.mode
    }

    /// Marks the SMMU instance as created under `mode`.
    pub fn on_smmu_created(&mut self, mode: ArmSmmuMode) {
        self.mode = mode;
        self.smmu_created = true;
    }

    /// Marks the SMMU instance as destroyed.
    pub fn on_smmu_destroyed(&mut self) {
        self.smmu_created = false;
        self.btis.fill(SpecBti::default());
        for pmt in &mut self.pmts {
            pmt.clear();
        }
    }

    /// Records the creation of a BTI at `bti_idx` with canonical `bti_id` and backend-decoded
    /// `(sid_val, sid_mask)`.
    pub fn on_bti_created(&mut self, bti_idx: usize, bti_id: u64, sid_val: u32, sid_mask: u32) {
        let sid_val = sid_val & !sid_mask;
        self.btis[bti_idx] = SpecBti {
            occupied: true,
            dispatcher_closed: false,
            orphaned: false,
            in_fault: false,
            streams_aborted: false,
            bti_id,
            sid_val,
            sid_mask,
            name: [0u8; ZX_MAX_NAME_LEN],
        };
    }

    /// Returns `true` if `bti_idx` is still bound to its stream IDs in hardware (either its user
    /// handle is still open or it is orphaned awaiting end of life).
    #[inline]
    pub fn bti_is_bound_in_hw(&self, bti_idx: usize) -> bool {
        let bti = &self.btis[bti_idx];
        (bti.occupied && !bti.dispatcher_closed) || bti.orphaned
    }

    /// Returns `true` if `bti_idx` is completely unused by any open/orphaned BTI or PMT and may be
    /// reused for a newly created BTI.
    pub fn is_bti_slot_free(&self, bti_idx: usize) -> bool {
        !self.btis[bti_idx].occupied
            && !self.btis[bti_idx].orphaned
            && !self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx)
    }

    fn reap_dead_bti(&mut self, bti_idx: usize) {
        if self.btis[bti_idx].occupied || self.btis[bti_idx].orphaned {
            return;
        }
        let has_open_unquarantined =
            self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx && !p.quarantined);
        if !has_open_unquarantined {
            for pmt in &mut self.pmts {
                if pmt.occupied && pmt.bti_idx == bti_idx {
                    pmt.clear();
                }
            }
            self.btis[bti_idx] = SpecBti::default();
        }
    }

    /// Updates the expected BTI debug name for `bti_idx`.
    pub fn on_bti_set_name(&mut self, bti_idx: usize, name: &[u8]) {
        let slot = &mut self.btis[bti_idx];
        slot.name.fill(0);
        let copy_len =
            name.iter().position(|&b| b == 0).unwrap_or(name.len()).min(ZX_MAX_NAME_LEN - 1);
        slot.name[..copy_len].copy_from_slice(&name[..copy_len]);
    }

    /// Records `on_dispatcher_zero_handles` on `bti_idx`.
    pub fn on_bti_zero_handles(&mut self, bti_idx: usize) {
        let has_active = self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx && p.pinned);
        let has_quarantined =
            self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx && p.quarantined);
        self.btis[bti_idx].dispatcher_closed = true;
        self.btis[bti_idx].orphaned =
            if has_quarantined && self.mode != ArmSmmuMode::Enforced { true } else { has_active };
    }

    /// Records dropping the backend's BTI handle at `bti_idx`.
    pub fn on_bti_dropped(&mut self, bti_idx: usize) {
        self.btis[bti_idx].occupied = false;
        self.reap_dead_bti(bti_idx);
    }

    /// Sets the expected fault state for `bti_idx`.
    pub fn set_bti_fault(&mut self, bti_idx: usize, in_fault: bool) {
        if bti_idx < MAX_MODEL_BTIS {
            self.btis[bti_idx].in_fault = in_fault;
        }
    }

    /// Marks as faulted every active BTI whose stream the hardware currently routes to `context`.
    ///
    /// Used when the hardware model reports that a context fault interrupt was delivered: the
    /// driver's handler puts the owning BTI into its fault state.
    pub fn set_bti_fault_by_context<F>(&mut self, context: u32, context_for_stream: F)
    where
        F: Fn(u32) -> Option<u32>,
    {
        for idx in 0..MAX_MODEL_BTIS {
            if self.bti_is_bound_in_hw(idx)
                && context_for_stream(self.btis[idx].sid_val) == Some(context)
            {
                self.btis[idx].in_fault = true;
            }
        }
    }

    /// Sets the expected fault state for any active BTI matching `stream_id`.
    pub fn set_bti_fault_by_stream_id(&mut self, stream_id: u32, in_fault: bool) {
        for idx in 0..MAX_MODEL_BTIS {
            if self.bti_is_bound_in_hw(idx) && self.btis[idx].matches_stream_id(stream_id) {
                self.btis[idx].in_fault = in_fault;
            }
        }
    }

    /// Records that every stream of the BTI owning `stream_id` has been aborted, which also puts
    /// the BTI in fault mode.
    pub fn set_bti_streams_aborted_by_stream_id(&mut self, stream_id: u32) {
        for idx in 0..MAX_MODEL_BTIS {
            if self.bti_is_bound_in_hw(idx) && self.btis[idx].matches_stream_id(stream_id) {
                self.btis[idx].in_fault = true;
                self.btis[idx].streams_aborted = true;
            }
        }
    }

    /// Records `release_quarantine` on `bti_idx`.
    pub fn on_bti_release_quarantine(&mut self, bti_idx: usize) {
        self.btis[bti_idx].in_fault = false;
        self.btis[bti_idx].streams_aborted = false;
        for pmt in &mut self.pmts {
            if pmt.occupied && pmt.bti_idx == bti_idx && pmt.quarantined {
                pmt.clear();
            }
        }
    }

    /// Checks a device address range the driver has just handed out for a new pin.
    ///
    /// The specification learns each mapping's device address from the driver, so it cannot
    /// predict the address. It can still require that, when translating, the range lies inside
    /// the BTI's address space and does not overlap another live mapping of the same BTI.
    fn check_new_mapping(&mut self, pmt_idx: usize, bti_idx: usize, iova_base: u64, size: u64) {
        if self.mode != ArmSmmuMode::Enforced {
            // Without translation the device address is the physical address, and two pins of
            // the same memory legitimately coincide.
            return;
        }
        let end = iova_base.checked_add(size);
        if end.is_none_or(|end| end > self.expected_bti_aspace_size()) {
            dprintf!(
                INFO,
                "[AbstractIommuSpec VIOLATION] bti {} mapping [{:#x}, +{:#x}) lies outside the \
                 address space\n",
                bti_idx,
                iova_base,
                size
            );
            self.violated = true;
            return;
        }
        let end = iova_base + size;
        for (idx, other) in self.pmts.iter().enumerate() {
            if idx == pmt_idx || !other.occupied || !other.pinned || other.bti_idx != bti_idx {
                continue;
            }
            if iova_base < other.iova_base + other.size && other.iova_base < end {
                dprintf!(
                    INFO,
                    "[AbstractIommuSpec VIOLATION] bti {} mapping [{:#x}, +{:#x}) overlaps live \
                     mapping [{:#x}, +{:#x})\n",
                    bti_idx,
                    iova_base,
                    size,
                    other.iova_base,
                    other.size
                );
                self.violated = true;
            }
        }
    }

    /// Returns `true` if the driver has reported something no correct driver could.
    #[inline]
    pub const fn violated(&self) -> bool {
        self.violated
    }

    /// Records a successful contiguous pin on `bti_idx` into `pmt_idx`.
    pub fn on_pmt_mapped_contiguous(
        &mut self,
        pmt_idx: usize,
        bti_idx: usize,
        iova_base: u64,
        base_pa: u64,
        size: u64,
        perms: u32,
    ) {
        self.check_new_mapping(pmt_idx, bti_idx, iova_base, size);
        let pmt = &mut self.pmts[pmt_idx];
        pmt.occupied = true;
        pmt.bti_idx = bti_idx;
        pmt.pinned = true;
        pmt.quarantined = false;
        pmt.iova_base = iova_base;
        pmt.size = size;
        pmt.perms = perms;
        pmt.is_contiguous = true;
        pmt.contig_base_pa = base_pa;
        pmt.discontig_pas.fill(0);
        pmt.discontig_count = 0;
    }

    /// Records a successful discontiguous pin on `bti_idx` into `pmt_idx`.
    pub fn on_pmt_mapped_discontiguous(
        &mut self,
        pmt_idx: usize,
        bti_idx: usize,
        iova_base: u64,
        pinned_page_paddrs: &[u64],
        size: u64,
        perms: u32,
    ) {
        if pinned_page_paddrs.len() > MAX_DISCONTIG_PAGES
            || size < PAGE_SIZE
            || (pinned_page_paddrs.len() as u64).saturating_mul(PAGE_SIZE) < size
        {
            dprintf!(
                INFO,
                "[AbstractIommuSpec VIOLATION] invalid discontiguous mapping: pages={} (max {}), size={:#x}\n",
                pinned_page_paddrs.len(),
                MAX_DISCONTIG_PAGES,
                size
            );
            self.violated = true;
            return;
        }
        self.check_new_mapping(pmt_idx, bti_idx, iova_base, size);
        let pmt = &mut self.pmts[pmt_idx];
        pmt.occupied = true;
        pmt.bti_idx = bti_idx;
        pmt.pinned = true;
        pmt.quarantined = false;
        pmt.iova_base = iova_base;
        pmt.size = size;
        pmt.perms = perms;
        pmt.is_contiguous = false;
        pmt.contig_base_pa = 0;
        pmt.discontig_pas.fill(0);
        pmt.discontig_pas[..pinned_page_paddrs.len()].copy_from_slice(pinned_page_paddrs);
        pmt.discontig_count = pinned_page_paddrs.len();
    }

    /// Records `release_pinned_memory` on `pmt_idx`.
    pub fn on_pmt_unpinned(&mut self, pmt_idx: usize) {
        self.pmts[pmt_idx].pinned = false;
    }

    /// Records `on_dispatcher_zero_handles` on `pmt_idx`.
    ///
    /// When a PMT handle is closed while still pinned, the backend's `on_dispatcher_zero_handles`
    /// unmaps its IOVA region immediately, increments the BTI's quarantine count, and places the
    /// BTI into the fault state.
    pub fn on_pmt_zero_handles(&mut self, pmt_idx: usize) {
        let bti_idx = self.pmts[pmt_idx].bti_idx;
        if self.pmts[pmt_idx].pinned {
            self.pmts[pmt_idx].pinned = false;
            self.pmts[pmt_idx].quarantined = true;
            self.btis[bti_idx].in_fault = true;
        }
        if self.btis[bti_idx].orphaned {
            let has_active =
                self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx && p.pinned);
            let has_quarantined =
                self.pmts.iter().any(|p| p.occupied && p.bti_idx == bti_idx && p.quarantined);
            if !has_active && (!has_quarantined || self.mode == ArmSmmuMode::Enforced) {
                self.btis[bti_idx].orphaned = false;
            }
        }
    }

    /// Records dropping the test harness's PMT handle at `pmt_idx`.
    pub fn on_pmt_dropped(&mut self, pmt_idx: usize) {
        let bti_idx = self.pmts[pmt_idx].bti_idx;
        if !self.pmts[pmt_idx].quarantined {
            self.pmts[pmt_idx].clear();
        }
        self.reap_dead_bti(bti_idx);
    }

    /// Returns the expected `pmo_count` (active + quarantined PMTs) for `bti_idx`.
    pub fn expected_bti_pmo_count(&self, bti_idx: usize) -> u64 {
        let mut count = 0u64;
        for pmt in &self.pmts {
            if pmt.occupied && pmt.bti_idx == bti_idx && (pmt.pinned || pmt.quarantined) {
                count += 1;
            }
        }
        count
    }

    /// Returns the expected `quarantine_count` for `bti_idx`.
    pub fn expected_bti_quarantine_count(&self, bti_idx: usize) -> usize {
        let mut count = 0usize;
        for pmt in &self.pmts {
            if pmt.occupied && pmt.bti_idx == bti_idx && pmt.quarantined {
                count += 1;
            }
        }
        count
    }

    /// Returns the expected `minimum_contiguity` for any BTI under the current `mode`.
    pub const fn expected_bti_minimum_contiguity(&self) -> u64 {
        match self.mode {
            ArmSmmuMode::Enforced => u64::MAX,
            ArmSmmuMode::Passthru | ArmSmmuMode::Disabled => PAGE_SIZE,
        }
    }

    /// Returns the expected `aspace_size` for any BTI under the current `mode`.
    pub const fn expected_bti_aspace_size(&self) -> u64 {
        match self.mode {
            ArmSmmuMode::Enforced => self.enforced_aspace_size,
            ArmSmmuMode::Passthru | ArmSmmuMode::Disabled => u64::MAX,
        }
    }

    /// Returns a reference to the `SpecBti` at `bti_idx`.
    #[inline]
    pub(crate) const fn bti(&self, bti_idx: usize) -> &SpecBti {
        &self.btis[bti_idx]
    }

    /// Returns a reference to the `SpecPmt` at `pmt_idx`.
    #[inline]
    pub(crate) const fn pmt(&self, pmt_idx: usize) -> &SpecPmt {
        &self.pmts[pmt_idx]
    }

    /// Computes the reference specification's expected DMA translation outcome for
    /// `(stream_id, iova, access_perms)`.
    pub fn translate_dma(
        &self,
        stream_id: u32,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        if self.mode == ArmSmmuMode::Disabled {
            return DmaTranslationResult::ok(iova);
        }

        // Find the BTI owning `stream_id`. A BTI remains bound in hardware until its handle is
        // closed AND it is no longer orphaned by active (or, in Passthru mode, quarantined) PMTs.
        let mut matched_bti_idx = None;
        for (idx, bti) in self.btis.iter().enumerate() {
            if self.bti_is_bound_in_hw(idx) && bti.matches_stream_id(stream_id) {
                if matched_bti_idx.is_some() {
                    return DmaTranslationResult::fault(DmaFaultType::StreamMatchConflict);
                }
                matched_bti_idx = Some(idx);
            }
        }

        let Some(bti_idx) = matched_bti_idx else {
            return DmaTranslationResult::fault(DmaFaultType::UnmappedStream);
        };

        if self.mode == ArmSmmuMode::Passthru {
            if self.btis[bti_idx].in_fault {
                return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
            }
            return DmaTranslationResult::ok(iova);
        }

        // An aborted BTI's streams are disposed of like streams nobody owns.
        if self.btis[bti_idx].streams_aborted {
            return DmaTranslationResult::fault(DmaFaultType::UnmappedStream);
        }

        // Enforced Stage-1 translation mode:
        for pmt in &self.pmts {
            if !pmt.occupied || pmt.bti_idx != bti_idx || !pmt.pinned {
                continue;
            }
            if iova >= pmt.iova_base && iova < pmt.iova_base + pmt.size {
                let pte_perms = pmt.perms;
                // In VMSAv8-64 (`get_page_entry_perms`), Write permission implies Read permission.
                let has_read = (pte_perms & (IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE)) != 0;
                let has_write = (pte_perms & IOMMU_FLAG_PERM_WRITE) != 0;
                let has_exec = (pte_perms & IOMMU_FLAG_PERM_EXECUTE) != 0;

                if ((access_perms & IOMMU_FLAG_PERM_READ) != 0 && !has_read)
                    || ((access_perms & IOMMU_FLAG_PERM_WRITE) != 0 && !has_write)
                    || ((access_perms & IOMMU_FLAG_PERM_EXECUTE) != 0 && !has_exec)
                {
                    return DmaTranslationResult::fault(DmaFaultType::PermissionFault);
                }

                let rel_offset = iova - pmt.iova_base;
                let paddr = if pmt.is_contiguous {
                    pmt.contig_base_pa + rel_offset
                } else {
                    let page_idx = (rel_offset >> PAGE_SHIFT) as usize;
                    let Some(&page_pa) = pmt.discontig_pas[..pmt.discontig_count].get(page_idx)
                    else {
                        return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
                    };
                    page_pa | (iova & PAGE_MASK)
                };
                return DmaTranslationResult::ok(paddr);
            }
        }

        DmaTranslationResult::fault(DmaFaultType::TranslationFault)
    }

    /// Verifies that no two BTIs share a translation context.
    ///
    /// `context_for_stream` reports which context the hardware currently routes a stream ID to,
    /// if any. Each BTI owns its own context; two BTIs resolving to the same one means a device
    /// can reach another device's mappings.
    pub fn verify_distinct_contexts<F>(&self, context_for_stream: F) -> bool
    where
        F: Fn(u32) -> Option<u32>,
    {
        if !self.smmu_created || self.mode == ArmSmmuMode::Disabled {
            return true;
        }
        for (i, a) in self.btis.iter().enumerate() {
            if !self.bti_is_bound_in_hw(i) {
                continue;
            }
            let Some(ctx_a) = context_for_stream(a.sid_val) else {
                continue;
            };
            for (j, b) in self.btis.iter().enumerate().skip(i + 1) {
                if self.bti_is_bound_in_hw(j) && context_for_stream(b.sid_val) == Some(ctx_a) {
                    dprintf!(
                        INFO,
                        "[AbstractIommuSpec VIOLATION] BTIs {} (sid {:#x}) and {} (sid {:#x}) are \
                         both routed to context {}\n",
                        i,
                        a.sid_val,
                        j,
                        b.sid_val,
                        ctx_a
                    );
                    return false;
                }
            }
        }
        true
    }

    /// Verifies that every active PMT mapping in `AbstractIommuSpec` translates identically
    /// through `translate_fn` (which invokes the hardware model's `translate_dma`).
    pub fn verify_all_mappings<F>(&self, mut translate_fn: F) -> bool
    where
        F: FnMut(u32, u64, u32) -> DmaTranslationResult,
    {
        const ENTRIES_PER_TABLE: u64 = 512;
        // Distinct 8-byte-aligned in-page probe offsets so even/odd pages do not always test the
        // same low address bits.
        const EVEN_PAGE_PROBE_OFFSET: u64 = 0x40;
        const ODD_PAGE_PROBE_OFFSET: u64 = 0xfc8;
        // XOR mask applied to `iova` for per-permission probes so they hit a distinct
        // 8-byte-aligned offset within the same 4 KiB page as the primary `pmt.perms` check.
        const PERM_PROBE_OFFSET_XOR: u64 = 0x18;

        if self.violated {
            return false;
        }
        if !self.smmu_created || self.mode != ArmSmmuMode::Enforced {
            return true;
        }
        // Compares the hardware model with the specification for one access.
        let mut check = |stream_id: u32, iova: u64, perms: u32| -> bool {
            let expected = self.translate_dma(stream_id, iova, perms);
            let actual = translate_fn(stream_id, iova, perms);
            if actual != expected {
                dprintf!(
                    INFO,
                    "[AbstractIommuSpec MISMATCH] sid={:#x} iova={:#x} perms={:#x}: actual={:?} != \
                     expected={:?}\n",
                    stream_id,
                    iova,
                    perms,
                    actual,
                    expected
                );
            }
            actual == expected
        };

        for pmt in &self.pmts {
            if !pmt.occupied || !pmt.pinned {
                continue;
            }
            if pmt.size < PAGE_SIZE {
                return false;
            }
            let bti = &self.btis[pmt.bti_idx];
            let base_sid = bti.sid_val;
            let alt_sid = bti.sid_val | bti.sid_mask;
            let sids: &[u32] = if alt_sid != base_sid { &[base_sid, alt_sid] } else { &[base_sid] };
            let num_pages = pmt.size >> PAGE_SHIFT;
            // Check every page of a mapping of ordinary size. The per-page physical address of
            // a discontiguous mapping is exactly what a table-walk cursor bug gets wrong, and it
            // is in the middle of the mapping, not at its edges. Only very large mappings are
            // sampled (first and last pages, and around every table boundary). For masked BTIs
            // (`sid_mask != 0`), probe `sid_val | sid_mask` alongside `sid_val` so non-base
            // StreamIDs in the group are verified too.
            let exhaustive = num_pages <= VERIFY_EXHAUSTIVE_MAX_PAGES;
            for &stream_id in sids {
                for page_idx in 0..num_pages {
                    let iova_page = (pmt.iova_base >> PAGE_SHIFT) + page_idx;
                    let table_slot = iova_page & (ENTRIES_PER_TABLE - 1);
                    let near_table_edge = table_slot <= 1 || table_slot >= ENTRIES_PER_TABLE - 2;
                    if !(exhaustive || page_idx < 4 || page_idx + 4 >= num_pages || near_table_edge)
                    {
                        continue;
                    }
                    // Vary the offset within the page so that it is not always the same low bits.
                    let offset = if (page_idx & 1) == 0 {
                        EVEN_PAGE_PROBE_OFFSET
                    } else {
                        ODD_PAGE_PROBE_OFFSET
                    };
                    let iova = pmt.iova_base + page_idx * PAGE_SIZE + offset;
                    if !check(stream_id, iova, pmt.perms) {
                        return false;
                    }
                    // Each kind of access on its own, on every page checked. For a mapping which
                    // does not grant one of them, this is a probe which must be denied: asking for
                    // exactly what was granted, above, cannot show a page which grants too much.
                    for perm in
                        [IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, IOMMU_FLAG_PERM_EXECUTE]
                    {
                        if !check(stream_id, iova ^ PERM_PROBE_OFFSET_XOR, perm) {
                            return false;
                        }
                    }
                }

                // The pages just outside the mapping. The specification knows whether a
                // neighboring mapping covers them; if none does, the access must fault.
                if pmt.iova_base >= PAGE_SIZE
                    && !check(stream_id, pmt.iova_base - 8, IOMMU_FLAG_PERM_READ)
                {
                    return false;
                }
                if !check(stream_id, pmt.iova_base + pmt.size, IOMMU_FLAG_PERM_READ) {
                    return false;
                }
            }
        }
        true
    }
}

/// One stage 1 translation context as the hardware currently has it configured, reported by
/// [`SmmuUnderTest::stage1_roots`] in terms which do not depend on the SMMU architecture version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stage1Root {
    /// Backend-specific identifier of the context (see [`SmmuUnderTest::context_for_stream`]).
    pub context: u32,
    /// Whether translation is enabled for the context.
    pub enabled: bool,
    /// The ASID programmed alongside the root.
    pub asid: u16,
    /// Physical address of the root translation table, or `0` if none is installed.
    pub root_pa: u64,
}

/// What the driver under test has been told of its hardware's power, which decides what the
/// harness may expect of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwUse {
    /// The driver is using the hardware: transactions are disposed of as the reference
    /// specification says.
    On,
    /// The driver has prepared the hardware for power-off and nothing has happened to it since:
    /// every transaction is aborted.
    Prepared,
    /// The hardware has no power, or has been powered and not yet reinitialized. What a
    /// transaction does is not the driver's to decide.
    NotOurs,
}

/// Handle to a BTI slot managed by an [`SmmuUnderTest`] implementation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BtiHandle(pub usize);

/// Handle to a PMT slot managed by an [`SmmuUnderTest`] implementation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmtHandle(pub usize);

/// Trait abstracting an SMMU driver under test, together with the model of the hardware it runs
/// against, so that the designed and randomized transition sequences in `sequences` run
/// against either driver.
pub trait SmmuUnderTest {
    /// Returns a human-readable label for the driver under test.
    fn backend_name(&self) -> &'static str;

    /// Sets the `arm_smmu_mode` boot option and updates the abstract spec's mode.
    fn set_boot_option_mode(&mut self, mode_str: &str);

    /// Validates a NUL-terminated SMMU mode string via the backend under test.
    ///
    /// # Safety
    ///
    /// If non-null, `mode_str` must be a valid NUL-terminated C string.
    unsafe fn validate_mode_cstr(&mut self, mode_str: *const c_char) -> bool;

    /// Parses a NUL-terminated SMMU mode string for an optional `base_addr` via the backend under
    /// test.
    ///
    /// # Safety
    ///
    /// If non-null, `mode_str` must be a valid NUL-terminated C string.
    unsafe fn get_mode_cstr(
        &mut self,
        mode_str: *const c_char,
        base_addr: Option<u64>,
    ) -> Option<ArmSmmuMode>;

    /// Fetches the SMMU instance for this backend's MMIO base address, holding the fetched
    /// reference until [`Self::release_fetched_smmu`] is called.
    fn fetch_smmu(&mut self) -> Result<bool, Status>;

    /// Releases the SMMU reference acquired by [`Self::fetch_smmu`], and ends the binding to
    /// user mode which came with it, as closing the last handle to the IOMMU does.
    fn release_fetched_smmu(&mut self);

    /// Destroys the SMMU instance and unregisters it from the global list.
    fn destroy_smmu(&mut self);

    /// Creates a BTI for `bti_id`.
    fn create_bti(&mut self, bti_id: u64) -> Result<BtiHandle, Status>;

    /// Simulates closing the last user-mode handle to `bti` (`on_dispatcher_zero_handles` +
    /// dropping the handle).
    fn drop_bti(&mut self, bti: BtiHandle);

    /// Releases all quarantined PMTs on `bti`.
    fn bti_release_quarantine(&mut self, bti: BtiHandle);

    /// Returns `true` if `bti` is in the fault state.
    fn bti_in_fault_state(&mut self, bti: BtiHandle) -> bool;

    /// Returns the minimum contiguity in bytes for `bti`.
    fn bti_minimum_contiguity(&mut self, bti: BtiHandle) -> u64;

    /// Returns the address space size in bytes for `bti`.
    fn bti_aspace_size(&mut self, bti: BtiHandle) -> u64;

    /// Returns the total active + quarantined PMO count for `bti`.
    fn bti_pmo_count(&mut self, bti: BtiHandle) -> u64;

    /// Returns the quarantined PMT count for `bti`.
    fn bti_quarantine_count(&mut self, bti: BtiHandle) -> usize;

    /// Returns the 64-bit BTI ID of `bti`.
    fn bti_id(&mut self, bti: BtiHandle) -> u64;

    /// Returns `bti`'s NUL-padded debug name.
    fn bti_get_name(&mut self, bti: BtiHandle) -> [u8; ZX_MAX_NAME_LEN];

    /// Sets `bti`'s debug name from `name`.
    fn bti_set_name(&mut self, bti: BtiHandle, name: &[u8]);

    /// Pins and maps a contiguous VMO (`[pin_offset, pin_offset + pin_size)` within `total_pages`
    /// starting at `base_pa`) on `bti`.
    #[allow(clippy::too_many_arguments)]
    fn bti_map_contiguous(
        &mut self,
        bti: BtiHandle,
        base_pa: u64,
        total_pages: usize,
        pin_offset: u64,
        pin_size: u64,
        perms: u32,
        require_contiguous: bool,
    ) -> Result<PmtHandle, Status>;

    /// Pins and maps a discontiguous VMO (`[pin_offset, pin_offset + pin_size)` within
    /// `page_paddrs`) on `bti`.
    fn bti_map_discontiguous(
        &mut self,
        bti: BtiHandle,
        page_paddrs: &[u64],
        pin_offset: u64,
        pin_size: u64,
        perms: u32,
        require_contiguous: bool,
    ) -> Result<PmtHandle, Status>;

    /// Queries the mapped IOVA and contiguous byte count for `[offset, offset + size)` on `pmt`.
    fn pmt_query_address(
        &mut self,
        pmt: PmtHandle,
        offset: u64,
        size: usize,
    ) -> Result<QueryAddressResult, Status>;

    /// Unpins `pmt` (`release_pinned_memory`), leaving its handle open. This is the first half
    /// of `zx_pmt_unpin`, which unpins and only then drops the handle; other operations
    /// (including closing the BTI) can happen in between. Follow with [`Self::pmt_close`].
    fn pmt_unpin(&mut self, pmt: PmtHandle);

    /// Closes the last handle to `pmt` (`on_dispatcher_zero_handles`) and drops the reference. If
    /// the PMT was unpinned first this is the normal end of its life. If it is still pinned
    /// this is a leak, which quarantines it and puts its BTI into the fault state.
    fn pmt_close(&mut self, pmt: PmtHandle);

    /// Normal PMT lifecycle in one step: [`Self::pmt_unpin`] then [`Self::pmt_close`].
    fn pmt_unpin_and_drop(&mut self, pmt: PmtHandle) {
        self.pmt_unpin(pmt);
        self.pmt_close(pmt);
    }

    /// Leaked PMT lifecycle: [`Self::pmt_close`] without unpinning first, triggering BTI
    /// quarantine.
    fn pmt_leak_and_drop(&mut self, pmt: PmtHandle) {
        self.pmt_close(pmt);
    }

    /// Simulates one access by a device: translates `(stream_id, iova, perms)` and, if the access
    /// faults, records the fault in the hardware's fault reporting state and delivers the fault
    /// interrupt if the driver currently has it enabled and unmasked.
    ///
    /// Unlike the `inject_*` operations, the reported syndrome is whatever the hardware rules
    /// produce for this access, not values chosen by the test.
    fn device_access(&mut self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult;

    /// Sets the PMM page allocation limit for this backend.
    fn pmm_set_allocation_limit(&mut self, limit: u64);

    /// Clears the PMM page allocation limit for this backend.
    fn pmm_clear_allocation_limit(&mut self);

    /// Returns the number of physical pages currently allocated by this backend.
    fn pmm_allocated_page_count(&self) -> usize;

    /// Returns the total number of `clean_dcache_range` calls performed by this backend.
    fn cache_clean_count(&self) -> usize;

    /// Returns the total number of TLB invalidation operations performed by this backend.
    fn tlb_inval_count(&self) -> usize;

    /// Returns the total number of TLB sync operations initiated by this backend.
    fn tlb_sync_count(&self) -> usize;

    /// Returns `true` if the hardware model detected any coherency or ordering hazard.
    fn has_hazard(&self) -> bool;

    /// Returns the description of the first detected hazard, or `""` if none.
    fn hazard_reason(&self) -> std::string::String;

    /// Returns the number of hazards detected since the last reset or clear.
    fn hazard_count(&self) -> usize;

    /// Clears any recorded hazard state in the hardware model.
    fn clear_hazards(&mut self);

    /// Simulates a DMA translation for `(stream_id, iova, perms)` through the hardware model.
    fn translate_dma(&mut self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult;

    /// Computes the reference specification's expected DMA translation for `(stream_id, iova,
    /// perms)`.
    fn spec_translate_dma(&self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult;

    /// Returns the reference specification's expected `aspace_size` for a BTI in the current
    /// operating mode and power state.
    fn spec_expected_bti_aspace_size(&self) -> u64 {
        DEFAULT_TTBR0_ADDR_SPACE_SZ
    }

    /// Reads a 64-bit word from PoC DRAM at `pa`.
    fn read_poc_dram64(&self, pa: u64) -> Option<u64>;

    /// Verifies all hardware-model and abstract-spec invariants.
    fn verify_invariants(&mut self) -> bool;

    /// Resets the simulated hardware (in its default configuration), PMM state, interrupt table,
    /// and reference model, and selects operating mode `mode_str`.
    fn reset_default(&mut self, mode_str: &str);

    /// Creates and initializes the SMMU instance.
    fn create_smmu(&mut self) -> Result<(), Status>;

    /// Attempts to create a duplicate SMMU instance without replacing the active instance (used
    /// to verify `Status::ALREADY_BOUND`).
    fn try_create_duplicate_smmu(&mut self) -> Result<(), Status>;

    /// Returns an identifier for the stage 1 translation context the hardware currently routes
    /// `stream_id` to, if it routes it to one. The identifier is opaque to shared sequences; it
    /// is only meaningful to the same backend (for SMMUv2 it is a context bank index).
    fn context_for_stream(&self, stream_id: u32) -> Option<u32>;

    /// Makes the hardware report a translation fault for `stream_id`, with a syndrome chosen by
    /// the backend, and delivers the fault interrupt if the driver has it enabled and unmasked.
    /// Returns `true` if the driver's handler ran.
    ///
    /// Unlike [`Self::device_access`] this does not depend on what is mapped, so it also works
    /// when the stream is not being translated.
    fn inject_stream_fault(&mut self, stream_id: u32) -> bool;

    /// Makes the requests of `round` on threads of their own, concurrently, and returns what
    /// became of each, or `None` if what the driver did is not what the requests do in any
    /// order. See [`concurrent::run_round`].
    fn run_concurrent_round(
        &mut self,
        round: &concurrent::MtRound,
    ) -> Option<std::vec::Vec<std::vec::Vec<concurrent::MtOutcome>>>;

    /// Writes the hardware's current stage 1 translation contexts into `out` and returns how
    /// many there are.
    fn stage1_roots(&self, out: &mut [Stage1Root; MAX_SIM_CONTEXT_BANKS]) -> usize;
}
