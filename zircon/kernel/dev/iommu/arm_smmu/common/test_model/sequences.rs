// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Shared Stage-1 designed ("white-box") and randomized (`MiniStress`) transition sequences
//! generic over [`SmmuUnderTest`].
//!
//! This module depends only on `common/` and contains zero imports from `v2/`.

use debug::dprintf;
use zx_status::Status;

use super::{
    BtiHandle, DmaFaultType, DmaTranslationResult, MAX_DISCONTIG_PAGES, MAX_MODEL_PMTS, PmtHandle,
    SmmuUnderTest,
};
use crate::arm_smmu::common::constants::{
    ArmSmmuMode, BtiPageLeakReason, IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ,
    IOMMU_FLAG_PERM_WRITE, PAGE_SIZE, PAGE_SIZE_USIZE, ZX_MAX_NAME_LEN,
};
use crate::arm_smmu::common::env::SmmuEnv;
use crate::arm_smmu::common::host_env::{self, QuarantineWarning};
use crate::arm_smmu::common::translation_table::table_slice;
use crate::arm_smmu::common::vmsav8_64::write_pte;

macro_rules! seq_check {
    ($cond:expr) => {
        if !($cond) {
            dprintf!(
                INFO,
                "MODEL SEQUENCE FAILURE at {}:{}: {}\n",
                file!(),
                line!(),
                stringify!($cond)
            );
            return false;
        }
    };
}

macro_rules! seq_check_eq {
    ($left:expr, $right:expr) => {
        match (&($left), &($right)) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    dprintf!(
                        INFO,
                        "MODEL SEQUENCE FAILURE at {}:{}: {} ({:?}) != {} ({:?})\n",
                        file!(),
                        line!(),
                        stringify!($left),
                        left_val,
                        stringify!($right),
                        right_val
                    );
                    return false;
                }
            }
        }
    };
}

macro_rules! seq_try {
    ($expr:expr) => {
        match $expr {
            Ok(val) => val,
            Err(err) => {
                debug::dprintf!(
                    INFO,
                    "MODEL SEQUENCE FAILURE at {}:{}: {} returned Err({:?})\n",
                    file!(),
                    line!(),
                    stringify!($expr),
                    err
                );
                return false;
            }
        }
    };
}

pub(crate) use seq_check;
pub(crate) use seq_check_eq;
pub(crate) use seq_try;

/// Deterministic 64-bit SplitMix64 PRNG for `no_std` randomized model testing.
///
/// A fixed algorithm, so that a seed names the same sequence of steps everywhere and a failing
/// run can be replayed from its seed.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

// ============================================================================
// 2. Designed ("White-Box") Sequence: L3/L2 Boundary Straddling, Partial vs.
//    Cascading Table Reclamation, & Large Region TLBIASID Threshold
// ============================================================================

/// Exercises L3/L2 table boundary straddling across `[2 MiB, 4 MiB + 12 KiB)`, partial vs.
/// cascading table reclamation on unmap, and the `> 256` page whole-ASID `TLBIASID` invalidation
/// threshold.
pub fn run_designed_boundary_straddling_and_reclamation<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedBoundaryStraddlingAndReclamation\n", sut.backend_name());
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u32 = 0x0017;
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
    seq_check_eq!(sut.bti_minimum_contiguity(bti), u64::MAX);
    seq_check_eq!(sut.bti_aspace_size(bti), sut.spec_expected_bti_aspace_size());
    seq_check_eq!(sut.bti_id(bti), STREAM_ID as u64);

    // Verify BTI debug name getter/setter (initially empty matching `fbl::Name`).
    let mut name_buf = [0xffu8; ZX_MAX_NAME_LEN];
    sut.bti_get_name(bti, &mut name_buf);
    seq_check_eq!(name_buf[0], 0);
    sut.bti_set_name(bti, b"CustomBti23");
    sut.bti_get_name(bti, &mut name_buf);
    seq_check_eq!(&name_buf[..11], b"CustomBti23");
    seq_check_eq!(name_buf[11], 0);

    // DeviceAspace starts at 2 MiB (index 1 in L2).
    // Pin #1: 511 pages filling the rest of the first L3 table [2 MiB, 4 MiB - 4 KiB).
    const PIN1_PAGES: usize = 511;
    let pmt1 = seq_try!(sut.bti_map_contiguous(
        bti,
        0x4000_0000,
        PIN1_PAGES,
        0,
        (PIN1_PAGES as u64) * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        true,
    ));
    let q1 = seq_try!(sut.pmt_query_address(pmt1, 0, PIN1_PAGES * PAGE_SIZE_USIZE));
    seq_check_eq!(q1.device_vaddr, 0x20_0000);
    seq_check!(sut.verify_invariants());

    // Pin #2: 4 pages straddling the exact 4 MiB boundary between L2[1]'s L3 table and L2[2]'s L3
    // table ([4 MiB - 4 KiB, 4 MiB + 12 KiB)).
    let discontig_pages: [u64; 4] = [0x8000_1000, 0x8000_9000, 0x8002_3000, 0x8005_7000];
    let pmt2 = seq_try!(sut.bti_map_discontiguous(
        bti,
        &discontig_pages,
        0,
        4 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        false,
    ));
    let q2 = seq_try!(sut.pmt_query_address(pmt2, 0, 4 * PAGE_SIZE_USIZE));
    seq_check_eq!(q2.device_vaddr, 0x40_0000 - PAGE_SIZE);
    seq_check!(sut.verify_invariants());

    // Verify translations across the L3 -> L2 boundary against AbstractIommuSpec.
    for &probe_iova in
        &[0x20_0000u64, 0x3f_e000, 0x3f_f000, 0x40_0000, 0x40_1000, 0x40_2000, 0x40_3000]
    {
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, probe_iova, IOMMU_FLAG_PERM_READ),
            sut.spec_translate_dma(STREAM_ID, probe_iova, IOMMU_FLAG_PERM_READ)
        );
    }

    // Unpin #1: L2[1]'s L3 table STILL has 1 page mapped by pmt2 at 0x3f_f000, so L2[1] must NOT
    // be reclaimed yet!
    sut.pmt_unpin_and_drop(pmt1);
    seq_check!(sut.verify_invariants());

    seq_check_eq!(
        sut.translate_dma(STREAM_ID, 0x20_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::fault(DmaFaultType::TranslationFault)
    );
    seq_check_eq!(
        sut.translate_dma(STREAM_ID, 0x3f_f000, IOMMU_FLAG_PERM_READ),
        sut.spec_translate_dma(STREAM_ID, 0x3f_f000, IOMMU_FLAG_PERM_READ)
    );
    seq_check_eq!(
        sut.translate_dma(STREAM_ID, 0x40_0000, IOMMU_FLAG_PERM_READ),
        sut.spec_translate_dma(STREAM_ID, 0x40_0000, IOMMU_FLAG_PERM_READ)
    );

    // Unpin #2: Now BOTH L2[1]'s L3 table and L2[2]'s L3 table (and L2 + L1) become completely
    // empty and are reclaimed in a cascading `finish_level` walk!
    sut.pmt_unpin_and_drop(pmt2);
    seq_check!(sut.verify_invariants());

    for &probe_iova in &[0x3f_f000u64, 0x40_0000, 0x40_2000] {
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, probe_iova, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::TranslationFault)
        );
    }

    // Pin #3: Large mapping (> 256 pages, specifically 260 pages) to exercise the TLBIASID
    // whole-ASID invalidation path.
    const PIN3_PAGES: usize = 260;
    let pmt3 = seq_try!(sut.bti_map_contiguous(
        bti,
        0x9000_0000,
        PIN3_PAGES,
        0,
        (PIN3_PAGES as u64) * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        true,
    ));
    let q3 = seq_try!(sut.pmt_query_address(pmt3, 0, PIN3_PAGES * PAGE_SIZE_USIZE));
    seq_check_eq!(
        sut.translate_dma(
            STREAM_ID,
            q3.device_vaddr + ((PIN3_PAGES - 1) as u64) * PAGE_SIZE,
            IOMMU_FLAG_PERM_WRITE
        ),
        DmaTranslationResult::ok(0x9000_0000 + ((PIN3_PAGES - 1) as u64) * PAGE_SIZE)
    );
    seq_check!(sut.verify_invariants());

    sut.pmt_unpin_and_drop(pmt3);
    seq_check!(sut.verify_invariants());

    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// Designed ("White-Box") Sequence: One Unmap Which Reclaims More Tables Than The Cache Keeps
// ============================================================================

/// Maps and unmaps, in one pin each, ranges whose unmap reclaims more translation table pages
/// than an address space keeps cached.
///
/// An address space keeps a few reclaimed table pages (`DEFAULT_MAX_PAGE_CACHE_ENTRIES`) and
/// frees the rest. In a small unmap the pages freed are old ones, long since invalidated, so
/// freeing them before the TLB invalidation of that unmap would do no harm and go unnoticed.
/// Only when one unmap reclaims more tables than the cache holds do tables which the hardware
/// may still walk go straight back to the PMM, and that is where the order matters.
pub fn run_designed_large_unmap_reclaims_tables<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedLargeUnmapReclaimsTables\n", sut.backend_name());
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u16 = 0x0105;
    let Ok(bti) = sut.create_bti(STREAM_ID as u64) else {
        return false;
    };
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    // A small pin which stays, so that the tables above the leaf level are never reclaimed and
    // the large unmaps below reclaim leaf tables only.
    let Ok(keep) = sut.bti_map_contiguous(bti, 0x9000_0000, 1, 0, PAGE_SIZE, rw, false) else {
        return false;
    };
    // Six and then nine leaf tables' worth, each more than the cache keeps. Twice over, so that
    // the second round starts with a full cache.
    for round in 0..2u64 {
        for (tables, base_pa) in [(6usize, 0x1_0000_0000u64), (9, 0x2_0000_0000)] {
            let pages = tables * 512;
            let Ok(pmt) = sut.bti_map_contiguous(
                bti,
                base_pa + round * 0x1000_0000,
                pages,
                0,
                (pages as u64) * PAGE_SIZE,
                rw,
                false,
            ) else {
                return false;
            };
            seq_check!(sut.verify_invariants());
            let pages_mapped = sut.pmm_allocated_page_count();
            sut.pmt_unpin_and_drop(pmt);
            seq_check!(sut.verify_invariants());
            // More than the cache keeps went back to the PMM in that one unmap.
            seq_check!(sut.pmm_allocated_page_count() + 2 <= pages_mapped);
        }
    }
    sut.pmt_unpin_and_drop(keep);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 3. Designed ("White-Box") Sequence: Permission Encoding & Enforcement (R/W/X)
// ============================================================================

/// Exercises invalid permission rejection and `READ`, `WRITE`, and `EXECUTE` permission encoding
/// and enforcement on Stage-1 leaf PTEs.
pub fn run_designed_permissions_enforcement<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedPermissionsEnforcement\n", sut.backend_name());
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u32 = 0x002a;
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));

    // Invalid permission flags (0 or unknown bit) must fail with ZX_ERR_INVALID_ARGS.
    seq_check_eq!(
        sut.bti_map_contiguous(bti, 0x5000_0000, 1, 0, PAGE_SIZE, 0, false),
        Err(Status::INVALID_ARGS)
    );
    seq_check_eq!(
        sut.bti_map_contiguous(bti, 0x5000_0000, 1, 0, PAGE_SIZE, 0x80, false),
        Err(Status::INVALID_ARGS)
    );

    let pmt_ro = seq_try!(sut.bti_map_contiguous(
        bti,
        0x5000_0000,
        1,
        0,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        false
    ));
    let q_ro = seq_try!(sut.pmt_query_address(pmt_ro, 0, PAGE_SIZE_USIZE));

    let pmt_rw = seq_try!(sut.bti_map_contiguous(
        bti,
        0x5001_0000,
        1,
        0,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        false,
    ));
    let q_rw = seq_try!(sut.pmt_query_address(pmt_rw, 0, PAGE_SIZE_USIZE));

    let pmt_rx = seq_try!(sut.bti_map_contiguous(
        bti,
        0x5002_0000,
        1,
        0,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_EXECUTE,
        false,
    ));
    let q_rx = seq_try!(sut.pmt_query_address(pmt_rx, 0, PAGE_SIZE_USIZE));

    seq_check!(sut.verify_invariants());

    for &iova in &[q_ro.device_vaddr, q_rw.device_vaddr, q_rx.device_vaddr] {
        for &perm in &[
            IOMMU_FLAG_PERM_READ,
            IOMMU_FLAG_PERM_WRITE,
            IOMMU_FLAG_PERM_EXECUTE,
            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        ] {
            seq_check_eq!(
                sut.translate_dma(STREAM_ID, iova + 0x120, perm),
                sut.spec_translate_dma(STREAM_ID, iova + 0x120, perm)
            );
        }
    }

    sut.pmt_unpin_and_drop(pmt_ro);
    sut.pmt_unpin_and_drop(pmt_rw);
    sut.pmt_unpin_and_drop(pmt_rx);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 4. Designed ("White-Box") Sequence: Deterministic PMM OOM Rollback Mid-Map
//    Without Disturbing Pre-Existing Adjacent Mappings
// ============================================================================

/// Exercises deterministic PMM OOM failure injection at progressively deeper L3 table allocations
/// during a 1538-page map, verifying clean rollback without disturbing adjacent mappings.
pub fn run_designed_oom_rollback_mid_map<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedOomRollbackMidMap\n", sut.backend_name());
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u32 = 0x0033;
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));

    // Establish a baseline mapping of 511 pages at [2 MiB, 4 MiB - 4 KiB) to fill L2[1][0..510],
    // leaving 1 free slot at L2[1][511] and 1 page cached in PageCache.
    let pmt_base = seq_try!(sut.bti_map_contiguous(
        bti,
        0x6000_0000,
        511,
        0,
        511 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        true,
    ));
    let q_base = seq_try!(sut.pmt_query_address(pmt_base, 0, 511 * PAGE_SIZE_USIZE));
    seq_check!(sut.verify_invariants());

    // Now attempt a 1538-page mapping (1 page in L2[1][511] + 512 in L2[2] + 512 in L2[3] + 512
    // in L2[4] + 1 in L2[5][0], requiring 3 new L3 tables), injecting OOM at progressively deeper
    // table allocations (accounting for the 1 page cached in `DeviceAspace::PageCache` after the
    // second iteration's rollback).
    const BIG_PAGES: usize = 1538;
    for &alloc_limit in &[0u64, 1, 1] {
        sut.pmm_set_allocation_limit(alloc_limit);
        let fail_res = sut.bti_map_contiguous(
            bti,
            0x7000_0000,
            BIG_PAGES,
            0,
            (BIG_PAGES as u64) * PAGE_SIZE,
            IOMMU_FLAG_PERM_READ,
            true,
        );
        sut.pmm_clear_allocation_limit();
        seq_check_eq!(fail_res, Err(Status::NO_MEMORY));
        seq_check!(sut.verify_invariants());

        // Pre-existing mapping must remain 100% intact, and the rolled-back region must fault
        // cleanly with no stale TLB entries.
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, q_base.device_vaddr, IOMMU_FLAG_PERM_READ),
            sut.spec_translate_dma(STREAM_ID, q_base.device_vaddr, IOMMU_FLAG_PERM_READ)
        );
        seq_check_eq!(
            sut.translate_dma(
                STREAM_ID,
                q_base.device_vaddr + 510 * PAGE_SIZE,
                IOMMU_FLAG_PERM_WRITE
            ),
            sut.spec_translate_dma(
                STREAM_ID,
                q_base.device_vaddr + 510 * PAGE_SIZE,
                IOMMU_FLAG_PERM_WRITE
            )
        );
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, 0x40_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::TranslationFault)
        );
    }

    // With the allocation limit cleared, the 1538-page mapping now succeeds!
    let pmt_big = seq_try!(sut.bti_map_contiguous(
        bti,
        0x7000_0000,
        BIG_PAGES,
        0,
        (BIG_PAGES as u64) * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        true,
    ));
    let q_big = seq_try!(sut.pmt_query_address(pmt_big, 0, BIG_PAGES * PAGE_SIZE_USIZE));
    seq_check_eq!(
        sut.translate_dma(
            STREAM_ID,
            q_big.device_vaddr + ((BIG_PAGES - 1) as u64) * PAGE_SIZE,
            IOMMU_FLAG_PERM_READ
        ),
        DmaTranslationResult::ok(0x7000_0000 + ((BIG_PAGES - 1) as u64) * PAGE_SIZE)
    );
    seq_check!(sut.verify_invariants());

    sut.pmt_unpin_and_drop(pmt_big);
    sut.pmt_unpin_and_drop(pmt_base);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Exercises PMM allocation failure (`Status::NO_MEMORY`) during `create_bti` in `Enforced` mode,
/// verifying that stream and context resources are returned cleanly without disturbing active BTIs.
pub fn run_designed_oom_in_create_bti<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedOomInCreateBti\n", sut.backend_name());
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u32 = 0x0034;
    const OTHER_STREAM_ID: u32 = 0x0035;

    // 1. Failing the very first `create_bti` on a fresh SMMU returns `NO_MEMORY`, allocates no
    //    pages, leaves the stream unrouted, and returns its stream/context resources for reuse.
    let pages_at_init = sut.pmm_allocated_page_count();
    sut.pmm_set_allocation_limit(0);
    seq_check_eq!(sut.create_bti(STREAM_ID as u64), Err(Status::NO_MEMORY));
    sut.pmm_clear_allocation_limit();
    seq_check_eq!(sut.pmm_allocated_page_count(), pages_at_init);
    seq_check_eq!(sut.context_for_stream(STREAM_ID), None);
    seq_check!(sut.verify_invariants());

    // After clearing the limit, `create_bti(STREAM_ID)` succeeds (not `ALREADY_EXISTS` or
    // `NO_RESOURCES`). Dropping it leaves any persistent per-stream-range table page in place
    // while returning the stage-1 context slot to the free pool.
    let bti_first = seq_try!(sut.create_bti(STREAM_ID as u64));
    let first_ctx = sut.context_for_stream(STREAM_ID);
    seq_check!(first_ctx.is_some());
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti_first);
    seq_check_eq!(sut.context_for_stream(STREAM_ID), None);
    seq_check!(sut.verify_invariants());

    // 2. Failing `create_bti(STREAM_ID)` again with `limit == 0` now fails specifically inside
    //    `DeviceAspace::create` (since any stream-table leaf for `STREAM_ID` is already
    //    allocated), exercising context rollback and resource return.
    let pages_after_drop = sut.pmm_allocated_page_count();
    sut.pmm_set_allocation_limit(0);
    seq_check_eq!(sut.create_bti(STREAM_ID as u64), Err(Status::NO_MEMORY));
    sut.pmm_clear_allocation_limit();
    seq_check_eq!(sut.pmm_allocated_page_count(), pages_after_drop);
    seq_check_eq!(sut.context_for_stream(STREAM_ID), None);
    seq_check!(sut.verify_invariants());

    // Recreating `STREAM_ID` succeeds, reclaims the same lowest-numbered context slot, and maps
    // and translates DMA normally.
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
    seq_check_eq!(sut.context_for_stream(STREAM_ID), first_ctx);
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x6000_0000, 1, 0, PAGE_SIZE, rw, true));
    let q = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));
    seq_check!(sut.verify_invariants());

    // 3. Failing `create_bti` on a second stream while `bti` is active leaves `bti`'s existing
    //    mapping intact and leaves `OTHER_STREAM_ID` available for a subsequent `create_bti`.
    sut.pmm_set_allocation_limit(0);
    seq_check_eq!(sut.create_bti(OTHER_STREAM_ID as u64), Err(Status::NO_MEMORY));
    sut.pmm_clear_allocation_limit();
    seq_check_eq!(sut.context_for_stream(OTHER_STREAM_ID), None);
    seq_check_eq!(
        sut.translate_dma(STREAM_ID, q.device_vaddr, rw),
        sut.spec_translate_dma(STREAM_ID, q.device_vaddr, rw)
    );
    seq_check!(sut.verify_invariants());

    let other_bti = seq_try!(sut.create_bti(OTHER_STREAM_ID as u64));
    let other_ctx = sut.context_for_stream(OTHER_STREAM_ID);
    seq_check!(other_ctx.is_some());
    seq_check!(other_ctx != first_ctx);
    seq_check!(sut.verify_invariants());

    sut.drop_bti(other_bti);
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 5. Designed ("White-Box") Sequence: Full BTI/PMT Lifecycle, Quarantine,
//    Orphaned BTI, & ReleaseQuarantine in Both Enforced and Passthru Modes
// ============================================================================

/// Exercises PMT leak/quarantine, `ReleaseQuarantine`, and orphaned BTI lifecycle in both
/// `Enforced` and `Passthru` modes.
pub fn run_designed_bti_lifecycle_and_quarantine<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedBtiLifecycleAndQuarantine\n", sut.backend_name());

    // --- Part A: Enforced Mode ---
    {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));

        const STREAM_ID: u32 = 0x0044;
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));

        // Case A1: Leak `pmt1` while `pmt2` remains active -> BTI enters `BtiMode::Fault`,
        // `pmt1`'s IOVA is unmapped, `pmt2` remains mapped, and new `bti_map_*` calls fail with
        // `ZX_ERR_BAD_STATE` until `bti_release_quarantine` is called.
        let pmt1 = seq_try!(sut.bti_map_contiguous(
            bti,
            0xa000_0000,
            2,
            0,
            2 * PAGE_SIZE,
            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
            true,
        ));
        let q1 = seq_try!(sut.pmt_query_address(pmt1, 0, 2 * PAGE_SIZE_USIZE));

        let pmt2 = seq_try!(sut.bti_map_contiguous(
            bti,
            0xb000_0000,
            2,
            0,
            2 * PAGE_SIZE,
            IOMMU_FLAG_PERM_READ,
            true,
        ));
        let q2 = seq_try!(sut.pmt_query_address(pmt2, 0, 2 * PAGE_SIZE_USIZE));

        // Leak pmt1 (close handle without ReleasePinnedMemory).
        sut.pmt_leak_and_drop(pmt1);
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check_eq!(sut.bti_quarantine_count(bti), 1);
        seq_check_eq!(sut.bti_pmo_count(bti), 2);
        seq_check!(sut.verify_invariants());

        // PMT1 is unmapped, PMT2 is still mapped.
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, q1.device_vaddr, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::TranslationFault)
        );
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, q2.device_vaddr, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xb000_0000)
        );

        // Pinning while in fault state must fail with ZX_ERR_BAD_STATE.
        seq_check_eq!(
            sut.bti_map_contiguous(
                bti,
                0xa000_0000,
                2,
                0,
                2 * PAGE_SIZE,
                IOMMU_FLAG_PERM_READ,
                false
            ),
            Err(Status::BAD_STATE)
        );

        // `bti_release_quarantine` restores BTI to `BtiMode::Translation` mode.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check_eq!(sut.bti_quarantine_count(bti), 0);
        seq_check_eq!(sut.bti_pmo_count(bti), 1);
        seq_check!(sut.verify_invariants());

        // Case A2: Drop BTI while PMT2 is still active -> BTI becomes orphaned,
        // CreateBti(STREAM_ID) fails with ZX_ERR_ALREADY_EXISTS while PMT2 is active, and
        // succeeds once PMT2 is unpinned!
        sut.drop_bti(bti);
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, q2.device_vaddr, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xb000_0000)
        );
        seq_check_eq!(sut.create_bti(STREAM_ID as u64), Err(Status::ALREADY_EXISTS));

        sut.pmt_unpin_and_drop(pmt2);
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, q2.device_vaddr, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );

        // Re-creating BTI with the same STREAM_ID now succeeds!
        let bti_recreated = seq_try!(sut.create_bti(STREAM_ID as u64));
        sut.drop_bti(bti_recreated);

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // --- Part B: Passthru Mode ---
    {
        sut.reset_default("passthru");
        seq_check_eq!(sut.create_smmu(), Ok(()));

        const STREAM_ID: u32 = 0x0055;
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
        seq_check_eq!(sut.bti_minimum_contiguity(bti), PAGE_SIZE);

        // In Passthru mode, requiring a contiguous mapping on a discontiguous VMO must fail, while
        // non-contiguous or physically contiguous requests succeed.
        let discontig: [u64; 2] = [0xc000_0000, 0xc000_5000];
        seq_check!(
            sut.bti_map_discontiguous(
                bti,
                &discontig,
                0,
                2 * PAGE_SIZE,
                IOMMU_FLAG_PERM_READ,
                true
            )
            .is_err()
        );

        let pmt = seq_try!(sut.bti_map_discontiguous(
            bti,
            &discontig,
            0,
            2 * PAGE_SIZE,
            IOMMU_FLAG_PERM_READ,
            false,
        ));

        let q_page0 = seq_try!(sut.pmt_query_address(pmt, 0, 2 * PAGE_SIZE_USIZE));
        seq_check_eq!(q_page0.device_vaddr, 0xc000_0000);
        seq_check_eq!(q_page0.size, PAGE_SIZE_USIZE);

        let q_page1 = seq_try!(sut.pmt_query_address(pmt, PAGE_SIZE, PAGE_SIZE_USIZE));
        seq_check_eq!(q_page1.device_vaddr, 0xc000_5000);

        // In Passthru mode, any address bypasses Stage-1 translation while BTI is in Bypass.
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, 0xc000_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xc000_0000)
        );

        // Leak PMT in Passthru mode -> Context Bank switches to BtiMode::Fault (SCTLR.M=1,
        // EPD0=1, EPD1=1), blocking ALL DMA from STREAM_ID!
        sut.pmt_leak_and_drop(pmt);
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, 0xc000_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::TranslationFault)
        );
        seq_check!(sut.verify_invariants());

        // ReleaseQuarantine in Passthru mode restores Context Bank to Bypass!
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, 0xc000_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xc000_0000)
        );
        seq_check!(sut.verify_invariants());

        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    true
}

// ============================================================================
// 7b. Designed ("White-Box") Sequence: The Two Halves of a PMT Unpin
// ============================================================================

/// Exercises what can happen between the two halves of `zx_pmt_unpin`, which unpins a PMT and
/// only afterwards drops its handle: other pins, and the BTI's own last handle going away.
pub fn run_designed_split_pmt_lifecycle<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedSplitPmtLifecycle\n", sut.backend_name());

    for mode_str in ["enforced", "passthru"] {
        let enforced = mode_str == "enforced";
        sut.reset_default(mode_str);
        seq_check_eq!(sut.create_smmu(), Ok(()));

        const STREAM_ID: u32 = 0x0071;
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
        let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

        // Case 1: unpin, do other work, then close.
        let pmt1 =
            seq_try!(sut.bti_map_contiguous(bti, 0xa000_0000, 2, 0, 2 * PAGE_SIZE, perms, true));
        let q1 = seq_try!(sut.pmt_query_address(pmt1, 0, 2 * PAGE_SIZE_USIZE));
        seq_check_eq!(sut.bti_pmo_count(bti), 1);
        sut.pmt_unpin(pmt1);
        // Unpinning alone removes the mapping and the PMT from the BTI's count.
        seq_check_eq!(sut.bti_pmo_count(bti), 0);
        seq_check!(!sut.bti_in_fault_state(bti));
        if enforced {
            seq_check_eq!(
                sut.translate_dma(STREAM_ID, q1.device_vaddr, IOMMU_FLAG_PERM_READ),
                DmaTranslationResult::fault(DmaFaultType::TranslationFault)
            );
        }
        seq_check!(sut.verify_invariants());

        // A new pin while the old PMT's handle is still open (it may reuse the address).
        let pmt2 =
            seq_try!(sut.bti_map_contiguous(bti, 0xb000_0000, 2, 0, 2 * PAGE_SIZE, perms, true));
        seq_check!(sut.verify_invariants());

        // Closing an unpinned PMT is not a leak.
        sut.pmt_close(pmt1);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check_eq!(sut.bti_quarantine_count(bti), 0);
        seq_check_eq!(sut.bti_pmo_count(bti), 1);
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt2);

        // Case 2: unpin, close the BTI's last handle, then close the PMT. With no pinned or
        // quarantined PMT the BTI is not orphaned and reaches the end of its life at once; the
        // PMT's close arrives afterwards and must be harmless.
        let pmt3 = seq_try!(sut.bti_map_contiguous(bti, 0xc000_0000, 1, 0, PAGE_SIZE, perms, true));
        sut.pmt_unpin(pmt3);
        sut.drop_bti(bti);
        seq_check_eq!(
            sut.translate_dma(STREAM_ID, 0xc000_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );
        seq_check!(sut.verify_invariants());
        sut.pmt_close(pmt3);
        seq_check!(sut.verify_invariants());

        // The stream is free again.
        let bti_again = seq_try!(sut.create_bti(STREAM_ID as u64));
        sut.drop_bti(bti_again);

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

// ============================================================================
// 8. Randomized State-Machine Sequence (MiniStress)
// ============================================================================

#[derive(Clone, Copy, Default)]
struct ActivePmtSlot {
    occupied: bool,
    handle: PmtHandle,
    base_iova: u64,
    num_pages: usize,
}

#[derive(Clone, Copy, Default)]
struct ActiveBtiSlot {
    occupied: bool,
    /// A stream ID the BTI matches (its ID with the masked bits cleared).
    sid: u32,
    /// The BTI's stream ID mask: bits which are ignored when matching.
    mask: u32,
    /// A PMT of this BTI which has been unpinned but whose handle is still open.
    ///
    /// At most one per BTI in this randomized sequence.
    unpinned_open: Option<PmtHandle>,
    handle: BtiHandle,
    /// Fixed-storage PMT table for this `no_std` randomized generator (paired with the `< 12`
    /// per-BTI cap in `run_randomized_mini_stress`).
    pmts: [ActivePmtSlot; 16],
}

impl ActiveBtiSlot {
    fn pmt_count(&self) -> usize {
        self.pmts.iter().filter(|p| p.occupied).count()
    }

    fn push_pmt(&mut self, handle: PmtHandle, base_iova: u64, num_pages: usize) -> bool {
        for slot in &mut self.pmts {
            if !slot.occupied {
                *slot = ActivePmtSlot { occupied: true, handle, base_iova, num_pages };
                return true;
            }
        }
        false
    }

    fn take_nth_pmt(&mut self, mut n: usize) -> Option<ActivePmtSlot> {
        for slot in &mut self.pmts {
            if slot.occupied {
                if n == 0 {
                    let taken = *slot;
                    *slot = ActivePmtSlot::default();
                    return Some(taken);
                }
                n -= 1;
            }
        }
        None
    }
}

fn nth_active_bti(btis: &[ActiveBtiSlot], n: usize) -> usize {
    btis.iter()
        .enumerate()
        .filter(|(_, b)| b.occupied)
        .nth(n)
        .map(|(i, _)| i)
        .expect("n < active_bti_count")
}

/// Exercises the ways a BTI can lose its last handle while it still has PMTs, and what is
/// logged about leaked memory as it does.
///
/// A BTI whose last handle is closed while it has pinned PMTs is "orphaned": it lives on until
/// its PMTs are gone. In Passthru mode a quarantined PMT also keeps it alive, for good, since
/// nobody can release the quarantine any more. In Enforced mode a quarantined PMT does not.
pub fn run_designed_orphan_and_quarantine_end_of_life<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedOrphanAndQuarantineEndOfLife\n", sut.backend_name());
    const STREAM_ID: u32 = 0x0061;
    let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let warning = |stream: u32, name: &[u8], reason: BtiPageLeakReason, pages: u64, pmts: usize| {
        let mut bti_name = [0u8; ZX_MAX_NAME_LEN];
        bti_name[..name.len()].copy_from_slice(name);
        QuarantineWarning { bti_id: stream as u64, bti_name, reason, pages, pmts }
    };

    for mode in ["enforced", "passthru"] {
        let enforced = mode == "enforced";
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let _ = host_env::take_quarantine_warnings();

        // Case 1: the BTI is closed while a PMT is still pinned, and the PMT is unpinned
        // afterwards. Nothing was leaked, so nothing is logged, and the stream is free again
        // once the PMT is gone.
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
        sut.bti_set_name(bti, b"OrphanCase1");
        let pmt =
            seq_try!(sut.bti_map_contiguous(bti, 0x6000_0000, 2, 0, 2 * PAGE_SIZE, perms, true));
        sut.drop_bti(bti);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        seq_check_eq!(sut.create_bti(STREAM_ID as u64), Err(Status::ALREADY_EXISTS));
        sut.pmt_unpin_and_drop(pmt);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        seq_check!(sut.verify_invariants());

        // Case 2: a PMT is leaked, and then the BTI is closed with the quarantine never
        // released. The leak is logged when it happens and again when the BTI goes. In
        // Enforced mode the BTI then ends its life, although it still counts a quarantined
        // PMT; in Passthru mode it stays, faulted, and keeps its stream.
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
        sut.bti_set_name(bti, b"OrphanCase2");
        let pmt =
            seq_try!(sut.bti_map_contiguous(bti, 0x6000_0000, 2, 0, 2 * PAGE_SIZE, perms, true));
        sut.pmt_leak_and_drop(pmt);
        seq_check_eq!(
            host_env::take_quarantine_warnings().as_slice(),
            &[warning(STREAM_ID, b"OrphanCase2", BtiPageLeakReason::PmtQuarantined, 2, 1)]
        );
        seq_check!(sut.bti_in_fault_state(bti));
        sut.drop_bti(bti);
        seq_check_eq!(
            host_env::take_quarantine_warnings().as_slice(),
            &[warning(
                STREAM_ID,
                b"OrphanCase2",
                BtiPageLeakReason::BtiOrphanedWithQuarantinedPmts,
                2,
                1
            )]
        );
        seq_check!(!sut.translate_dma(STREAM_ID, 0x6000_0000, IOMMU_FLAG_PERM_READ).is_ok());
        seq_check!(sut.verify_invariants());
        if enforced {
            seq_check_eq!(
                sut.translate_dma(STREAM_ID, 0x6000_0000, IOMMU_FLAG_PERM_READ),
                DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
            );
        } else {
            // Nothing more can be done with this stream. Use another from here on.
            seq_check_eq!(sut.create_bti(STREAM_ID as u64), Err(Status::ALREADY_EXISTS));
        }
        let stream = if enforced { STREAM_ID } else { STREAM_ID + 1 };

        // Case 3a: an orphaned BTI has one PMT leaked and then another properly unpinned. The
        // PMT leaked earlier still counts when the last one goes: in Passthru mode the BTI
        // must stay, because the device's access cannot be restored piecemeal.
        let bti = seq_try!(sut.create_bti(stream as u64));
        sut.bti_set_name(bti, b"OrphanCase3a");
        let (Ok(pmt_a), Ok(pmt_b)) = (
            sut.bti_map_contiguous(bti, 0x6100_0000, 1, 0, PAGE_SIZE, perms, true),
            sut.bti_map_contiguous(bti, 0x6200_0000, 1, 0, PAGE_SIZE, perms, true),
        ) else {
            return false;
        };
        sut.drop_bti(bti);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        sut.pmt_leak_and_drop(pmt_a);
        seq_check_eq!(
            host_env::take_quarantine_warnings().as_slice(),
            &[warning(
                stream,
                b"OrphanCase3a",
                BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned,
                1,
                1
            )]
        );
        seq_check_eq!(sut.create_bti(stream as u64), Err(Status::ALREADY_EXISTS));
        sut.pmt_unpin_and_drop(pmt_b);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        seq_check!(!sut.translate_dma(stream, 0x6100_0000, IOMMU_FLAG_PERM_READ).is_ok());
        seq_check!(sut.verify_invariants());
        if enforced {
            seq_check_eq!(
                sut.translate_dma(stream, 0x6100_0000, IOMMU_FLAG_PERM_READ),
                DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
            );
            // The stream is free again.
            let bti_again = seq_try!(sut.create_bti(stream as u64));
            sut.drop_bti(bti_again);
        } else {
            seq_check_eq!(sut.create_bti(stream as u64), Err(Status::ALREADY_EXISTS));
        }
        let stream = if enforced { stream } else { stream + 1 };

        // Case 3b: reverse order on an orphaned BTI -- one PMT is properly unpinned first and
        // the final active PMT is leaked, exercising the orphaned-leak warning and end-of-life
        // decision within the same `on_pmt_zero_handles` call.
        let bti = seq_try!(sut.create_bti(stream as u64));
        sut.bti_set_name(bti, b"OrphanCase3b");
        let (Ok(pmt_a), Ok(pmt_b)) = (
            sut.bti_map_contiguous(bti, 0x6100_0000, 2, 0, 2 * PAGE_SIZE, perms, true),
            sut.bti_map_contiguous(bti, 0x6200_0000, 1, 0, PAGE_SIZE, perms, true),
        ) else {
            return false;
        };
        sut.drop_bti(bti);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        sut.pmt_unpin_and_drop(pmt_b);
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        seq_check_eq!(sut.create_bti(stream as u64), Err(Status::ALREADY_EXISTS));
        sut.pmt_leak_and_drop(pmt_a);
        seq_check_eq!(
            host_env::take_quarantine_warnings().as_slice(),
            &[warning(
                stream,
                b"OrphanCase3b",
                BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned,
                2,
                1
            )]
        );
        seq_check!(!sut.translate_dma(stream, 0x6100_0000, IOMMU_FLAG_PERM_READ).is_ok());
        seq_check!(sut.verify_invariants());
        if enforced {
            seq_check_eq!(
                sut.translate_dma(stream, 0x6100_0000, IOMMU_FLAG_PERM_READ),
                DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
            );
            let bti_again = seq_try!(sut.create_bti(stream as u64));
            sut.drop_bti(bti_again);
        } else {
            seq_check_eq!(sut.create_bti(stream as u64), Err(Status::ALREADY_EXISTS));
        }
        let stream = if enforced { stream } else { stream + 1 };

        // Case 4: an orphaned BTI's last two PMTs are both unpinned before either handle is
        // closed, as two threads in `zx_pmt_unpin` can do. The BTI ends its life when the first
        // handle goes; the second must not end it again.
        let bti = seq_try!(sut.create_bti(stream as u64));
        let (Ok(pmt_a), Ok(pmt_b)) = (
            sut.bti_map_contiguous(bti, 0x6100_0000, 1, 0, PAGE_SIZE, perms, true),
            sut.bti_map_contiguous(bti, 0x6200_0000, 1, 0, PAGE_SIZE, perms, true),
        ) else {
            return false;
        };
        sut.drop_bti(bti);
        sut.pmt_unpin(pmt_a);
        sut.pmt_unpin(pmt_b);
        seq_check_eq!(sut.create_bti(stream as u64), Err(Status::ALREADY_EXISTS));
        sut.pmt_close(pmt_a);
        seq_check!(sut.verify_invariants());
        sut.pmt_close(pmt_b);
        seq_check!(sut.verify_invariants());
        seq_check_eq!(host_env::take_quarantine_warnings().as_slice(), &[]);
        let bti_again = seq_try!(sut.create_bti(stream as u64));
        sut.drop_bti(bti_again);

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks that a PMT only answers address queries about what it pinned.
///
/// A PMT may pin a sub-range of a larger VMO. A query is relative to that sub-range, and must not
/// reach the rest of the VMO, in either direction, whether the BTI translates or bypasses.
pub fn run_designed_query_address_bounds<S: SmmuUnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedQueryAddressBounds\n", sut.backend_name());
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(0x0021));

        // An eight page VMO, of which pages 2 and 3 are pinned.
        const BASE_PA: u64 = 0x5000_0000;
        const PIN_OFFSET: u64 = 2 * PAGE_SIZE;
        const PIN_SIZE: u64 = 2 * PAGE_SIZE;
        let pmt = seq_try!(sut.bti_map_contiguous(
            bti,
            BASE_PA,
            8,
            PIN_OFFSET,
            PIN_SIZE,
            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
            true,
        ));

        // Everything inside the pin can be asked about.
        seq_check!(sut.pmt_query_address(pmt, 0, PIN_SIZE as usize).is_ok());
        seq_check!(sut.pmt_query_address(pmt, PAGE_SIZE, PAGE_SIZE_USIZE).is_ok());
        seq_check!(sut.pmt_query_address(pmt, PAGE_SIZE, 1).is_ok());
        if mode == "passthru" {
            // With no translation the device address is the physical address of the pinned
            // pages, not of the start of the VMO.
            let first = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));
            seq_check_eq!(first.device_vaddr, BASE_PA + PIN_OFFSET);
        }

        // Past the end of the pin, although still inside the VMO.
        seq_check_eq!(
            sut.pmt_query_address(pmt, 0, (PIN_SIZE + PAGE_SIZE) as usize),
            Err(Status::OUT_OF_RANGE)
        );
        seq_check_eq!(
            sut.pmt_query_address(pmt, PAGE_SIZE, PIN_SIZE as usize),
            Err(Status::OUT_OF_RANGE)
        );
        seq_check_eq!(
            sut.pmt_query_address(pmt, PIN_SIZE, PAGE_SIZE_USIZE),
            Err(Status::OUT_OF_RANGE)
        );
        // An offset chosen to wrap around to the start of the VMO once the pin's own offset is
        // added, and a size which rounds up to zero.
        seq_check_eq!(
            sut.pmt_query_address(pmt, 0u64.wrapping_sub(PIN_OFFSET), PAGE_SIZE_USIZE),
            Err(Status::OUT_OF_RANGE)
        );
        seq_check_eq!(sut.pmt_query_address(pmt, 0, usize::MAX), Err(Status::OUT_OF_RANGE));
        seq_check!(sut.verify_invariants());

        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
    }
    true
}

/// Executes a deterministic pseudo-random state-machine stress sequence (`num_steps` steps) in
/// `mode` (`Enforced` or `Passthru`), verifying hardware-model and abstract-spec invariants
/// after every step.
///
/// Uses a fixed `num_steps` iteration count and [`SplitMix64`], not a time limit, so that the
/// same seed gives the same sequence of steps against either driver.
pub fn run_randomized_mini_stress<S: SmmuUnderTest>(
    sut: &mut S,
    mode: ArmSmmuMode,
    seed: u64,
    num_steps: usize,
) -> bool {
    let mode_str = match mode {
        ArmSmmuMode::Enforced => "enforced",
        ArmSmmuMode::Passthru => "passthru",
        ArmSmmuMode::Disabled => "disabled",
    };
    dprintf!(
        INFO,
        "[Backend: {}] RandomizedMiniStress({}, seed=0x{:x}, steps={})\n",
        sut.backend_name(),
        mode_str,
        seed,
        num_steps
    );
    sut.reset_default(mode_str);

    seq_check_eq!(sut.create_smmu(), Ok(()));

    let mut active_btis = [ActiveBtiSlot::default(); 6];
    let mut rng = SplitMix64::new(seed);
    let mut next_phys_page: u64 = 0x1_0000_0000;
    // Device address ranges which were recently unmapped, as `(stream, mask, base, pages)`. They
    // are probed after every later step: an address which was unmapped must fault until something
    // is mapped there again, whether or not the driver ever reuses it.
    let mut recently_unmapped: [Option<(u32, u32, u64, usize)>; 8] = [None; 8];
    let mut recent_next = 0usize;

    for _step in 0..num_steps {
        let active_bti_count = active_btis.iter().filter(|b| b.occupied).count();
        let action = (rng.next_u64() % 100) as u32;

        if active_bti_count == 0 || (action < 15 && active_bti_count < active_btis.len()) {
            // Action: CreateBti. One in four BTIs covers a group of 2 or 4 stream IDs through a
            // stream ID mask, so that masked matching and overlap detection are exercised.
            let candidate_mask: u32 = if rng.next_u64().is_multiple_of(4) {
                if rng.next_u64().is_multiple_of(2) { 0x1 } else { 0x3 }
            } else {
                0
            };
            let candidate_sid = ((0x100 + (rng.next_u64() % 32)) as u32) & !candidate_mask;
            // Two BTIs collide if some stream ID matches both: their IDs agree on every bit
            // that neither masks out.
            let expected_exists = active_btis
                .iter()
                .any(|b| b.occupied && ((b.sid ^ candidate_sid) & !(b.mask | candidate_mask)) == 0);
            let res = sut.create_bti(((candidate_mask as u64) << 16) | (candidate_sid as u64));
            if expected_exists {
                seq_check_eq!(res, Err(Status::ALREADY_EXISTS));
            } else {
                let handle = seq_try!(res);
                for slot in &mut active_btis {
                    if !slot.occupied {
                        *slot = ActiveBtiSlot {
                            occupied: true,
                            sid: candidate_sid,
                            mask: candidate_mask,
                            unpinned_open: None,
                            handle,
                            pmts: [ActivePmtSlot::default(); 16],
                        };
                        break;
                    }
                }
            }
        } else if action < 55 {
            // Action: BtiPin (sometimes with injected OOM)
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);

            let total_open_pmts: usize = active_btis
                .iter()
                .filter(|b| b.occupied)
                .map(|b| b.pmt_count() + usize::from(b.unpinned_open.is_some()))
                .sum();
            // Deliberate `no_std` fixed-storage bound (backed by the 16-slot `ActiveBtiSlot::pmts`
            // array): when a BTI already holds 12 active PMTs, skip the pin without drawing more
            // RNG.
            if active_btis[bti_idx].pmt_count() < 12 && total_open_pmts < MAX_MODEL_PMTS {
                let contig = (rng.next_u64() & 1) == 0;
                // Mostly small mappings. One contiguous mapping in eight is large enough to
                // span several last-level tables and to make the driver invalidate by ASID
                // rather than page by page when it is unmapped.
                let num_pages = if contig && rng.next_u64().is_multiple_of(8) {
                    257 + ((rng.next_u64() % 512) as usize)
                } else {
                    1 + ((rng.next_u64() % 16) as usize)
                };
                let perm_choices: [u32; 4] = [
                    IOMMU_FLAG_PERM_READ,
                    IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
                    IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_EXECUTE,
                    IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE | IOMMU_FLAG_PERM_EXECUTE,
                ];
                let perms = perm_choices[(rng.next_u64() % 4) as usize];

                let mut pages = [0u64; MAX_DISCONTIG_PAGES];
                if contig {
                    pages[0] = next_phys_page;
                    next_phys_page += (num_pages as u64) * PAGE_SIZE;
                } else {
                    for p in pages.iter_mut().take(num_pages) {
                        *p = next_phys_page;
                        next_phys_page += 2 * PAGE_SIZE;
                    }
                }

                let inject_oom = mode == ArmSmmuMode::Enforced && rng.next_u64().is_multiple_of(8);
                if inject_oom {
                    // Fail the 1st to 5th page table page allocation of this pin.
                    sut.pmm_set_allocation_limit(rng.next_u64() % 5);
                }

                let bti_handle = active_btis[bti_idx].handle;
                let pin_size = (num_pages as u64) * PAGE_SIZE;
                let pmt_res = if contig {
                    sut.bti_map_contiguous(
                        bti_handle, pages[0], num_pages, 0, pin_size, perms, contig,
                    )
                } else {
                    sut.bti_map_discontiguous(
                        bti_handle,
                        &pages[..num_pages],
                        0,
                        pin_size,
                        perms,
                        contig,
                    )
                };

                if inject_oom {
                    sut.pmm_clear_allocation_limit();
                }

                if sut.bti_in_fault_state(bti_handle) {
                    seq_check_eq!(pmt_res, Err(Status::BAD_STATE));
                } else if let Ok(pmt_handle) = pmt_res {
                    let q_res =
                        seq_try!(
                            sut.pmt_query_address(pmt_handle, 0, num_pages * PAGE_SIZE_USIZE,)
                        );
                    seq_check!(active_btis[bti_idx].push_pmt(
                        pmt_handle,
                        q_res.device_vaddr,
                        num_pages
                    ));
                } else {
                    seq_check!(inject_oom);
                    seq_check_eq!(pmt_res, Err(Status::NO_MEMORY));
                }
            }
        } else if action < 75 {
            // Action: PmtUnpinAndDrop
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);
            let pmt_count = active_btis[bti_idx].pmt_count();
            // Half the time, close a PMT which was unpinned by an earlier step.
            if let Some(open) = active_btis[bti_idx].unpinned_open
                && (pmt_count == 0 || rng.next_u64().is_multiple_of(2))
            {
                sut.pmt_close(open);
                active_btis[bti_idx].unpinned_open = None;
            } else if pmt_count > 0 {
                let pmt_nth = (rng.next_u64() as usize) % pmt_count;
                let pmt = active_btis[bti_idx].take_nth_pmt(pmt_nth).unwrap();
                // One time in three, unpin now and leave the handle open, so that later steps
                // run between the two halves of `zx_pmt_unpin`.
                if active_btis[bti_idx].unpinned_open.is_none() && rng.next_u64().is_multiple_of(3)
                {
                    sut.pmt_unpin(pmt.handle);
                    active_btis[bti_idx].unpinned_open = Some(pmt.handle);
                } else {
                    sut.pmt_unpin_and_drop(pmt.handle);
                }
                recently_unmapped[recent_next % recently_unmapped.len()] = Some((
                    active_btis[bti_idx].sid,
                    active_btis[bti_idx].mask,
                    pmt.base_iova,
                    pmt.num_pages,
                ));
                recent_next += 1;
            }
        } else if action < 85 {
            // Action: PmtLeakAndDrop (Quarantine)
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);
            let pmt_count = active_btis[bti_idx].pmt_count();
            if pmt_count > 0 {
                let pmt_nth = (rng.next_u64() as usize) % pmt_count;
                let pmt = active_btis[bti_idx].take_nth_pmt(pmt_nth).unwrap();
                sut.pmt_leak_and_drop(pmt.handle);
                recently_unmapped[recent_next % recently_unmapped.len()] = Some((
                    active_btis[bti_idx].sid,
                    active_btis[bti_idx].mask,
                    pmt.base_iova,
                    pmt.num_pages,
                ));
                recent_next += 1;
                seq_check!(sut.bti_in_fault_state(active_btis[bti_idx].handle));
            }
        } else if action < 92 {
            // Action: ReleaseQuarantine
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);
            let bti_handle = active_btis[bti_idx].handle;
            sut.bti_release_quarantine(bti_handle);
            seq_check!(!sut.bti_in_fault_state(bti_handle));
        } else if action < 96 {
            // Action: Hardware Context Fault IRQ
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);
            let sid = active_btis[bti_idx].sid | active_btis[bti_idx].mask;
            let bti_handle = active_btis[bti_idx].handle;
            // The hardware reports a fault for one of the BTI's streams. The driver's handler
            // only runs if the driver has the fault interrupt enabled and unmasked. When it does
            // not run, the fault stays recorded and the BTI's state does not change.
            if sut.inject_stream_fault(sid) {
                seq_check!(sut.bti_in_fault_state(bti_handle));
            }
        } else {
            // Action: Unpin all PMTs on a BTI and DropBti
            let bti_nth = (rng.next_u64() as usize) % active_bti_count;
            let bti_idx = nth_active_bti(&active_btis, bti_nth);
            let bti_slot = active_btis[bti_idx];
            active_btis[bti_idx] = ActiveBtiSlot::default();
            for pmt in &bti_slot.pmts {
                if pmt.occupied {
                    sut.pmt_unpin_and_drop(pmt.handle);
                }
            }
            if sut.bti_in_fault_state(bti_slot.handle) {
                sut.bti_release_quarantine(bti_slot.handle);
            }
            // A PMT which is unpinned but still open may be closed on either side of the BTI's
            // last handle going away.
            let close_first = rng.next_u64().is_multiple_of(2);
            if let Some(open) = bti_slot.unpinned_open
                && close_first
            {
                sut.pmt_close(open);
            }
            sut.drop_bti(bti_slot.handle);
            if let Some(open) = bti_slot.unpinned_open
                && !close_first
            {
                sut.pmt_close(open);
            }
        }

        // After EVERY step: verify zero hardware hazards, differential invariants, and agreement
        // between `sut.translate_dma` and `sut.spec_translate_dma`.
        seq_check!(sut.verify_invariants());
        for bti_slot in &active_btis {
            if !bti_slot.occupied {
                continue;
            }
            let alt_sid = bti_slot.sid | bti_slot.mask;
            let sids: &[u32] =
                if alt_sid != bti_slot.sid { &[bti_slot.sid, alt_sid] } else { &[bti_slot.sid] };
            if mode == ArmSmmuMode::Enforced {
                for pmt in &bti_slot.pmts {
                    if !pmt.occupied {
                        continue;
                    }
                    let page_off = (rng.next_u64() as usize) % pmt.num_pages;
                    let probe_iova = pmt.base_iova + (page_off as u64) * PAGE_SIZE + 0x40;
                    for &sid in sids {
                        for &perm in
                            &[IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, IOMMU_FLAG_PERM_EXECUTE]
                        {
                            seq_check_eq!(
                                sut.translate_dma(sid, probe_iova, perm),
                                sut.spec_translate_dma(sid, probe_iova, perm)
                            );
                        }
                    }
                }
            } else {
                for &sid in sids {
                    seq_check_eq!(
                        sut.translate_dma(sid, 0x1234_5000, IOMMU_FLAG_PERM_READ),
                        sut.spec_translate_dma(sid, 0x1234_5000, IOMMU_FLAG_PERM_READ)
                    );
                }
            }
        }
        if mode == ArmSmmuMode::Enforced {
            for &(sid, mask, base, pages) in recently_unmapped.iter().flatten() {
                let page_off = (rng.next_u64() as usize) % pages;
                let alt_sid = sid | mask;
                let sids: &[u32] = if alt_sid != sid { &[sid, alt_sid] } else { &[sid] };
                for &probe_sid in sids {
                    for iova in [base + 0x18, base + (page_off as u64) * PAGE_SIZE + 0x7f0] {
                        seq_check_eq!(
                            sut.translate_dma(probe_sid, iova, IOMMU_FLAG_PERM_READ),
                            sut.spec_translate_dma(probe_sid, iova, IOMMU_FLAG_PERM_READ)
                        );
                    }
                }
            }
        }
    }

    // Clean up all remaining active BTIs and PMTs.
    for bti_slot in &mut active_btis {
        if !bti_slot.occupied {
            continue;
        }
        for pmt in &bti_slot.pmts {
            if pmt.occupied {
                sut.pmt_unpin_and_drop(pmt.handle);
            }
        }
        if let Some(open) = bti_slot.unpinned_open {
            sut.pmt_close(open);
        }
        if sut.bti_in_fault_state(bti_slot.handle) {
            sut.bti_release_quarantine(bti_slot.handle);
        }
        sut.drop_bti(bti_slot.handle);
        *bti_slot = ActiveBtiSlot::default();
    }

    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 9. Hardware Model Self-Test: Ordering & Coherency Hazard Detection
// ============================================================================

/// Verifies that the hardware simulation model actively catches `AF == 0` leaf PTE writes,
/// Break-Before-Make violations (overwriting valid PTEs without breaking to 0 first), and
/// uncleaned CPU cache lines vs. PoC DRAM.
pub fn run_hardware_model_detects_ordering_and_coherency_hazards<S: SmmuUnderTest>(
    sut: &mut S,
) -> bool {
    dprintf!(
        INFO,
        "[Backend: {}] HardwareModelDetectsOrderingAndCoherencyHazards\n",
        sut.backend_name()
    );
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u32 = 0x0077;
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));

    let pmt = seq_try!(sut.bti_map_contiguous(
        bti,
        0xe000_0000,
        1,
        0,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
        true,
    ));
    seq_check!(!sut.has_hazard());

    // Allocate a scratch page table page to test hazard detection hooks directly.
    let page = seq_try!(SmmuEnv::alloc_page(0));
    let pa = page.paddr();
    let vaddr = SmmuEnv::paddr_to_physmap(pa);
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
            0,
            PAGE_SIZE_USIZE,
        );
    }
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    unsafe {
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    let table = unsafe { table_slice(vaddr) };

    // 1. Writing a valid L3 PTE with AF == 0 must trigger a hardware-writable PTE hazard.
    write_pte(&table[0], 0xe000_0803 /* valid L3, nG=1, AF=0 */, 3);
    seq_check!(sut.has_hazard());
    sut.clear_hazards();

    // 2. Overwriting a valid PTE with a different valid PTE without breaking to 0 first must
    // trigger a Break-Before-Make hazard.
    write_pte(&table[0], 0, 3);
    sut.clear_hazards();
    write_pte(&table[0], 0xe000_0c03 /* valid L3, nG=1, AF=1, DBM=0 */, 3);
    seq_check!(!sut.has_hazard());
    write_pte(&table[0], 0xe000_1c03 /* different valid L3, nG=1, AF=1, DBM=0 */, 3);
    seq_check!(sut.has_hazard());
    sut.clear_hazards();

    // 3. Before `clean_dcache_range`, `poc_dram_view` still holds 0 while `cpu_cache_view` holds
    // the dirty PTE.
    seq_check_eq!(SmmuEnv::host_pmm_read_poc_dram64(pa), Some(0));
    seq_check_eq!(SmmuEnv::host_pmm_read_cpu_cache64(pa), Some(0xe000_1c03));
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    unsafe {
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
    seq_check_eq!(SmmuEnv::host_pmm_read_poc_dram64(pa), Some(0xe000_1c03));

    // Zero and clean the page before freeing it.
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
            0,
            PAGE_SIZE_USIZE,
        );
    }
    // SAFETY: `vaddr` is the physmap address of `page`, which is exclusively owned here.
    unsafe {
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
    // SAFETY: `page` was allocated via `SmmuEnv::alloc_page` and is cleaned and unreferenced.
    unsafe {
        SmmuEnv::free_page(page);
    }

    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}
