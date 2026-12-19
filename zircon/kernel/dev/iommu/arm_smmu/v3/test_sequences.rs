// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! SMMUv3-specific model-based tests.
//!
//! Two kinds of test live here:
//!
//! - **Detector self-tests** drive the hardware model with the driver's building blocks
//!   ([`StreamTable`], [`ContextTable`], [`CommandQueue`], [`EventQueue`]) but without the driver
//!   proper, first correctly and then with one deliberate mistake each, and check that the model
//!   reports the mistake. They are what gives a passing driver test its meaning: they show that
//!   each rule in `README.md` is actually enforced by the model.
//! - **Driver sequences** drive [`SmmuV3`](super::smmu::SmmuV3) through [`RustSmmuV3Harness`] in
//!   ways the sequences shared with SMMUv2 cannot: across hardware configurations, through
//!   bootloader handoff, through the event queue, and up to the driver's limits.

use core::sync::atomic::{AtomicU64, Ordering};

use debug::dprintf;
use fbl::RefPtr;
use kalloc::Box;
use kalloc::prelude::*;
use zx_status::Status;

use super::command_queue::CommandQueue;
use super::context_table::{ContextTable, MAX_CONTEXTS};
use super::event_queue::EventQueue;
use super::registers::page1::EventqProd;
use super::registers::{
    CMDQ_ERR_ILL, CmdqProd, Cr0, Cr0Ack, EventqIrqCfg0, EventqIrqCfg1, EventqIrqCfg2, Gbpa,
    GerrorIrqCfg0, GerrorIrqCfg1, GerrorIrqCfg2, IRQ_CFG2_MEMATTR_DEVICE_NGNRNE, IrqCtrl,
    IrqCtrlAck, SMMU_V3_PAGE1_OFFSET, SMMU_V3_REG_PAGE_SIZE, SmmuMmio, StrtabBase,
};
use super::smmu::{EVENT_RING_SIZE, SmmuV3};
use super::smmu_bti::SmmuV3Bti;
use super::stream_table::StreamTable;
use super::structures::{
    CD_MAIR0_NORMAL_WB, CdDw0, CdDw1, CdDw3, CfgStruct, Cmd, CmdDw0, CmdDw1, EVT_F_TRANSLATION,
    L1Std, SteDw0, SteDw1, clean_dwords, page_dwords, store_dw,
};
use super::test_model::{
    DEFAULT_V3_MODEL_EVENTQ_IRQ, DEFAULT_V3_MODEL_GERROR_IRQ, DEFAULT_V3_MODEL_IRQ_SLOT,
    DEFAULT_V3_MODEL_MMIO_PHYS, RustSmmuV3Harness, SimSmmuV3, SimV3Config, SimV3Policy,
};
use super::utils::{LogLimiter, POLL_SPIN_NS, POLL_TIMEOUT_NS, poll_until};
use crate::arm_smmu::common::ArmSmmuMode;
use crate::arm_smmu::common::constants::{
    IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE,
    PAGE_SIZE_USIZE,
};
use crate::arm_smmu::common::env::{HwStructKind, SmmuEnv, SmmuPinnedVmo, TableCacheEvent};
use crate::arm_smmu::common::test_model::sequences::{self, seq_check, seq_check_eq};
use crate::arm_smmu::common::test_model::{DmaFaultType, DmaTranslationResult, SmmuUnderTest};
use crate::arm_smmu::common::vmsav8_64::{
    PAGE_ENTRY_NOT_GLOBAL_BIT, PAGE_ENTRY_SH_INNER, make_page_entry, make_table_entry, write_pte,
};

// ============================================================================
// Detector self-tests
// ============================================================================

const FIXTURE_SID: u32 = 0x45;
const FIXTURE_CTX: u32 = 3;
const FIXTURE_ASID: u16 = 0x5a03;
/// `CD.IPS` / `SMMU_IDR5.OAS` encoding of 48 bits.
const IPS_48: u32 = 5;

/// An enabled simulated SMMUv3 with a stream table, context descriptor pool and queues built
/// from the driver's own components, but no driver: tests poke at the structures directly.
struct RawFixture {
    page0: SmmuMmio,
    page1: SmmuMmio,
    table: StreamTable,
    ctxs: ContextTable,
    cmdq: CommandQueue,
    evtq: EventQueue,
    // Extra pages a test allocated, zeroed and freed when the fixture is dropped.
    extra_pages: [u64; 8],
    // Declared last: the components above report to the model as they are dropped.
    hw: core::pin::Pin<kalloc::Box<SimSmmuV3>>,
}

impl RawFixture {
    fn new(cfg: SimV3Config) -> Option<Self> {
        let hw = SimSmmuV3::new_boxed(
            DEFAULT_V3_MODEL_MMIO_PHYS,
            DEFAULT_V3_MODEL_EVENTQ_IRQ,
            DEFAULT_V3_MODEL_GERROR_IRQ,
            DEFAULT_V3_MODEL_IRQ_SLOT,
        )
        .ok()?;
        hw.reset_with_config(cfg);
        let vaddr = SmmuEnv::periph_paddr_to_vaddr(DEFAULT_V3_MODEL_MMIO_PHYS);
        // SAFETY: `vaddr` is the registered host MMIO region for `hw`.
        let (page0, page1) = unsafe {
            (
                SmmuMmio::with_size(vaddr, SMMU_V3_REG_PAGE_SIZE),
                SmmuMmio::with_size(vaddr + SMMU_V3_PAGE1_OFFSET, SMMU_V3_REG_PAGE_SIZE),
            )
        };

        let mut fixture = Self {
            page0,
            page1,
            table: StreamTable::new(),
            ctxs: ContextTable::new(),
            cmdq: CommandQueue::new(),
            evtq: EventQueue::new(),
            extra_pages: [0; 8],
            hw,
        };
        fixture
            .table
            .init(
                cfg.sid_bits,
                cfg.two_level,
                SteDw1::driver_constant(false, cfg.attr_perms_ovr, cfg.attr_types_ovr),
            )
            .ok()?;
        fixture.ctxs.init().ok()?;
        fixture.cmdq.init(page0, cfg.cmdqs).ok()?;
        fixture.evtq.init(page0, page1, cfg.eventqs, cfg.coherent).ok()?;

        fixture.write_gbpa(true);
        fixture.table.base_reg().write_to(&page0);
        fixture.table.cfg_reg().write_to(&page0);
        fixture.cmdq.program();
        fixture.evtq.program();
        let mut cr0 = Cr0::from_value(0);
        cr0.set_cmdqen(1);
        fixture.write_cr0(cr0);
        fixture.cmdq.issue([Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()], true).ok()?;
        cr0.set_eventqen(1).set_smmuen(1);
        fixture.write_cr0(cr0);
        Some(fixture)
    }

    fn write_cr0(&self, mut cr0: Cr0) {
        SmmuEnv::device_memory_barrier();
        cr0.write_to(&self.page0);
        let mut spins = 0u32;
        while Cr0Ack::read_from(&self.page0).reg_value() != cr0.reg_value() {
            spins += 1;
            assert!(spins < 10_000, "SMMU_CR0ACK did not match SMMU_CR0");
        }
    }

    fn write_irq_ctrl(&self, mut irq_ctrl: IrqCtrl) {
        irq_ctrl.write_to(&self.page0);
        let mut spins = 0u32;
        while IrqCtrlAck::read_from(&self.page0).reg_value() != irq_ctrl.reg_value() {
            spins += 1;
            assert!(spins < 10_000, "SMMU_IRQ_CTRLACK did not match SMMU_IRQ_CTRL");
        }
    }

    fn write_gbpa(&self, abort: bool) {
        let mut gbpa = Gbpa::read_from(&self.page0);
        gbpa.set_abort(abort as u32).set_update(1).write_to(&self.page0);
        let mut spins = 0u32;
        while Gbpa::read_from(&self.page0).update() != 0 {
            spins += 1;
            assert!(spins < 10_000, "SMMU_GBPA.Update did not clear");
        }
    }

    fn sync(&mut self, cmds: &[Cmd]) -> bool {
        self.cmdq.issue(cmds.iter().copied(), true).is_ok()
    }

    fn ste(&self, sid: u32) -> &CfgStruct {
        // SAFETY: The entry is in a leaf of `self.table`, which outlives the returned borrow.
        unsafe { self.table.ste(sid).expect("leaf exists").as_ref() }
    }

    fn cd(&self, ctx_ndx: u32) -> (&CfgStruct, u64) {
        let (cd, pa) = self.ctxs.slot(ctx_ndx).expect("slot exists");
        // SAFETY: The slot is in `self.ctxs`, which outlives the returned borrow.
        (unsafe { cd.as_ref() }, pa)
    }

    // Allocates a zeroed, cleaned page which is freed with the fixture.
    fn alloc_zeroed_page(&mut self) -> Option<u64> {
        let slot = self.extra_pages.iter_mut().find(|p| **p == 0)?;
        let pa = SmmuEnv::alloc_page(0).ok()?.paddr();
        let vaddr = SmmuEnv::paddr_to_physmap(pa);
        // SAFETY: The page was just allocated and nothing else references it.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
                0,
                PAGE_SIZE_USIZE,
            );
            SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
        }
        *slot = pa;
        Some(pa)
    }

    // Zeroes and frees a page from `alloc_zeroed_page` now.
    fn free_extra_page(&mut self, pa: u64) {
        if pa == 0 {
            return;
        }
        let Some(slot) = self.extra_pages.iter_mut().find(|p| **p == pa) else {
            return;
        };
        *slot = 0;
        let vaddr = SmmuEnv::paddr_to_physmap(pa);
        // SAFETY: The page came from `alloc_zeroed_page` and is owned by this fixture.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
                0,
                PAGE_SIZE_USIZE,
            );
            SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
            if let Some(page) = SmmuEnv::paddr_to_page(pa) {
                SmmuEnv::free_page(page);
            }
        }
    }

    // Makes the stream table hold an entry for `sid`, the way the driver does.
    fn add_leaf(&mut self, sid: u32) -> bool {
        match self.table.ensure_leaf(sid) {
            Ok(true) => self.sync(&[Cmd::cfgi_ste(sid, false)]),
            Ok(false) => true,
            Err(_) => false,
        }
    }

    // Fills in context descriptor `ctx_ndx` for translation through `root_pa`, the way the
    // driver does while the descriptor is unreachable.
    fn write_cd(&self, ctx_ndx: u32, asid: u16, root_pa: u64) -> u64 {
        let (cd, cd_pa) = self.cd(ctx_ndx);
        let mut dw3 = CdDw3::from_value(0);
        dw3.set_mair0(CD_MAIR0_NORMAL_WB);
        store_dw(&cd[1], HwStructKind::ContextDesc, CdDw1::for_root(root_pa).reg_value());
        store_dw(&cd[3], HwStructKind::ContextDesc, dw3.reg_value());
        store_dw(
            &cd[0],
            HwStructKind::ContextDesc,
            CdDw0::stage1(asid, IPS_48, 16, true).reg_value(),
        );
        clean_dwords(cd);
        cd_pa
    }

    // Stores `dw0` into the entry of `sid`, cleans it, and completes its invalidation.
    fn set_ste(&mut self, sid: u32, dw0: SteDw0) -> bool {
        let ste = self.ste(sid);
        store_dw(&ste[0], HwStructKind::StreamEntry, dw0.reg_value());
        clean_dwords(&ste[..1]);
        self.sync(&[Cmd::cfgi_ste(sid, true)])
    }

    // Brings `FIXTURE_SID` up translating through an empty address space, correctly.
    fn setup_stage1(&mut self) -> Option<u64> {
        let root = self.alloc_zeroed_page()?;
        if !self.add_leaf(FIXTURE_SID) {
            return None;
        }
        let cd_pa = self.write_cd(FIXTURE_CTX, FIXTURE_ASID, root);
        if !self.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)) {
            return None;
        }
        Some(cd_pa)
    }

    fn translate(&mut self, sid: u32) -> DmaTranslationResult {
        self.hw.translate_dma(sid, 0x20_0000, IOMMU_FLAG_PERM_READ)
    }

    fn expect_no_hazard(&mut self, what: &str) -> bool {
        if !self.hw.verify_quiescent() {
            dprintf!(
                INFO,
                "DETECTOR SELF-TEST FAILURE: {}: unexpected hazard: {}\n",
                what,
                self.hw.hazard_reason()
            );
            self.hw.clear_hazard();
            return false;
        }
        true
    }

    // Checks that a hazard whose description contains `needle` was reported, and clears it.
    fn expect_hazard(&mut self, what: &str, needle: &str) -> bool {
        let found = self.hw.hazards_contain(needle);
        if !found {
            dprintf!(
                INFO,
                "DETECTOR SELF-TEST FAILURE: {}: expected a hazard containing \"{}\", \
                 first hazard is \"{}\"\n",
                what,
                needle,
                self.hw.hazard_reason()
            );
        }
        self.hw.clear_hazard();
        found
    }

    // Puts the fixture's structures back to rest, so that the components' destructors (which
    // assert it) and the PMM mock (which wants freed pages zeroed) are satisfied.
    fn quiesce(&mut self) {
        self.write_cr0(Cr0::from_value(0));
        if !self.ctxs.is_initialized() {
            return;
        }
        if self.table.ste(FIXTURE_SID).is_some() {
            let ste = self.ste(FIXTURE_SID);
            store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::quiet_abort().reg_value());
            clean_dwords(&ste[..1]);
        }
        for ndx in [FIXTURE_CTX, FIXTURE_CTX + 1] {
            let (cd, _) = self.cd(ndx);
            for dw in cd.iter() {
                dw.store(0, Ordering::Relaxed);
            }
            clean_dwords(cd);
        }
        for i in 0..self.extra_pages.len() {
            let pa = self.extra_pages[i];
            if pa != 0 {
                self.free_extra_page(pa);
            }
        }
        self.hw.clear_hazard();
    }
}

impl Drop for RawFixture {
    fn drop(&mut self) {
        self.quiesce();
    }
}

fn detector_correct_setup_is_clean() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    // An entry nobody has claimed aborts; so does one in a part of the table with no leaf.
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(f.setup_stage1().is_some());
    // The address space is empty, so the stream now takes translation faults.
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::TranslationFault);
    seq_check!(f.hw.context_for_stream(FIXTURE_SID).is_some());
    seq_check_eq!(f.translate(FIXTURE_SID + 1).fault, DmaFaultType::UnmappedStream);
    seq_check!(f.expect_no_hazard("correct stage 1 setup"));

    // Bypass, and back to rest, each by one store. Once the context descriptor is no longer
    // in use, the TLB entries under its ASID are invalidated.
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    seq_check!(f.sync(&[Cmd::tlbi_nh_asid(FIXTURE_ASID)]));
    seq_check_eq!(f.translate(FIXTURE_SID), DmaTranslationResult::ok(0x20_0000));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(f.expect_no_hazard("bypass and abort"));
    true
}

fn detector_two_doublewords_of_reachable_ste() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    seq_check!(f.expect_no_hazard("leaf added"));
    // Change doubleword 1 and doubleword 0 of a reachable entry in one go.
    let ste = f.ste(FIXTURE_SID);
    store_dw(
        &ste[1],
        HwStructKind::StreamEntry,
        SteDw1::driver_constant(true, true, true).reg_value(),
    );
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    clean_dwords(ste);
    seq_check!(f.expect_hazard("two doublewords of an STE", "More than one doubleword"));
    true
}

fn detector_transient_ste_value() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    seq_check!(f.expect_no_hazard("leaf added"));
    // The entry passes through bypass on its way to a value which is cleaned and invalidated
    // correctly. Memory never holds the bypass value, but the hardware may have read it.
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::quiet_abort().reg_value());
    clean_dwords(&ste[..1]);
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check!(f.expect_hazard("transient STE value", "stored twice before being cleaned"));

    // A second change before the first has been invalidated.
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    clean_dwords(&ste[..1]);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::quiet_abort().reg_value());
    clean_dwords(&ste[..1]);
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check!(f.expect_hazard("STE changed twice", "before its previous change was invalidated"));
    true
}

fn detector_store_never_cleaned() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.expect_no_hazard("fixture"));
    // A store into a context descriptor nothing points at. The hardware model never reads it,
    // and the page is not freed, so only the comparison of the two views of every page at the
    // end of an operation can notice that it was not cleaned.
    let (cd, _) = f.cd(FIXTURE_CTX + 1);
    store_dw(&cd[5], HwStructKind::ContextDesc, 0x1234);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("store never cleaned", "holds a store which was not cleaned"));
    let (cd, _) = f.cd(FIXTURE_CTX + 1);
    clean_dwords(&cd[5..6]);
    seq_check!(f.expect_no_hazard("store cleaned"));
    let (cd, _) = f.cd(FIXTURE_CTX + 1);
    store_dw(&cd[5], HwStructKind::ContextDesc, 0);
    clean_dwords(&cd[5..6]);
    true
}

fn detector_ste_stored_before_cd() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let Some(root) = f.alloc_zeroed_page() else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    // The entry is pointed at the context descriptor first, and the descriptor written after.
    // Both are cleaned, descriptor first, so memory is never seen in the wrong order.
    let (_, cd_pa) = f.cd(FIXTURE_CTX);
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::stage1(cd_pa).reg_value());
    f.write_cd(FIXTURE_CTX, FIXTURE_ASID, root);
    let ste = f.ste(FIXTURE_SID);
    clean_dwords(&ste[..1]);
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check!(f.expect_hazard("STE stored before its CD", "which is not yet valid and cleaned"));
    true
}

fn detector_bypass_in_enforced_mode() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    seq_check!(f.add_leaf(FIXTURE_SID + 0x40));
    let mut policy = SimV3Policy { enforced: true, ..SimV3Policy::default() };
    policy.handoff[0] = (FIXTURE_SID + 0x40) as u64;
    policy.handoff_count = 1;

    // Until the model knows the mode, and in passthru mode, a bypassing entry is unremarkable.
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    f.hw.set_policy(Some(SimV3Policy { enforced: false, ..policy }));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    seq_check!(f.expect_no_hazard("bypass outside enforced mode"));

    // In enforced mode a handoff stream may bypass, and nothing else.
    f.hw.set_policy(Some(policy));
    seq_check!(f.set_ste(FIXTURE_SID + 0x40, SteDw0::bypass()));
    seq_check!(f.expect_no_hazard("handoff stream bypassing"));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    seq_check!(f.expect_hazard("bypass in enforced mode", "bypasses translation (Config 0b100)"));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    true
}

fn detector_disabled_with_bypass() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let policy = SimV3Policy { enforced: true, ..SimV3Policy::default() };
    f.hw.set_policy(Some(policy));
    seq_check!(f.expect_no_hazard("enabled with GBPA abort"));
    // Left enabled like this, disabling the SMMU would open a bypass.
    f.write_gbpa(false);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("enabled with GBPA bypass", "is enabled with SMMU_GBPA.ABORT == 0"));
    f.write_cr0(Cr0::from_value(0));
    seq_check!(f.expect_hazard("disabled with GBPA bypass", "every stream bypasses"));
    // With GBPA set to abort, a disabled SMMU is closed.
    f.write_gbpa(true);
    f.write_cr0(Cr0::from_value(0));
    seq_check!(!f.hw.has_hazard());
    drop(f);

    // A bootloader's handoff stream is kept running while the driver brings the SMMU up.
    let Some(f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let mut policy = policy;
    policy.handoff[0] = FIXTURE_SID as u64;
    policy.handoff_count = 1;
    f.hw.reset_with_config(SimV3Config::default());
    f.hw.set_policy(Some(policy));
    f.write_gbpa(false);
    f.write_cr0(Cr0::from_value(0));
    seq_check!(!f.hw.has_hazard());
    true
}

fn detector_ste_change_not_invalidated() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    clean_dwords(&ste[..1]);
    // No CMD_CFGI_STE: the hardware goes on using what it cached.
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("STE not invalidated", "Stale stream table entry"));
    true
}

fn detector_cfgi_without_sync() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    clean_dwords(&ste[..1]);
    seq_check!(f.cmdq.issue([Cmd::cfgi_ste(FIXTURE_SID, true)], false).is_ok());
    // Not even consumed yet, and no CMD_SYNC behind it.
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("commands not awaited", "not consumed"));
    // Consuming it is still not enough without the sync.
    seq_check!(f.cmdq.issue([Cmd::tlbi_nh_asid(1)], false).is_ok());
    let mut spins = 0u32;
    while super::registers::CmdqCons::read_from(&f.page0).rd() != CmdqProd::read_from(&f.page0).wr()
    {
        spins += 1;
        seq_check!(spins < 10_000);
    }
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("CFGI without sync", "without a following CMD_SYNC"));
    seq_check!(f.sync(&[]));
    seq_check_eq!(f.translate(FIXTURE_SID), DmaTranslationResult::ok(0x20_0000));
    true
}

fn detector_ste_store_not_cleaned() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    // Invalidated, but never cleaned: the hardware re-reads memory and finds the old entry.
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    true
}

fn detector_ste_points_at_invalid_cd() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    // Point the entry at a context descriptor which has not been filled in.
    let cd_pa = f.cd(FIXTURE_CTX).1;
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)));
    seq_check!(f.expect_hazard("STE before CD", "while invalid"));
    true
}

fn detector_cd_torn_down_while_reachable() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.setup_stage1().is_some());
    seq_check!(f.expect_no_hazard("stage 1 setup"));
    // Zero the context descriptor without first taking the stream table entry away from it.
    let (cd, _) = f.cd(FIXTURE_CTX);
    for dw in cd.iter() {
        store_dw(dw, HwStructKind::ContextDesc, 0);
    }
    clean_dwords(cd);
    seq_check!(f.expect_hazard("CD zeroed while reachable", "More than one doubleword"));
    true
}

fn detector_cd_change_not_invalidated() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.setup_stage1().is_some());
    // Stop recording faults (one store to doubleword 0), without invalidating.
    let (cd, _) = f.cd(FIXTURE_CTX);
    store_dw(
        &cd[0],
        HwStructKind::ContextDesc,
        CdDw0::stage1(FIXTURE_ASID, IPS_48, 16, false).reg_value(),
    );
    clean_dwords(&cd[..1]);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("CD not invalidated", "Stale context descriptor"));
    // With the invalidation, a single-doubleword change of a live descriptor is fine.
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check!(f.expect_no_hazard("CD change invalidated"));
    true
}

fn detector_asid_not_flushed_after_retirement() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.setup_stage1().is_some());
    // Take the stream away from its context descriptor and never invalidate its ASID.
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("ASID never flushed", "were not invalidated afterwards"));

    // Invalidating the ASID in the same batch as the stream table entry is too early: until
    // the CMD_SYNC completes, the old entry can still be used and can refill the TLB.
    seq_check!(f.sync(&[Cmd::tlbi_nh_asid(FIXTURE_ASID)]));
    seq_check!(f.expect_no_hazard("ASID flushed late"));
    let cd_pa = f.cd(FIXTURE_CTX).1;
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::quiet_abort().reg_value());
    clean_dwords(&ste[..1]);
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true), Cmd::tlbi_nh_asid(FIXTURE_ASID)]));
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("ASID flushed too early", "were not invalidated afterwards"));

    // Reusing the ASID (in another context descriptor) while its old entries may remain.
    let Some(root) = f.alloc_zeroed_page() else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let other_cd = f.write_cd(FIXTURE_CTX + 1, FIXTURE_ASID, root);
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(other_cd)));
    seq_check!(f.expect_hazard("ASID reused", "brought back into use"));
    true
}

fn detector_new_leaf_not_invalidated() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    // Link a new leaf in, but only invalidate the entry (Leaf = 1), not the level 1 descriptor.
    seq_check_eq!(f.table.ensure_leaf(FIXTURE_SID), Ok(true));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    // The hardware still has the invalid level 1 descriptor cached.
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("leaf not invalidated", "Stale level 1"));
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, false)]));
    seq_check_eq!(f.translate(FIXTURE_SID), DmaTranslationResult::ok(0x20_0000));
    seq_check!(f.expect_no_hazard("leaf invalidated"));
    true
}

fn detector_leaf_freed_while_reachable() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    // Link a page of our own in as a leaf (all zero: every entry invalid, which is itself
    // reported), then free it while the level 1 descriptor still points at it.
    let Some(leaf) = f.alloc_zeroed_page() else {
        return false;
    };
    let l1_pa = StrtabBase::read_from(&f.page0).addr() << 6;
    // SAFETY: The level 1 table page belongs to `f.table`, which is live.
    let l1 = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(l1_pa)) };
    let slot: &AtomicU64 = &l1[5];
    store_dw(slot, HwStructKind::L1StreamDesc, L1Std::for_leaf(leaf).reg_value());
    clean_dwords(core::slice::from_ref(slot));
    // Unlink on all exit paths so that the stream table's destructor does not free it twice.
    let _unlink = zr::defer(|| {
        store_dw(slot, HwStructKind::L1StreamDesc, 0);
        clean_dwords(core::slice::from_ref(slot));
    });
    seq_check!(f.sync(&[Cmd::cfgi_ste(5 << 6, false)]));
    seq_check!(f.expect_hazard("leaf of invalid entries", "reachable while invalid"));
    f.free_extra_page(leaf);
    seq_check!(f.expect_hazard("leaf freed", "freed while the hardware can still reach it"));
    true
}

fn detector_global_leaf_descriptor() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let (Some(root), Some(l1), Some(l2), Some(l3)) = (
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
    ) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let cd_pa = f.write_cd(FIXTURE_CTX, FIXTURE_ASID, root);
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)));

    // Map pages at 2 MiB, top down, the way the driver's address space code does.
    let put = |table: u64, index: usize, val: u64, level: u32| {
        // SAFETY: `table` is a live page owned by the fixture.
        let slot = &unsafe { page_dwords(SmmuEnv::paddr_to_physmap(table)) }[index];
        write_pte(slot, val, level);
        clean_dwords(core::slice::from_ref(slot));
    };
    put(root, 0, make_table_entry(l1), 0);
    put(l1, 0, make_table_entry(l2), 1);
    put(l2, 1, make_table_entry(l3), 2);
    let leaf = make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ);
    put(l3, 0, leaf, 3);
    seq_check_eq!(f.translate(FIXTURE_SID), DmaTranslationResult::ok(0x8000_0000));
    seq_check!(f.expect_no_hazard("not-global leaf"));

    // The same descriptor without nG makes a TLB entry every ASID can use.
    put(l3, 1, leaf & !PAGE_ENTRY_NOT_GLOBAL_BIT, 3);
    let _ = f.hw.translate_dma(FIXTURE_SID, 0x20_1000, IOMMU_FLAG_PERM_READ);
    seq_check!(f.expect_hazard("global leaf", "nG=0"));

    // Without Inner Shareable (`SH = 0b11`), translated DMA does not leave the SMMU Inner Shareable.
    put(l3, 2, leaf & !PAGE_ENTRY_SH_INNER, 3);
    let _ = f.hw.translate_dma(FIXTURE_SID, 0x20_2000, IOMMU_FLAG_PERM_READ);
    seq_check!(f.expect_hazard("non-shareable leaf", "SH != 0b11"));

    // Partial `SH` encoding (`SH = 0b10`, Outer Shareable) must also be rejected.
    put(l3, 3, leaf & !(1 << 8), 3);
    let _ = f.hw.translate_dma(FIXTURE_SID, 0x20_3000, IOMMU_FLAG_PERM_READ);
    seq_check!(f.expect_hazard("outer-shareable leaf", "SH != 0b11"));
    true
}

fn detector_pinned_page_released_while_mapped() -> bool {
    const TARGET: u64 = 0x8000_0000;
    const IOVA: u64 = 0x20_0000;
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let (Some(root), Some(l1), Some(l2), Some(l3)) = (
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
    ) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let cd_pa = f.write_cd(FIXTURE_CTX, FIXTURE_ASID, root);
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)));
    let put = |table: u64, index: usize, val: u64, level: u32| {
        // SAFETY: `table` is a live page owned by the fixture.
        let slot = &unsafe { page_dwords(SmmuEnv::paddr_to_physmap(table)) }[index];
        write_pte(slot, val, level);
        clean_dwords(core::slice::from_ref(slot));
    };
    put(root, 0, make_table_entry(l1), 0);
    put(l1, 0, make_table_entry(l2), 1);
    put(l2, 1, make_table_entry(l3), 2);
    let pin = || SmmuPinnedVmo::new_contiguous_with_offset(TARGET, 1, 0, PAGE_SIZE);

    // Unmapped, invalidated and synced before the pin is released: nothing to report.
    let vmo = pin();
    put(l3, 0, make_page_entry(TARGET, IOMMU_FLAG_PERM_READ), 3);
    seq_check_eq!(f.translate(FIXTURE_SID), DmaTranslationResult::ok(TARGET));
    put(l3, 0, 0, 3);
    seq_check!(f.sync(&[Cmd::tlbi_nh_va(FIXTURE_ASID, IOVA, false)]));
    drop(vmo);
    seq_check!(f.expect_no_hazard("pin released after unmap"));

    // A second pin of the same page keeps it pinned.
    let (vmo, other) = (pin(), pin());
    put(l3, 0, make_page_entry(TARGET, IOMMU_FLAG_PERM_READ), 3);
    drop(other);
    seq_check!(f.expect_no_hazard("one of two pins released"));

    // Released while the descriptor is still in memory.
    drop(vmo);
    seq_check!(f.expect_hazard("pin released while mapped", "released while a device can still"));

    // Released after the descriptor was cleared, but before the TLB entry was invalidated.
    let vmo = pin();
    put(l3, 0, 0, 3);
    drop(vmo);
    seq_check!(f.expect_hazard("pin released before TLBI", "released while a device can still"));
    seq_check!(f.sync(&[Cmd::tlbi_nh_va(FIXTURE_ASID, IOVA, false)]));
    true
}

fn detector_table_cache_ordering() -> bool {
    const IOVA: u64 = 0x20_0000;
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let (Some(root), Some(l1), Some(l2), Some(l3), Some(other)) = (
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
        f.alloc_zeroed_page(),
    ) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let cd_pa = f.write_cd(FIXTURE_CTX, FIXTURE_ASID, root);
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::stage1(cd_pa)));
    let put = |table: u64, index: usize, val: u64, level: u32| {
        // SAFETY: `table` is a live page owned by the fixture.
        let slot = &unsafe { page_dwords(SmmuEnv::paddr_to_physmap(table)) }[index];
        write_pte(slot, val, level);
        clean_dwords(core::slice::from_ref(slot));
    };
    let l3_page = SmmuEnv::paddr_to_page(l3);
    let map = |f: &mut RawFixture| {
        put(root, 0, make_table_entry(l1), 0);
        put(l1, 0, make_table_entry(l2), 1);
        put(l2, 1, make_table_entry(l3), 2);
        put(l3, 0, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ), 3);
        f.translate(FIXTURE_SID).is_ok()
    };
    // Unmaps the page and unlinks its leaf table, which goes into a page cache.
    let unmap_and_retire = || {
        put(l3, 0, 0, 3);
        put(l2, 1, 0, 2);
        SmmuEnv::observe_table_cache(TableCacheEvent::Retired, l3_page, 1);
    };
    let invalidate = |f: &mut RawFixture| f.sync(&[Cmd::tlbi_nh_va(FIXTURE_ASID, IOVA, false)]);

    // Retire, invalidate, then trim and reuse: the order which makes the cache safe.
    seq_check!(map(&mut f));
    unmap_and_retire();
    seq_check!(invalidate(&mut f));
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 1);
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, l3_page, 1);
    seq_check!(f.expect_no_hazard("retire, invalidate, trim, reuse"));

    // Trimmed before the invalidation, though nothing was freed. Another cache may be trimmed or
    // reuse an unrelated page meanwhile: that is another address space's, which another thread
    // may be in the middle of unmapping from.
    seq_check!(map(&mut f));
    unmap_and_retire();
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 2);
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, SmmuEnv::paddr_to_page(other), 2);
    seq_check!(!f.hw.has_hazard());
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 1);
    seq_check!(f.hw.hazards_contain("Page cache trimmed while 1 retired"));
    f.hw.clear_hazard();
    // Taken back out before the invalidation.
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, l3_page, 1);
    seq_check!(f.hw.hazards_contain("taken out of the page cache for reuse"));
    f.hw.clear_hazard();
    // Never invalidated at all.
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("retired, never invalidated", "were never invalidated"));
    seq_check!(invalidate(&mut f));
    true
}

// Not a test of the hardware model: `utils::poll_until` against the host's clock, which moves
// 100 ns each time it is read and by `delay_ns` (50 us doubling up to 1 ms) on each backoff sleep.
fn poll_until_spins_yields_and_times_out() -> bool {
    // Done at once, or soon: no waiting to speak of.
    let start = SmmuEnv::monotonic_ns();
    seq_check!(poll_until(|| true));
    let mut polls = 0;
    seq_check!(poll_until(|| {
        polls += 1;
        polls == 50
    }));
    seq_check!(SmmuEnv::monotonic_ns() - start < POLL_SPIN_NS);

    // Never done: it gives up after the time limit, and not before. The last poll is the only
    // one made after the whole limit had elapsed.
    let start = SmmuEnv::monotonic_ns();
    let mut polls = 0u32;
    let mut polled_at = [0i64; 2];
    seq_check!(!poll_until(|| {
        polls += 1;
        polled_at = [polled_at[1], SmmuEnv::monotonic_ns() - start];
        false
    }));
    seq_check!(polled_at[0] < POLL_TIMEOUT_NS);
    seq_check!(polled_at[1] >= POLL_TIMEOUT_NS);
    // It spun for about the spinning time (a few hundred polls at 200 ns each), then backed off
    // from 50 us up to 1 ms at a time for the rest: ~10.5k polls, not fifty million spins.
    seq_check!(polls > 10_000 && polls < 11_000);

    // Done only once the limit has passed, as it would look to a thread which was not scheduled
    // for all that time: the last poll sees it, and that is success.
    let start = SmmuEnv::monotonic_ns();
    seq_check!(poll_until(|| SmmuEnv::monotonic_ns() - start >= POLL_TIMEOUT_NS));
    true
}

// Not a test of the hardware model: `utils::LogLimiter`.
fn log_limiter_allows_a_burst_then_one_a_second() -> bool {
    const SECOND: i64 = LogLimiter::INTERVAL_NS;
    let burst = LogLimiter::BURST as i64;
    let mut limiter = LogLimiter::new();
    let t0 = 5 * SECOND;
    // The whole burst at once, and then nothing.
    for i in 0..burst {
        seq_check_eq!(limiter.allow(t0 + i), Some(0));
    }
    for i in 0..7 {
        seq_check_eq!(limiter.allow(t0 + burst + i), None);
    }
    // Nothing more within the first second; one after it, which reports what was dropped.
    seq_check_eq!(limiter.allow(t0 + SECOND - 1), None);
    seq_check_eq!(limiter.allow(t0 + SECOND), Some(8));
    seq_check_eq!(limiter.allow(t0 + SECOND + 1), None);
    // A steady flood gets one a second, however often it asks.
    let mut allowed = 0;
    let mut last_allowed = 0;
    for ms in 0..10_000 {
        let now = t0 + SECOND + 2 + ms * (SECOND / 1000);
        if limiter.allow(now).is_some() {
            allowed += 1;
            last_allowed = now;
        }
    }
    seq_check_eq!(allowed, 9);
    // Left alone, the allowance builds back up, a second at a time, to the whole burst and no
    // further.
    let t1 = last_allowed + 30 * SECOND + SECOND / 2;
    let mut allowed = 0;
    while limiter.allow(t1).is_some() {
        allowed += 1;
    }
    seq_check_eq!(allowed, 30);
    let t2 = t1 + 100_000 * SECOND;
    let mut allowed = 0;
    while limiter.allow(t2).is_some() {
        allowed += 1;
    }
    seq_check_eq!(allowed, burst);
    true
}

fn detector_uninitialized_ste() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    // What the PMM mock fills fresh pages with: V == 1 and a reserved Config. The hardware
    // quietly aborts, which looks just like the entry the driver should have written.
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::from_value(0xa5a5_a5a5_a5a5_a5a5)));
    seq_check_eq!(f.translate(FIXTURE_SID).fault, DmaFaultType::UnmappedStream);
    seq_check!(f.expect_hazard("uninitialized STE", "reserved Config"));
    // With SMMU_IDR1.ATTR_PERMS_OVR == 0, non-zero INSTCFG/PRIVCFG bits [51:48] in dw[1] are
    // reserved.
    drop(f);
    let Some(mut f) =
        RawFixture::new(SimV3Config { attr_perms_ovr: false, ..SimV3Config::default() })
    else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[1], HwStructKind::StreamEntry, 0b10u64 << 48);
    clean_dwords(&ste[1..2]);
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::bypass()));
    let _ = f.translate(FIXTURE_SID);
    seq_check!(f.expect_hazard(
        "PRIVCFG without ATTR_PERMS_OVR",
        "reserved without SMMU_IDR1.ATTR_PERMS_OVR",
    ));
    true
}

fn detector_ste_attr_types_without_ovr() -> bool {
    let cases: &[(&str, fn(&mut SteDw1))] = &[
        ("ALLOCCFG[3] without ATTR_TYPES_OVR", |dw1| {
            dw1.set_alloccfg(0b1000);
        }),
        ("MemAttr[2:0] without ATTR_TYPES_OVR", |dw1| {
            dw1.set_memattr(0b0001);
        }),
    ];
    for &(label, mutate) in cases {
        let Some(mut f) =
            RawFixture::new(SimV3Config { attr_types_ovr: false, ..SimV3Config::default() })
        else {
            return false;
        };
        let mut cr0 = Cr0::from_value(0);
        cr0.set_cmdqen(1).set_eventqen(1);
        f.write_cr0(cr0);
        seq_check!(f.add_leaf(FIXTURE_SID));
        let mut bad_dw1 = SteDw1::driver_constant(false, true, false);
        mutate(&mut bad_dw1);
        let ste = f.ste(FIXTURE_SID);
        store_dw(&ste[1], HwStructKind::StreamEntry, bad_dw1.reg_value());
        clean_dwords(&ste[1..2]);
        seq_check!(f.sync(&[Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()]));
        cr0.set_smmuen(1);
        f.write_cr0(cr0);
        let _ = f.translate(FIXTURE_SID);
        seq_check_eq!(f.hw.hazard_count(), 1);
        seq_check!(f.expect_hazard(label, "which are reserved without SMMU_IDR1.ATTR_TYPES_OVR",));
    }
    true
}

fn detector_ats_without_atschk() -> bool {
    // The fixture enables the SMMU with only CMDQEN, EVENTQEN and SMMUEN set.
    let Some(mut f) = RawFixture::new(SimV3Config { ats: true, ..SimV3Config::default() }) else {
        return false;
    };
    seq_check!(f.expect_hazard("ATS unchecked", "ATSCHK == 0"));
    true
}

/// RAII guard that clears the host-mock `GICD_SETSPI_NSR` doorbell override on every exit path.
struct DoorbellGuard;

impl DoorbellGuard {
    fn set(addr: Option<u64>) -> Self {
        SmmuEnv::host_set_msi_setspi_doorbell_paddr(addr);
        Self
    }
}

impl Drop for DoorbellGuard {
    fn drop(&mut self) {
        SmmuEnv::host_set_msi_setspi_doorbell_paddr(None);
    }
}

/// RAII guard that unregisters a host-mock interrupt handler on every exit path (normal return,
/// early `seq_check!` return, or panic unwind), ensuring stack cookies outlive registrations.
struct IrqRegistrationGuard(u32);

impl Drop for IrqRegistrationGuard {
    fn drop(&mut self) {
        let _ = SmmuEnv::unregister_int_handler(self.0);
    }
}

fn detector_msi_address_left_set() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config { msi: true, ..SimV3Config::default() }) else {
        return false;
    };
    let mut both = IrqCtrl::from_value(0);
    both.set_eventq_irqen(1).set_gerror_irqen(1);

    // Cleared first: nothing to report.
    GerrorIrqCfg0::from_value(0).write_to(&f.page0);
    EventqIrqCfg0::from_value(0).write_to(&f.page0);
    f.write_irq_ctrl(both);
    seq_check!(f.expect_no_hazard("MSI addresses cleared"));
    // They may not be changed while their interrupt is enabled.
    EventqIrqCfg0::from_value(0).write_to(&f.page0);
    seq_check!(
        f.expect_hazard("MSI address while enabled", "while the event queue interrupt is enabled")
    );
    drop(f);

    // Left as they were at reset.
    let Some(mut f) = RawFixture::new(SimV3Config { msi: true, ..SimV3Config::default() }) else {
        return false;
    };
    f.write_irq_ctrl(both);
    seq_check!(f.hw.hazards_contain("global error interrupt was enabled"));
    seq_check!(f.expect_hazard("MSI address left set", "event queue interrupt was enabled"));
    true
}

fn detector_msi_cfg_guarded_and_validated() -> bool {
    const DOORBELL: u64 = 0x0588_0040;
    let mut both = IrqCtrl::from_value(0);
    both.set_eventq_irqen(1).set_gerror_irqen(1);

    // Properly programmed CFG0..2 targeting the platform doorbell with Device-nGnRnE is clean,
    // while writing CFG1 or CFG2 after enabling IRQ_CTRL is flagged.
    let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
    let Some(mut f) = RawFixture::new(SimV3Config {
        msi: true,
        wired_irqs: false,
        oas: 2,
        ..SimV3Config::default()
    }) else {
        return false;
    };
    GerrorIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    GerrorIrqCfg1::from_value(0).set_data(DEFAULT_V3_MODEL_GERROR_IRQ).write_to(&f.page0);
    GerrorIrqCfg2::from_value(0).set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE).write_to(&f.page0);
    EventqIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    EventqIrqCfg1::from_value(0).set_data(DEFAULT_V3_MODEL_EVENTQ_IRQ).write_to(&f.page0);
    EventqIrqCfg2::from_value(0).set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE).write_to(&f.page0);
    f.write_irq_ctrl(both);
    seq_check!(f.expect_no_hazard("valid MSI CFG0..2 setup"));

    EventqIrqCfg1::from_value(0).set_data(832).write_to(&f.page0);
    seq_check!(f.expect_hazard("EVENTQ_IRQ_CFG1 while enabled", "SMMU_EVENTQ_IRQ_CFG1 written"));
    EventqIrqCfg2::from_value(0).write_to(&f.page0);
    seq_check!(f.expect_hazard("EVENTQ_IRQ_CFG2 while enabled", "SMMU_EVENTQ_IRQ_CFG2 written"));
    GerrorIrqCfg1::from_value(0).set_data(833).write_to(&f.page0);
    seq_check!(f.expect_hazard("GERROR_IRQ_CFG1 while enabled", "SMMU_GERROR_IRQ_CFG1 written"));
    GerrorIrqCfg2::from_value(0).write_to(&f.page0);
    seq_check!(f.expect_hazard("GERROR_IRQ_CFG2 while enabled", "SMMU_GERROR_IRQ_CFG2 written"));

    // Disable IRQs, then verify RES0, OAS overflow, and non-Device MemAttr hazards.
    f.write_irq_ctrl(IrqCtrl::from_value(0));
    EventqIrqCfg0::from_value(DOORBELL | 1).write_to(&f.page0);
    seq_check!(f.expect_hazard("CFG0 RES0 bits", "non-zero RES0 bits"));
    // `oas = 2` is 40 bits: address bit 40 exceeds OAS.
    EventqIrqCfg0::from_value(1u64 << 40).write_to(&f.page0);
    seq_check!(f.expect_hazard("CFG0 exceeds OAS", "above SMMU_IDR5.OAS"));
    EventqIrqCfg2::from_value(1 << 8).write_to(&f.page0);
    seq_check!(f.expect_hazard("CFG2 RES0 bits", "non-zero RES0 bits"));

    EventqIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    EventqIrqCfg2::from_value(0).set_memattr(0xf).write_to(&f.page0);
    f.write_irq_ctrl(both);
    seq_check!(f.expect_hazard("CFG2 non-Device MemAttr", "does not specify a Device memory type"));
    drop(f);

    // Enabling `IRQ_CTRL` with `CFG0 == DOORBELL` before both `CFG1` and `CFG2` are programmed
    // is flagged (exercises both missing `CFG1` and missing `CFG2`).
    let Some(mut f) = RawFixture::new(SimV3Config {
        msi: true,
        wired_irqs: false,
        oas: 2,
        ..SimV3Config::default()
    }) else {
        return false;
    };
    GerrorIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    GerrorIrqCfg2::from_value(0).set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE).write_to(&f.page0);
    EventqIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    EventqIrqCfg1::from_value(0).set_data(DEFAULT_V3_MODEL_EVENTQ_IRQ).write_to(&f.page0);
    f.write_irq_ctrl(both);
    seq_check!(f.hw.hazards_contain("global error interrupt was enabled with MSI address"));
    seq_check!(f.hw.hazards_contain("event queue interrupt was enabled with MSI address"));
    seq_check!(f.expect_hazard("CFG0 without CFG1/CFG2", "before CFG1 and CFG2 were programmed"));
    true
}

fn detector_msi_delivery_and_abort_error() -> bool {
    const DOORBELL: u64 = 0x0588_0040;
    const CUSTOM_EVENTQ_VEC: u32 = 832;
    const CUSTOM_GERROR_VEC: u32 = 833;
    const GERROR_MSI_EVENTQ_ABT_BIT: u32 = 1 << 5;
    const GERROR_MSI_GERROR_ABT_BIT: u32 = 1 << 7;

    extern "C" fn bump_counter(cookie: *mut core::ffi::c_void) {
        // SAFETY: `cookie` points to the live `AtomicU64` on this test's stack while registered.
        unsafe { &*cookie.cast::<AtomicU64>() }.fetch_add(1, Ordering::Relaxed);
    }

    let mut both = IrqCtrl::from_value(0);
    both.set_eventq_irqen(1).set_gerror_irqen(1);

    let eventq_hits = AtomicU64::new(0);
    let gerror_hits = AtomicU64::new(0);

    let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
    let Some(mut f) =
        RawFixture::new(SimV3Config { msi: true, wired_irqs: false, ..SimV3Config::default() })
    else {
        return false;
    };
    let mut _irq_guards: [Option<IrqRegistrationGuard>; 2] = [None, None];
    // SAFETY: `eventq_hits` is a live, non-null, aligned, initialized `AtomicU64` with no `&mut`
    // aliasing; `bump_counter` is a non-unwinding `extern "C"` callback; and `_irq_guards` is
    // declared after `eventq_hits` and never forgotten, so `IrqRegistrationGuard::drop`
    // unregisters `CUSTOM_EVENTQ_VEC` infallibly in `host_env` before `eventq_hits` drops on every
    // exit path.
    let reg_eventq = unsafe {
        SmmuEnv::register_int_handler(
            CUSTOM_EVENTQ_VEC,
            (&raw const eventq_hits).cast_mut().cast(),
            bump_counter,
        )
    };
    seq_check_eq!(reg_eventq, Ok(()));
    _irq_guards[0] = Some(IrqRegistrationGuard(CUSTOM_EVENTQ_VEC));
    // SAFETY: Same preconditions for `gerror_hits` and `CUSTOM_GERROR_VEC`: live, non-null,
    // aligned, initialized `AtomicU64` with no `&mut` aliasing, non-unwinding `bump_counter`, and
    // unforgotten `_irq_guards[1]` unregistering infallibly in `host_env` before `gerror_hits`
    // drops.
    let reg_gerror = unsafe {
        SmmuEnv::register_int_handler(
            CUSTOM_GERROR_VEC,
            (&raw const gerror_hits).cast_mut().cast(),
            bump_counter,
        )
    };
    seq_check_eq!(reg_gerror, Ok(()));
    _irq_guards[1] = Some(IrqRegistrationGuard(CUSTOM_GERROR_VEC));
    seq_check_eq!(SmmuEnv::unmask_interrupt(CUSTOM_EVENTQ_VEC), Ok(()));
    seq_check_eq!(SmmuEnv::unmask_interrupt(CUSTOM_GERROR_VEC), Ok(()));

    // With `wired_irqs == false` and `CFG0 == 0`, an event raises no interrupt at all.
    GerrorIrqCfg0::from_value(0).write_to(&f.page0);
    EventqIrqCfg0::from_value(0).write_to(&f.page0);
    f.write_irq_ctrl(both);
    f.hw.inject_event(FIXTURE_SID, EVT_F_TRANSLATION as u64);
    let serviced = f.hw.service_pending_interrupts();
    seq_check!(!serviced.eventq);
    seq_check_eq!(eventq_hits.load(Ordering::Relaxed), 0);
    // Drain the event queue so it becomes empty again.
    let mut drained = [super::structures::EventRecord::default(); 4];
    seq_check_eq!(f.evtq.pop_batch(&mut drained), 1);
    f.evtq.commit();

    // Now program CFG0..2 targeting `DOORBELL` with custom SPI vectors: MSI delivers directly to
    // `CUSTOM_EVENTQ_VEC` and `CUSTOM_GERROR_VEC`.
    f.write_irq_ctrl(IrqCtrl::from_value(0));
    GerrorIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    GerrorIrqCfg1::from_value(0).set_data(CUSTOM_GERROR_VEC).write_to(&f.page0);
    GerrorIrqCfg2::from_value(0).set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE).write_to(&f.page0);
    EventqIrqCfg0::from_value(0).set_addr(DOORBELL >> 2).write_to(&f.page0);
    EventqIrqCfg1::from_value(0).set_data(CUSTOM_EVENTQ_VEC).write_to(&f.page0);
    EventqIrqCfg2::from_value(0).set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE).write_to(&f.page0);
    f.write_irq_ctrl(both);
    seq_check!(f.expect_no_hazard("valid MSI programming"));

    f.hw.inject_event(FIXTURE_SID, EVT_F_TRANSLATION as u64);
    let serviced = f.hw.service_pending_interrupts();
    // `bump_counter` does not pop `EVENTQ`, so the model records the expected non-empty hazard.
    seq_check!(serviced.eventq);
    seq_check_eq!(eventq_hits.load(Ordering::Relaxed), 1);
    seq_check!(f.expect_hazard("stub handler left EVENTQ non-empty", "queue not empty"));
    seq_check_eq!(f.evtq.pop_batch(&mut drained), 1);
    f.evtq.commit();

    f.hw.inject_global_error(2);
    let serviced = f.hw.service_pending_interrupts();
    seq_check!(serviced.gerror);
    seq_check_eq!(gerror_hits.load(Ordering::Relaxed), 1);

    // If the target address no longer matches the platform doorbell, MSI writes abort and toggle
    // `GERROR.MSI_EVENTQ_ABT_ERR` (bit 5) and `GERROR.MSI_GERROR_ABT_ERR` (bit 7).
    SmmuEnv::host_set_msi_setspi_doorbell_paddr(Some(0x0588_0080));
    f.hw.inject_event(FIXTURE_SID, EVT_F_TRANSLATION as u64);
    seq_check_eq!(f.hw.active_gerrors() & GERROR_MSI_EVENTQ_ABT_BIT, GERROR_MSI_EVENTQ_ABT_BIT);
    seq_check_eq!(f.hw.active_gerrors() & GERROR_MSI_GERROR_ABT_BIT, GERROR_MSI_GERROR_ABT_BIT);
    let serviced = f.hw.service_pending_interrupts();
    seq_check!(!serviced.eventq);
    seq_check!(!serviced.gerror);

    true
}

fn detector_enabled_with_unknown_caches() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.expect_no_hazard("caches emptied before enabling"));
    // Reset the hardware under the fixture and enable it again without emptying its caches.
    f.write_cr0(Cr0::from_value(0));
    f.hw.forget_cache_initialization();
    let mut cr0 = Cr0::from_value(0);
    cr0.set_cmdqen(1).set_eventqen(1).set_smmuen(1);
    f.write_cr0(cr0);
    seq_check!(f.hw.hazards_contain("without a completed CMD_CFGI_ALL"));
    seq_check!(f.expect_hazard("TLB not emptied", "without a completed all-entries TLB"));
    true
}

fn detector_invalidation_issued_before_store() -> bool {
    // Hardware which runs a command the moment it is published. An invalidation published
    // before the store it is meant to cover then covers nothing.
    let cfg = SimV3Config { eager_cmds: true, ..SimV3Config::default() };
    let Some(mut f) = RawFixture::new(cfg) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    seq_check!(f.cmdq.issue([Cmd::cfgi_ste(FIXTURE_SID, true)], false).is_ok());
    // Even with eager command consumption, a CFGI without a following CMD_SYNC is flagged at
    // quiescence.
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("eager CFGI without sync", "without a following CMD_SYNC"));
    let ste = f.ste(FIXTURE_SID);
    store_dw(&ste[0], HwStructKind::StreamEntry, SteDw0::bypass().reg_value());
    clean_dwords(&ste[..1]);
    seq_check!(f.sync(&[]));
    seq_check!(!f.hw.verify_quiescent());
    seq_check!(f.expect_hazard("invalidation before store", "Stale stream table entry"));
    // In the right order it is clean on the same hardware, once the change above has been
    // invalidated after all.
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    seq_check!(f.set_ste(FIXTURE_SID, SteDw0::quiet_abort()));
    seq_check!(f.expect_no_hazard("store then invalidation"));
    true
}

fn detector_command_not_cleaned() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    // Write a command into the next free entry and publish it without cleaning it.
    let prod = CmdqProd::read_from(&f.page0).wr();
    let index = (prod & ((1 << f.cmdq.log2size()) - 1)) as usize;
    // SAFETY: The queue page belongs to `f.cmdq`, which is live.
    let entries = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(f.cmdq.paddr())) };
    let cmd = Cmd::sync();
    store_dw(&entries[index * 2], HwStructKind::Command, cmd.dw0.reg_value());
    store_dw(&entries[index * 2 + 1], HwStructKind::Command, cmd.dw1.reg_value());
    let mut reg = CmdqProd::from_value(0);
    reg.set_wr(prod + 1);
    reg.write_to(&f.page0);
    seq_check!(f.expect_hazard("command not cleaned", "before it was cleaned"));
    true
}

fn detector_published_without_barrier() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.add_leaf(FIXTURE_SID));
    seq_check!(f.expect_no_hazard("commands issued through the queue"));
    // Write a command into the queue by hand and publish it. It is stored and cleaned, but no
    // explicit barrier separates that from the register write.
    let prod = CmdqProd::read_from(&f.page0).wr();
    let cmd = Cmd::sync();
    // SAFETY: The queue's page is live for as long as the fixture's `CommandQueue` is.
    let queue = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(f.cmdq.paddr())) };
    let entry = &queue[(prod as usize) * 2..(prod as usize) * 2 + 2];
    store_dw(&entry[0], HwStructKind::Command, cmd.dw0.reg_value());
    store_dw(&entry[1], HwStructKind::Command, cmd.dw1.reg_value());
    clean_dwords(entry);
    let mut next = CmdqProd::from_value(0);
    next.set_wr(prod + 1);
    next.write_to(&f.page0);
    seq_check!(f.expect_hazard("published without a barrier", "SMMU_CMDQ_PROD written"));

    // An enable written straight after preparing memory, likewise.
    f.write_cr0(Cr0::from_value(0));
    let ste = f.ste(FIXTURE_SID);
    clean_dwords(&ste[..1]);
    let mut cr0 = Cr0::from_value(0);
    cr0.set_cmdqen(1);
    cr0.write_to(&f.page0);
    seq_check!(f.expect_hazard("enabled without a barrier", "SMMU_CR0 enable written"));
    true
}

fn detector_guarded_register_written_while_enabled() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    f.table.base_reg().write_to(&f.page0);
    seq_check!(f.expect_hazard("STRTAB_BASE while enabled", "while SMMUEN is set"));
    f.table.cfg_reg().write_to(&f.page0);
    seq_check!(f.expect_hazard("STRTAB_BASE_CFG while enabled", "while SMMUEN is set"));
    EventqProd::from_value(0).write_to(&f.page1);
    seq_check!(f.expect_hazard("EVENTQ_PROD while enabled", "while the event queue is enabled"));
    true
}

fn detector_enable_used_before_acknowledged() -> bool {
    let cfg = SimV3Config { ack_polls: 3, ..SimV3Config::default() };
    let Some(mut f) = RawFixture::new(cfg) else {
        return false;
    };
    f.write_cr0(Cr0::from_value(0));
    // Enable the command queue and use it at once, without waiting for the acknowledgment.
    let mut cr0 = Cr0::from_value(0);
    cr0.set_cmdqen(1);
    cr0.write_to(&f.page0);
    let mut prod = CmdqProd::read_from(&f.page0);
    prod.write_to(&f.page0);
    seq_check!(f.expect_hazard("CMDQEN not acknowledged", "was observed in SMMU_CR0ACK"));
    true
}

fn detector_illegal_command() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let bad = Cmd { dw0: CmdDw0::from_value(0xfe), dw1: CmdDw1::from_value(0) };
    let Err(err) = f.cmdq.issue([bad], true) else {
        return false;
    };
    seq_check_eq!(err.code, CMDQ_ERR_ILL);
    seq_check_eq!(err.cmd, bad);
    // A range of one page with no level hint is a reserved encoding.
    drop(f);
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.sync(&[Cmd::tlbi_nh_va_range(1, 0x20_0000, 1, 0, false)]));
    let Err(err) = f.cmdq.issue([Cmd::tlbi_nh_va_range(1, 0x20_0000, 0, 0, false)], true) else {
        return false;
    };
    seq_check_eq!(err.code, CMDQ_ERR_ILL);
    // Range invalidation is illegal on hardware without it.
    drop(f);
    let cfg = SimV3Config { range_inval: false, ..SimV3Config::default() };
    let Some(mut f) = RawFixture::new(cfg) else {
        return false;
    };
    let ranged = Cmd::tlbi_nh_va_range(1, 0x20_0000, 2, 0, false);
    let Err(err) = f.cmdq.issue([ranged], true) else {
        return false;
    };
    seq_check_eq!(err.code, CMDQ_ERR_ILL);
    true
}

fn detector_command_queue_wrap_and_full() -> bool {
    // A queue of four entries, consumed one command per poll: every batch below fills it and
    // wraps it several times.
    let cfg = SimV3Config { cmdqs: 2, cons_step: 1, ..SimV3Config::default() };
    let Some(mut f) = RawFixture::new(cfg) else {
        return false;
    };
    seq_check_eq!(f.cmdq.log2size(), 2);
    let before = f.hw.cmd_count();
    let syncs = f.hw.sync_count();
    for round in 0..5u64 {
        let cmds =
            (0..23u64).map(|i| Cmd::tlbi_nh_va(7, 0x40_0000 + (round * 23 + i) * 0x1000, true));
        seq_check!(f.cmdq.issue(cmds, true).is_ok());
    }
    seq_check_eq!(f.hw.cmd_count() - before, 5 * 24);
    seq_check_eq!(f.hw.sync_count() - syncs, 5);
    seq_check!(f.expect_no_hazard("queue wrap"));
    true
}

fn detector_event_queue(coherent: bool) -> bool {
    // A small event queue (eight records), so that it can be overflowed.
    let cfg = SimV3Config { coherent, eventqs: 3, ..SimV3Config::default() };
    let Some(mut f) = RawFixture::new(cfg) else {
        return false;
    };
    seq_check!(f.evtq.pop().is_none());
    seq_check!(f.setup_stage1().is_some());

    // A write to an unmapped address: F_TRANSLATION, write, data, at that address.
    let (res, _) = f.hw.device_access(FIXTURE_SID, 0x7654_3000, IOMMU_FLAG_PERM_WRITE);
    seq_check_eq!(res.fault, DmaFaultType::TranslationFault);
    seq_check_eq!(f.hw.events_recorded(), 1);
    let Some(record) = f.evtq.pop() else {
        return false;
    };
    seq_check_eq!(record.code(), EVT_F_TRANSLATION);
    seq_check_eq!(record.stream_id(), FIXTURE_SID);
    seq_check_eq!(record.input_addr(), 0x7654_3000);
    seq_check!(!record.syndrome().rnw());
    seq_check!(!record.syndrome().ind());
    seq_check!(record.is_translation_fault());
    seq_check!(f.evtq.pop().is_none());
    f.evtq.commit();
    seq_check!(!f.evtq.take_overflow());

    // Twelve more faults into a queue of eight: eight are recorded, four are lost, and the
    // overflow is reported once and acknowledged.
    for i in 0..12u64 {
        let _ = f.hw.device_access(FIXTURE_SID, 0x1000_0000 + i * PAGE_SIZE, IOMMU_FLAG_PERM_READ);
    }
    seq_check_eq!(f.hw.events_recorded(), 9);
    seq_check_eq!(f.hw.events_dropped(), 4);
    let mut popped = 0u64;
    while let Some(record) = f.evtq.pop() {
        seq_check_eq!(record.input_addr(), 0x1000_0000 + popped * PAGE_SIZE);
        seq_check!(record.syndrome().rnw());
        popped += 1;
    }
    seq_check_eq!(popped, 8);
    f.evtq.commit();
    seq_check!(f.evtq.take_overflow());
    seq_check!(!f.evtq.take_overflow());

    // With the overflow acknowledged and room in the queue, recording resumes, across the
    // queue's wrap point.
    let _ = f.hw.device_access(FIXTURE_SID, 0x2000_0000, IOMMU_FLAG_PERM_READ);
    let Some(record) = f.evtq.pop() else {
        return false;
    };
    seq_check_eq!(record.input_addr(), 0x2000_0000);
    f.evtq.commit();
    seq_check!(!f.evtq.take_overflow());

    // A descriptor which no longer records faults produces no event.
    let (cd, _) = f.cd(FIXTURE_CTX);
    store_dw(
        &cd[0],
        HwStructKind::ContextDesc,
        CdDw0::stage1(FIXTURE_ASID, IPS_48, 16, false).reg_value(),
    );
    clean_dwords(&cd[..1]);
    seq_check!(f.sync(&[Cmd::cfgi_ste(FIXTURE_SID, true)]));
    let recorded = f.hw.events_recorded();
    let (res, _) = f.hw.device_access(FIXTURE_SID, 0x3000_0000, IOMMU_FLAG_PERM_READ);
    seq_check_eq!(res.fault, DmaFaultType::TranslationFault);
    seq_check_eq!(f.hw.events_recorded(), recorded);
    seq_check!(f.evtq.pop().is_none());
    seq_check!(f.expect_no_hazard("event queue"));
    true
}

fn detector_register_access_without_power() -> bool {
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    seq_check!(f.expect_no_hazard("powered"));
    f.write_cr0(Cr0::from_value(0));
    f.hw.power_off();
    seq_check!(f.expect_no_hazard("power removed"));
    let _ = Cr0::read_from(&f.page0);
    seq_check!(f.expect_hazard("read without power", "was read while the SMMU had no power"));
    Cr0::from_value(0).write_to(&f.page0);
    seq_check!(f.expect_hazard("write without power", "was written while the SMMU had no power"));
    seq_check_eq!(f.hw.off_access_count(), 2);
    // Its queues are gone with its power; nothing is left for the fixture to disable.
    f.hw.power_on();
    true
}

fn detector_bypass_after_power_cycle() -> bool {
    // An SMMU which resets to bypass, with a handoff stream. At boot the driver may leave such
    // an SMMU bypassing while it is disabled. After a power cycle nothing is running which has
    // to be kept running, and the first thing done to the hardware must close the bypass.
    let Some(mut f) = RawFixture::new(SimV3Config::default()) else {
        return false;
    };
    let mut policy = SimV3Policy { enforced: true, ..SimV3Policy::default() };
    policy.handoff[0] = 0x20;
    policy.handoff_count = 1;
    f.hw.set_policy(Some(policy));
    f.write_cr0(Cr0::from_value(0));
    seq_check!(f.expect_no_hazard("disabled with GBPA abort"));
    f.hw.power_off();
    f.hw.power_on();
    seq_check_eq!(f.hw.read_gbpa(), 0);
    seq_check!(f.expect_no_hazard("reset to bypass, before the driver has done anything"));

    // Correct: GBPA first.
    f.write_gbpa(true);
    f.write_cr0(Cr0::from_value(0));
    seq_check!(f.expect_no_hazard("safed first"));
    seq_check_eq!(f.hw.first_write_since_power_on(), Some(0x44));
    seq_check_eq!(f.hw.accesses_before_safe(), 0);

    // Wrong: something else first.
    f.hw.power_off();
    f.hw.power_on();
    f.write_cr0(Cr0::from_value(0));
    seq_check!(f.expect_hazard("CR0 written while bypassing", "every stream bypasses"));
    seq_check_eq!(f.hw.first_write_since_power_on(), Some(0x20));
    seq_check!(f.hw.accesses_before_safe() != 0);
    f.write_gbpa(true);
    true
}

fn detector_stale_caches_after_disable() -> bool {
    // Clearing SMMUEN invalidates nothing, and from then on nobody keeps the caches up to date.
    // Enabling again without emptying them is reported, with or without a loss of power between.
    for power_cycle in [false, true] {
        let Some(mut f) =
            RawFixture::new(SimV3Config { reset_gbpa_abort: true, ..SimV3Config::default() })
        else {
            return false;
        };
        let mut cr0 = Cr0::from_value(0);
        f.write_cr0(cr0);
        if power_cycle {
            f.hw.power_off();
            f.hw.power_on();
            f.write_gbpa(true);
            f.table.base_reg().write_to(&f.page0);
            f.table.cfg_reg().write_to(&f.page0);
            f.cmdq.program();
            f.evtq.program();
        }
        cr0.set_cmdqen(1);
        f.write_cr0(cr0);
        // Only the configuration caches are emptied.
        seq_check!(f.sync(&[Cmd::cfgi_all()]));
        cr0.set_eventqen(1).set_smmuen(1);
        f.write_cr0(cr0);
        seq_check!(!f.hw.hazards_contain("without a completed CMD_CFGI_ALL"));
        seq_check!(f.expect_hazard("TLB not emptied", "without a completed all-entries TLB"));

        // Both emptied: clean.
        f.write_cr0(Cr0::from_value(0));
        cr0 = Cr0::from_value(0);
        cr0.set_cmdqen(1);
        f.write_cr0(cr0);
        seq_check!(f.sync(&[Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()]));
        cr0.set_eventqen(1).set_smmuen(1);
        f.write_cr0(cr0);
        seq_check!(f.expect_no_hazard("both emptied"));
    }
    true
}

// Not a test of the hardware model: the comparisons which decide what happens when hardware is
// not what the boot data said it would be, or not what it was before a power cycle. What follows
// from "worse" and from changed ID registers is a panic, which no test runs.
fn expected_capability_comparisons() -> bool {
    use crate::arm_smmu::v3::smmu::{
        ExpectedCaps, ExpectedMatch, HwCaps, IdRegs, IdsDifference, compare_expected_flag,
        compare_expected_sid_bits, compare_id_regs,
    };
    seq_check_eq!(compare_expected_sid_bits(12, 12), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_sid_bits(12, 16), ExpectedMatch::HardwareBetter);
    seq_check_eq!(compare_expected_sid_bits(12, 11), ExpectedMatch::HardwareWorse);
    // Beyond the 16 bits the driver uses, neither side counts: nobody was offered more of the
    // promise, and no more is used of the hardware.
    seq_check_eq!(compare_expected_sid_bits(20, 20), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_sid_bits(20, 32), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_sid_bits(20, 18), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_sid_bits(20, 16), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_sid_bits(20, 15), ExpectedMatch::HardwareWorse);
    seq_check_eq!(compare_expected_sid_bits(15, 20), ExpectedMatch::HardwareBetter);
    seq_check_eq!(compare_expected_flag(true, true), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_flag(false, false), ExpectedMatch::Equal);
    seq_check_eq!(compare_expected_flag(false, true), ExpectedMatch::HardwareBetter);
    seq_check_eq!(compare_expected_flag(true, false), ExpectedMatch::HardwareWorse);

    // Provisional capabilities: the driver's own limit and "cannot enforce" unless told.
    let none = HwCaps::provisional(ExpectedCaps::default());
    seq_check_eq!(none.sid_bits, 16);
    seq_check!(!none.forces_unprivileged && !none.asid16 && !none.range_inval);
    let told = HwCaps::provisional(ExpectedCaps { sid_bits: Some(9), attr_perms_ovr: Some(true) });
    seq_check_eq!(told.sid_bits, 9);
    seq_check!(told.forces_unprivileged);
    seq_check_eq!(
        HwCaps::provisional(ExpectedCaps { sid_bits: Some(32), attr_perms_ovr: None }).sid_bits,
        16
    );

    // ID registers are compared whole.
    let ids = IdRegs { idr0: 1, idr1: 2, idr3: 3, idr5: 4, aidr: 5 };
    seq_check!(ids == IdRegs { ..ids });
    for other in [
        IdRegs { idr0: 0, ..ids },
        IdRegs { idr1: 3, ..ids },
        IdRegs { idr3: 0, ..ids },
        IdRegs { idr5: 0, ..ids },
        IdRegs { aidr: 0, ..ids },
    ] {
        seq_check!(ids != other);
        seq_check_eq!(compare_id_regs(&ids, &other), IdsDifference::Other);
    }
    seq_check_eq!(compare_id_regs(&ids, &ids), IdsDifference::None);
    // `IDR0.STALL_MODEL` (bits [25:24]) is the one field which Secure state can change. A
    // difference in it alone is told apart, in both directions; with anything else, it is not.
    let stall = IdRegs { idr0: ids.idr0 | (1 << 24), ..ids };
    seq_check_eq!(compare_id_regs(&ids, &stall), IdsDifference::StallModelOnly);
    seq_check_eq!(compare_id_regs(&stall, &ids), IdsDifference::StallModelOnly);
    seq_check_eq!(
        compare_id_regs(&ids, &IdRegs { idr0: ids.idr0 | (2 << 24), ..ids }),
        IdsDifference::StallModelOnly
    );
    seq_check_eq!(compare_id_regs(&ids, &IdRegs { idr1: 7, ..stall }), IdsDifference::Other);
    seq_check_eq!(
        compare_id_regs(&ids, &IdRegs { idr0: stall.idr0 | (1 << 12), ..ids }),
        IdsDifference::Other
    );
    true
}

/// The SMMUv3 hardware model's detector self-tests, as `(name, test)` pairs. Each drives the
/// model directly, once correctly and once with a deliberate mistake, and checks that the
/// mistake is reported.
pub const V3_DETECTOR_SELF_TESTS: &[(&str, fn() -> bool)] = &[
    ("CorrectSetupIsClean", detector_correct_setup_is_clean),
    ("TwoDoublewordsOfReachableSte", detector_two_doublewords_of_reachable_ste),
    ("TransientSteValue", detector_transient_ste_value),
    ("SteStoredBeforeCd", detector_ste_stored_before_cd),
    ("StoreNeverCleaned", detector_store_never_cleaned),
    ("BypassInEnforcedMode", detector_bypass_in_enforced_mode),
    ("DisabledWithBypass", detector_disabled_with_bypass),
    ("SteChangeNotInvalidated", detector_ste_change_not_invalidated),
    ("CfgiWithoutSync", detector_cfgi_without_sync),
    ("SteStoreNotCleaned", detector_ste_store_not_cleaned),
    ("StePointsAtInvalidCd", detector_ste_points_at_invalid_cd),
    ("CdTornDownWhileReachable", detector_cd_torn_down_while_reachable),
    ("CdChangeNotInvalidated", detector_cd_change_not_invalidated),
    ("AsidNotFlushedAfterRetirement", detector_asid_not_flushed_after_retirement),
    ("NewLeafNotInvalidated", detector_new_leaf_not_invalidated),
    ("LeafFreedWhileReachable", detector_leaf_freed_while_reachable),
    ("GlobalLeafDescriptor", detector_global_leaf_descriptor),
    ("PinnedPageReleasedWhileMapped", detector_pinned_page_released_while_mapped),
    ("TableCacheOrdering", detector_table_cache_ordering),
    ("PollUntilSpinsYieldsAndTimesOut", poll_until_spins_yields_and_times_out),
    ("LogLimiterAllowsABurstThenOneASecond", log_limiter_allows_a_burst_then_one_a_second),
    ("UninitializedSte", detector_uninitialized_ste),
    ("SteAttrTypesWithoutOvr", detector_ste_attr_types_without_ovr),
    ("AtsWithoutAtschk", detector_ats_without_atschk),
    ("EnabledWithUnknownCaches", detector_enabled_with_unknown_caches),
    ("MsiAddressLeftSet", detector_msi_address_left_set),
    ("MsiCfgGuardedAndValidated", detector_msi_cfg_guarded_and_validated),
    ("MsiDeliveryAndAbortError", detector_msi_delivery_and_abort_error),
    ("InvalidationIssuedBeforeStore", detector_invalidation_issued_before_store),
    ("CommandNotCleaned", detector_command_not_cleaned),
    ("PublishedWithoutBarrier", detector_published_without_barrier),
    ("GuardedRegisterWrittenWhileEnabled", detector_guarded_register_written_while_enabled),
    ("EnableUsedBeforeAcknowledged", detector_enable_used_before_acknowledged),
    ("IllegalCommand", detector_illegal_command),
    ("CommandQueueWrapAndFull", detector_command_queue_wrap_and_full),
    ("EventQueueCoherent", || detector_event_queue(true)),
    ("EventQueueNonCoherent", || detector_event_queue(false)),
    ("RegisterAccessWithoutPower", detector_register_access_without_power),
    ("BypassAfterPowerCycle", detector_bypass_after_power_cycle),
    ("StaleCachesAfterDisable", detector_stale_caches_after_disable),
    ("ExpectedCapabilityComparisons", expected_capability_comparisons),
];

// ============================================================================
// Driver sequences
// ============================================================================

// Register values the driver programs at initialization (IHI 0070H.a section 6.3).

/// `SMMU_CR0`: `SMMUEN`, `EVENTQEN`, `CMDQEN`.
const EXPECT_CR0: u32 = 0b1101;
/// `SMMU_CR1`: tables and queues Inner Shareable, Write-Back cacheable.
const EXPECT_CR1: u32 = 0xd75;
/// `SMMU_CR2`: `PTM` only.
const EXPECT_CR2: u32 = 0x4;
/// `SMMU_IRQ_CTRL`: `EVENTQ_IRQEN` and `GERROR_IRQEN`.
const EXPECT_IRQ_CTRL: u32 = 0x5;
/// `SMMU_GBPA`: `ABORT`, and every attribute "use incoming" (`SHCFG == 0b01`, the rest zero). The
/// whole register: the driver must not build it from what the register read back as.
const EXPECT_GBPA: u32 = (1 << 20) | (0b01 << 12);

/// Checks what the driver programs into the hardware at initialization, in each mode.
pub fn run_v3_designed_init_and_global_config(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedInitAndGlobalConfig\n", sut.backend_name());
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().read_cr0(), EXPECT_CR0);
        seq_check_eq!(sut.hw().read_cr1(), EXPECT_CR1);
        seq_check_eq!(sut.hw().read_cr2(), EXPECT_CR2);
        seq_check_eq!(sut.hw().read_irq_ctrl(), EXPECT_IRQ_CTRL);
        // Once enabled, a later disable must not open a bypass.
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        // Two-level, SPLIT 6, covering all 12 stream ID bits of the default hardware.
        seq_check_eq!(sut.hw().read_strtab_base_cfg(), (1 << 16) | (6 << 6) | 12);
        // The caches were given a defined starting state before the SMMU was enabled.
        seq_check!(sut.hw().cfgi_count() >= 1);
        seq_check!(sut.tlb_sync_count() >= 1);
        seq_check!(sut.verify_invariants());

        // Every stream is aborted until a BTI is created for it.
        for sid in [0u32, 0x17, 0xfff] {
            seq_check_eq!(
                sut.translate_dma(u32::from(sid), 0x1000, IOMMU_FLAG_PERM_READ).fault,
                DmaFaultType::UnmappedStream
            );
        }
        seq_check_eq!(sut.hw().events_recorded(), 0);

        // The instance can be fetched once, and cannot be created twice. `SmmuV3::fetch` matches
        // `register_base` verbatim (no low-bit masking).
        {
            let bytes = (DEFAULT_V3_MODEL_MMIO_PHYS | 1).to_ne_bytes();
            seq_check!(matches!(SmmuV3::fetch(&bytes), Err(Status::NOT_FOUND)));
        }
        seq_check_eq!(sut.fetch_smmu(), Ok(true));
        seq_check_eq!(sut.fetch_smmu(), Err(Status::ALREADY_BOUND));
        sut.release_fetched_smmu();
        seq_check_eq!(sut.try_create_duplicate_smmu(), Err(Status::ALREADY_BOUND));

        sut.destroy_smmu();
        // Torn down: disabled again, and nothing left allocated.
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // Boot data with unknown `flags` bits is rejected without touching the hardware.
    {
        use zbi::{
            ArmSmmuIrqFlags, ArmSmmuV3Flags, DcfgArmSmmuIrq, DcfgArmSmmuV3Driver,
            KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS,
        };
        sut.reset_default("enforced");
        let valid = DcfgArmSmmuV3Driver {
            mmio_phys: DEFAULT_V3_MODEL_MMIO_PHYS,
            eventq_irq: DcfgArmSmmuIrq {
                num: DEFAULT_V3_MODEL_EVENTQ_IRQ,
                flags: ArmSmmuIrqFlags::RISING_EDGE,
            },
            gerror_irq: DcfgArmSmmuIrq {
                num: DEFAULT_V3_MODEL_GERROR_IRQ,
                flags: ArmSmmuIrqFlags::RISING_EDGE,
            },
            flags: ArmSmmuV3Flags::empty(),
            handoff_stream_id_cnt: 0,
            handoff_stream_ids: [0; KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS as usize],
            expected_stream_id_bits: 0,
            reserved: [0; 7],
        };
        let bad_flags =
            DcfgArmSmmuV3Driver { flags: ArmSmmuV3Flags::from_bits_retain(1 << 31), ..valid };
        sut.hw().activate();
        // SAFETY: Host test environment; `bad_flags` is rejected by early ZBI validation before
        // touching MMIO, and the simulated register frame is activated above.
        let res = unsafe { SmmuV3::create(&bad_flags) };
        sut.hw().deactivate();
        seq_check!(matches!(res, Err(Status::INVALID_ARGS)));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // Peripheral map covers Page 0, but stops short of the 128 KiB Page 0 + Page 1 aperture:
    // refused with `NO_RESOURCES` in active modes (touching no register), accepted with a warning
    // in `disabled` mode.
    {
        let short_frame =
            SimV3Config { mapped_mmio_size_override: Some(0x10000), ..SimV3Config::default() };
        for mode in ["enforced", "passthru"] {
            sut.reset_with_config(mode, short_frame);
            seq_check_eq!(sut.create_smmu(), Err(Status::NO_RESOURCES));
            seq_check_eq!(sut.hw().read_cr0(), 0);
            seq_check_eq!(sut.hw().cmd_count(), 0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_with_config("disabled", short_frame);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
    }

    // An interrupt controller which takes active-high and rising-edge only (a GIC) refuses an
    // SMMU interrupt described as active-low or falling-edge. The SMMU is then not created, and
    // nothing of the attempt is left behind. The same boot data with a controller which takes
    // it is fine.
    {
        use zbi::ArmSmmuIrqFlags;
        for flags in [ArmSmmuIrqFlags::ACTIVE_LOW, ArmSmmuIrqFlags::FALLING_EDGE] {
            sut.reset_default("enforced");
            sut.set_irq_flags(Some(flags));
            SmmuEnv::host_interrupt_mock_reject_low_polarity(true);
            let refused = sut.create_smmu();
            SmmuEnv::host_interrupt_mock_reject_low_polarity(false);
            seq_check_eq!(refused, Err(Status::NOT_SUPPORTED));
            seq_check_eq!(sut.hw().read_cr0(), 0);
            seq_check_eq!(sut.hw().cmd_count(), 0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            seq_check!(sut.verify_invariants());
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
        }
    }

    // Closing the handle ends the binding, and the SMMU can be bound again: by a component
    // which restarted, say. A BTI made meanwhile is not undone. It goes on working, and
    // whoever binds next cannot have another for its stream ID.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    let Ok(kept) = sut.create_bti(0x21) else {
        return false;
    };
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let Ok(pmt) = sut.bti_map_contiguous(kept, 0x9000_0000, 2, 0, 2 * PAGE_SIZE, rw, true) else {
        return false;
    };
    sut.release_fetched_smmu();
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    seq_check_eq!(sut.fetch_smmu(), Err(Status::ALREADY_BOUND));
    seq_check_eq!(sut.create_bti(0x21).err(), Some(Status::ALREADY_EXISTS));
    let Ok(other) = sut.create_bti(0x22) else {
        return false;
    };
    let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
        return false;
    };
    seq_check!(sut.translate_dma(0x21, addr.device_vaddr, rw).is_ok());
    seq_check!(sut.verify_invariants());
    sut.release_fetched_smmu();
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(kept);
    sut.drop_bti(other);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // Disabled: the hardware is left exactly as it was found, and user mode gets a stub;
    // descriptor length is still validated unconditionally even when disabled by default.
    sut.reset_default("disabled,0xb000000=enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check!(matches!(SmmuV3::fetch(&[0u8; 7]), Err(Status::INVALID_ARGS)));
    sut.destroy_smmu();

    sut.reset_default("disabled");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.hw().read_cr0(), 0);
    seq_check_eq!(sut.hw().read_cr1(), 0);
    seq_check_eq!(sut.hw().read_gbpa(), 0);
    seq_check_eq!(sut.hw().cmd_count(), 0);
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    seq_check_eq!(sut.fetch_smmu(), Ok(false));
    seq_check_eq!(
        sut.translate_dma(0x17, 0x1234_5000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::ok(0x1234_5000)
    );
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    true
}

/// Checks that hardware the driver cannot use is rejected, without touching it.
pub fn run_v3_designed_unsupported_hardware(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedUnsupportedHardware\n", sut.backend_name());
    let base = SimV3Config::default();
    let cases: &[(&str, SimV3Config)] = &[
        ("not SMMUv3", SimV3Config { arch_major: 1, ..base }),
        ("no stage 1", SimV3Config { s1p: false, ..base }),
        ("no AArch64 tables", SimV3Config { aa64: false, ..base }),
        ("no 4KB granule", SimV3Config { gran4k: false, ..base }),
        ("big-endian only", SimV3Config { ttendian: 0b11, ..base }),
        ("stall forced", SimV3Config { stall_model: 0b10, ..base }),
        ("tables preset", SimV3Config { tables_preset: true, ..base }),
        ("queues preset", SimV3Config { queues_preset: true, ..base }),
        ("no two-level table", SimV3Config { two_level: false, ..base }),
    ];
    for (what, cfg) in cases {
        sut.reset_with_config("enforced", *cfg);
        let res = sut.create_smmu();
        if res != Err(Status::NOT_SUPPORTED) {
            dprintf!(INFO, "MODEL SEQUENCE FAILURE: {}: create returned {:?}\n", what, res);
            return false;
        }
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // `IDR5.OAS` too narrow to address all system PMM RAM (or RAM above the driver's 48-bit
    // descriptor limit even when `IDR5.OAS` is 52 bits): refused in `enforced` and `passthru`
    // modes without touching hardware, accepted in `disabled` mode, and accepted when PMM RAM fits
    // within `1 << min(oas_bits, 48)`.
    let oas36 = SimV3Config { oas: 1, ..base };
    for mode in ["enforced", "passthru"] {
        sut.reset_with_config(mode, oas36);
        SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 37));
        let res = sut.create_smmu();
        SmmuEnv::host_set_max_ram_paddr_exclusive(None);
        seq_check_eq!(res, Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    sut.reset_with_config("disabled", oas36);
    SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 37));
    let res_disabled = sut.create_smmu();
    SmmuEnv::host_set_max_ram_paddr_exclusive(None);
    seq_check_eq!(res_disabled, Ok(()));
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    sut.reset_with_config("enforced", oas36);
    SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 36));
    let res_fit = sut.create_smmu();
    SmmuEnv::host_set_max_ram_paddr_exclusive(None);
    seq_check_eq!(res_fit, Ok(()));
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // `oas == 6` (52 bits) is still capped at 48 bits by 48-bit VMSAv8-64 descriptors.
    sut.reset_with_config("enforced", SimV3Config { oas: 6, ..base });
    SmmuEnv::host_set_max_ram_paddr_exclusive(Some((1u64 << 48) + PAGE_SIZE));
    let res52 = sut.create_smmu();
    SmmuEnv::host_set_max_ram_paddr_exclusive(None);
    seq_check_eq!(res52, Err(Status::NOT_SUPPORTED));
    seq_check_eq!(sut.hw().read_cr0(), 0);
    seq_check_eq!(sut.hw().cmd_count(), 0);
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// A scenario which only uses stream IDs below 32, so that it also fits a linear stream table:
// two BTIs, mappings in each, a leaked pin, a fault, and teardown.
fn run_small_scenario(sut: &mut RustSmmuV3Harness, mode: &str) -> bool {
    sut.reset_default(mode);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let enforced = mode == "enforced";
    const SID_A: u32 = 0x05;
    const SID_B: u32 = 0x1c;
    let (Ok(bti_a), Ok(bti_b)) = (sut.create_bti(SID_A as u64), sut.create_bti(SID_B as u64))
    else {
        return false;
    };
    seq_check_eq!(sut.create_bti(SID_A as u64), Err(Status::ALREADY_EXISTS));
    seq_check!(sut.verify_invariants());

    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let Ok(pmt_a) = sut.bti_map_contiguous(bti_a, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    // Large enough to be invalidated by ASID when it is unmapped, rather than page by page.
    let Ok(pmt_b) = sut.bti_map_contiguous(bti_b, 0xb000_0000, 300, 0, 300 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    let Ok(pmt_b2) = sut.bti_map_contiguous(
        bti_b,
        0xc000_0000,
        37,
        0,
        37 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        true,
    ) else {
        return false;
    };
    seq_check!(sut.verify_invariants());

    let Ok(addr_a) = sut.pmt_query_address(pmt_a, 0, PAGE_SIZE_USIZE) else {
        return false;
    };
    let iova = addr_a.device_vaddr + 0x1234;
    seq_check_eq!(
        sut.device_access(u32::from(SID_A), iova, rw),
        sut.spec_translate_dma(u32::from(SID_A), iova, rw)
    );
    if enforced {
        // Each BTI has its own address space.
        seq_check!(
            sut.context_for_stream(u32::from(SID_A)) != sut.context_for_stream(u32::from(SID_B))
        );
        seq_check!(sut.context_for_stream(u32::from(SID_A)).is_some());
    } else {
        seq_check!(sut.context_for_stream(u32::from(SID_A)).is_none());
    }

    sut.pmt_unpin_and_drop(pmt_b2);
    seq_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt_b);
    seq_check!(sut.verify_invariants());

    // Leak a pin: the BTI is quarantined until told otherwise.
    sut.pmt_leak_and_drop(pmt_a);
    seq_check!(sut.bti_in_fault_state(bti_a));
    seq_check!(!sut.bti_in_fault_state(bti_b));
    seq_check!(sut.verify_invariants());
    sut.bti_release_quarantine(bti_a);
    seq_check!(!sut.bti_in_fault_state(bti_a));
    seq_check!(sut.verify_invariants());

    // A device fault, where the stream can fault at all.
    seq_check_eq!(sut.inject_stream_fault(u32::from(SID_B)), enforced);
    seq_check_eq!(sut.bti_in_fault_state(bti_b), enforced);
    seq_check!(sut.verify_invariants());

    sut.drop_bti(bti_a);
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti_b);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Runs driver scenarios, including the sequences shared with SMMUv2, across the hardware
/// configurations which change what the driver does.
/// Calls `each` with the name and configuration of every simulated hardware variant, and with
/// whether the sequences shared with SMMUv2 fit it (they use stream IDs up to 0x11f). Stops and
/// returns `false` as soon as `each` does.
pub fn for_each_hardware_variant(mut each: impl FnMut(&str, SimV3Config, bool) -> bool) -> bool {
    let base = SimV3Config::default();
    let variants: &[(&str, SimV3Config, bool)] = &[
        ("default", base, true),
        // A linear stream table: one page, no level 1 descriptors.
        ("linear table", SimV3Config { sid_bits: 6, two_level: false, ..base }, false),
        ("linear table, 2-level capable", SimV3Config { sid_bits: 5, ..base }, false),
        // The largest table the host can allocate (one page of level 1 descriptors).
        ("15 stream ID bits", SimV3Config { sid_bits: 15, ..base }, true),
        ("8-bit ASIDs", SimV3Config { asid16: false, ..base }, true),
        // Every invalidation is issued page by page.
        ("no range invalidation", SimV3Config { range_inval: false, ..base }, true),
        // A sixteen entry queue consumed one command per poll: batches fill and wrap it.
        (
            "small slow command queue",
            SimV3Config { cmdqs: 4, cons_step: 1, range_inval: false, ..base },
            true,
        ),
        ("instant acknowledgments", SimV3Config { ack_polls: 0, cons_step: 64, ..base }, true),
        ("slow acknowledgments", SimV3Config { ack_polls: 9, ..base }, true),
        ("non-coherent", SimV3Config { coherent: false, ..base }, true),
        ("combined interrupt", SimV3Config { combined_irq: true, ..base }, true),
        ("stall and terminate models", SimV3Config { stall_model: 0b00, ..base }, true),
        ("left enabled by the bootloader", SimV3Config { boot_smmuen: true, ..base }, true),
        ("ATS", SimV3Config { ats: true, ..base }, true),
        // A command queue error from before the driver took over stops the queue until it is
        // acknowledged.
        ("stale command queue error", SimV3Config { boot_cmdq_err: true, ..base }, true),
        ("eager command consumption", SimV3Config { eager_cmds: true, ..base }, true),
        // The MSI addresses hold whatever reset or a bootloader left in them.
        ("MSI capable", SimV3Config { msi: true, ..base }, true),
        // Hardware which answers only after the driver has stopped spinning and started to yield.
        ("slow acknowledgments, past spinning", SimV3Config { ack_polls: 2500, ..base }, false),
        ("slow command queue, past spinning", SimV3Config { cons_idle_polls: 1500, ..base }, false),
        // Transactions keep the privilege their device presents, and STE attribute-type overrides
        // / broadcast TLB maintenance are absent (so STE.SHCFG and SMMU_CR2.PTM are RES0).
        (
            "no privilege/type override or BTM",
            SimV3Config { attr_perms_ovr: false, attr_types_ovr: false, btm: false, ..base },
            true,
        ),
        // SMMU_GBPA's attribute fields read as nothing which was written to them.
        ("GBPA fields read as UNKNOWN", SimV3Config { gbpa_attrs_unknown: true, ..base }, true),
    ];
    variants.iter().all(|(what, cfg, shared)| each(what, *cfg, *shared))
}

/// Exercises the SMMUv3 driver across each hardware capability variant.
pub fn run_v3_designed_hardware_variants(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedHardwareVariants\n", sut.backend_name());
    let base = SimV3Config::default();
    let ok = for_each_hardware_variant(|what, cfg, shared| {
        dprintf!(INFO, "[Backend: {}] hardware variant: {}\n", sut.backend_name(), what);
        sut.set_default_config(cfg);
        let mut ok = run_small_scenario(sut, "enforced") && run_small_scenario(sut, "passthru");
        if shared {
            // The sequences shared with SMMUv2 use stream IDs up to 0x11f.
            ok = ok
                && sequences::run_designed_bti_lifecycle_and_quarantine(sut)
                && sequences::run_designed_boundary_straddling_and_reclamation(sut)
                && sequences::run_randomized_mini_stress(
                    sut,
                    ArmSmmuMode::Enforced,
                    0x7633_0000 + cfg.sid_bits as u64,
                    60,
                )
                && sequences::run_randomized_mini_stress(
                    sut,
                    ArmSmmuMode::Passthru,
                    0x7633_1000 + cfg.cmdqs as u64,
                    60,
                );
        }
        if !ok {
            dprintf!(INFO, "MODEL SEQUENCE FAILURE: hardware variant \"{}\"\n", what);
        }
        ok
    });
    sut.set_default_config(base);
    ok
}

// ----------------------------------------------------------------------------
// Power
// ----------------------------------------------------------------------------

/// `SMMU_GBPA`'s offset.
const GBPA_OFFSET: u64 = 0x44;

// Checks that the registers hold what the driver programs, as after initialization.
fn check_programmed_registers(sut: &RustSmmuV3Harness) -> bool {
    seq_check_eq!(sut.hw().read_cr0(), EXPECT_CR0);
    seq_check_eq!(sut.hw().read_cr1(), EXPECT_CR1);
    seq_check_eq!(sut.hw().read_cr2(), EXPECT_CR2);
    seq_check_eq!(sut.hw().read_irq_ctrl(), EXPECT_IRQ_CTRL);
    seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
    true
}

/// Checks `prepare_power_off` and `reinit_after_power_on`: that the hardware aborts everything
/// from the one to the other, that nothing touches a register between them, that whatever was
/// done to a BTI meanwhile is what the hardware does afterwards, and that the first thing done
/// to hardware which has just been powered is to make it abort.
pub fn run_v3_designed_power_off_and_reinit(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedPowerOffAndReinit\n", sut.backend_name());
    const SID_A: u32 = 0x05;
    const SID_B: u32 = 0x1c;
    const SID_C: u32 = 0x41;
    const SID_HANDOFF: u32 = 0x20;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    for (mode, reset_gbpa_abort, power_removed) in [
        ("enforced", false, true),
        ("enforced", true, true),
        ("enforced", false, false),
        ("passthru", false, true),
        ("passthru", true, false),
    ] {
        let enforced = mode == "enforced";
        // (Where GBPA resets to abort, its other fields also read as nothing which was ever
        // written to them: the abort value must not be made from a read of the register.)
        sut.reset_with_config(
            mode,
            SimV3Config {
                reset_gbpa_abort,
                gbpa_attrs_unknown: reset_gbpa_abort,
                ..SimV3Config::default()
            },
        );
        seq_check_eq!(sut.create_smmu_with_handoff(&[SID_HANDOFF as u64]), Ok(()));
        let (Ok(bti_a), Ok(bti_b)) = (sut.create_bti(SID_A as u64), sut.create_bti(SID_B as u64))
        else {
            return false;
        };
        let Ok(pmt_a) = sut.bti_map_contiguous(bti_a, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        let Ok(pmt_b) =
            sut.bti_map_contiguous(bti_b, 0xb000_0000, 300, 0, 300 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        let Ok(pmt_b2) = sut.bti_map_contiguous(bti_b, 0xc000_0000, 8, 0, 8 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        let Ok(addr_a) = sut.pmt_query_address(pmt_a, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        let iova_a = addr_a.device_vaddr;
        seq_check!(sut.verify_invariants());
        seq_check!(sut.translate_dma(u32::from(SID_A), iova_a, rw).is_ok());
        seq_check_eq!(
            sut.translate_dma(u32::from(SID_HANDOFF), 0x5000, rw),
            DmaTranslationResult::ok(0x5000)
        );

        // Re-initializing hardware which was never prepared is refused, and changes nothing.
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::BAD_STATE));
        seq_check!(sut.verify_invariants());

        // Prepared: nothing gets through any more, handoff streams included.
        let syncs = sut.hw().sync_count();
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        seq_check!(sut.hw().sync_count() > syncs);
        // Translation was stopped first, with the queues still up; then every cache was
        // emptied, and a CMD_SYNC completed after that. Only then is nothing which began
        // before still in progress. (That no pinned page is released before then, by a BTI
        // whose commands are already being dropped, is for the model to report.)
        seq_check!(sut.hw().syncs_since_translation_stopped() >= 1);
        seq_check!(sut.hw().drained_since_translation_stopped());
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        seq_check!(sut.verify_invariants());
        for sid in [SID_A, SID_B, SID_C, SID_HANDOFF] {
            seq_check_eq!(
                sut.translate_dma(u32::from(sid), iova_a, rw).fault,
                DmaFaultType::UnmappedStream
            );
        }
        if power_removed {
            sut.hw_power_off();
        }
        let cmds = sut.hw().cmd_count();

        // A second request to prepare does nothing; the power may be gone already.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));

        // Everything a BTI's holder can do still works, and none of it touches a register:
        // unpin, pin, create and close a BTI, leak a pin and release the quarantine.
        sut.pmt_unpin_and_drop(pmt_b);
        let Ok(pmt_a2) =
            sut.bti_map_contiguous(bti_a, 0xd000_0000, 40, 0, 40 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        let Ok(bti_c) = sut.create_bti(SID_C as u64) else {
            return false;
        };
        let Ok(pmt_c) = sut.bti_map_contiguous(bti_c, 0xe000_0000, 2, 0, 2 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        sut.pmt_leak_and_drop(pmt_b2);
        seq_check!(sut.bti_in_fault_state(bti_b));
        sut.bti_release_quarantine(bti_b);
        seq_check!(!sut.bti_in_fault_state(bti_b));
        sut.pmt_unpin_and_drop(pmt_c);
        sut.drop_bti(bti_c);
        // Nor does an interrupt on one of its lines, or the console.
        sut.hw().fire_spurious_interrupts();
        if let Some(smmu) = sut.smmu_ref().cloned() {
            sut.hw().activate();
            smmu.cmd_dump_regs();
            smmu.cmd_show();
            sut.hw().deactivate();
        }
        seq_check_eq!(sut.hw().off_access_count(), 0);
        seq_check_eq!(sut.hw().cmd_count(), cmds);
        if !power_removed {
            // (Without power there is no register to hold anything. That none was accessed
            // is the check two lines up.)
            seq_check_eq!(sut.hw().read_cr0(), 0);
            seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
            seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        }
        seq_check!(sut.verify_invariants());

        if power_removed {
            sut.hw_power_on();
            // Between power-on and re-initialization the hardware does what it resets to. An
            // SMMU which resets to bypass lets everything through, and nothing in the kernel
            // can help that: whoever sequences power must keep its devices from DMA until
            // `reinit_after_power_on` has returned.
            let before = sut.hw().translate_dma(SID_A as u32, iova_a, rw);
            if reset_gbpa_abort {
                seq_check_eq!(before.fault, DmaFaultType::UnmappedStream);
            } else {
                seq_check_eq!(before, DmaTranslationResult::ok(iova_a));
            }
            seq_check!(!sut.has_hazard());
        }

        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(!sut.has_hazard());
        if power_removed {
            // The first register written was GBPA, with ABORT, and nothing else was so much as
            // read before that.
            seq_check_eq!(sut.hw().first_write_since_power_on(), Some(GBPA_OFFSET));
            seq_check_eq!(sut.hw().accesses_before_safe(), 0);
        }
        seq_check!(check_programmed_registers(sut));
        seq_check!(sut.verify_invariants());

        // The hardware does what the BTIs now hold: A's old and new pins translate, B's are
        // gone, C is gone, and the handoff stream bypasses again.
        seq_check!(sut.translate_dma(u32::from(SID_A), iova_a, rw).is_ok());
        let Ok(addr_a2) = sut.pmt_query_address(pmt_a2, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(
            sut.device_access(u32::from(SID_A), addr_a2.device_vaddr + 0x123, rw),
            sut.spec_translate_dma(u32::from(SID_A), addr_a2.device_vaddr + 0x123, rw)
        );
        seq_check!(sut.translate_dma(u32::from(SID_A), addr_a2.device_vaddr, rw).is_ok());
        seq_check!(!sut.translate_dma(u32::from(SID_C), 0x20_0000, rw).is_ok());
        seq_check_eq!(
            sut.translate_dma(u32::from(SID_HANDOFF), 0x5000, rw),
            DmaTranslationResult::ok(0x5000)
        );
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::BAD_STATE));

        // Events are delivered again: a fault is recorded, and its BTI enters fault mode.
        if enforced {
            seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
            seq_check!(sut.bti_in_fault_state(bti_a));
            sut.bti_release_quarantine(bti_a);
            seq_check!(sut.verify_invariants());
        }
        // So are global errors.
        sut.hw().inject_global_error(2);
        seq_check!(sut.verify_invariants());
        seq_check!(sut.hw().global_errors_acknowledged());

        // And again, straight away, with nothing done in between.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        seq_check!(sut.verify_invariants());
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(check_programmed_registers(sut));
        seq_check!(sut.verify_invariants());
        // The event queue starts from nothing again, in the hardware and in what the driver
        // keeps of it, although records were taken out of it before the power went.
        if enforced {
            seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
            seq_check!(sut.hw().event_queue_empty());
            seq_check!(sut.bti_in_fault_state(bti_a));
            sut.bti_release_quarantine(bti_a);
            seq_check!(sut.verify_invariants());
        }

        sut.pmt_unpin_and_drop(pmt_a2);
        sut.pmt_unpin_and_drop(pmt_a);
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti_a);
        sut.drop_bti(bti_b);
        seq_check!(sut.verify_invariants());
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // Events which the hardware had recorded when it was prepared are acted on first: what
    // they lead to is kept in memory, and outlives the power.
    sut.reset_default("passthru");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(SID_A as u64) else {
        return false;
    };
    seq_check_eq!(
        sut.translate_dma(u32::from(SID_A), 0x9000, rw),
        DmaTranslationResult::ok(0x9000)
    );
    // A transaction no correctly working device sends (C_BAD_SUBSTREAMID), not yet handled.
    sut.hw().inject_event(SID_A as u32, 0x08);
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.spec_mut().set_bti_streams_aborted_by_stream_id(SID_A);
    seq_check!(sut.hw().event_queue_empty());
    sut.hw_power_off();
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check!(!sut.translate_dma(u32::from(SID_A), 0x9000, rw).is_ok());
    seq_check!(sut.verify_invariants());
    sut.bti_release_quarantine(bti);
    seq_check_eq!(
        sut.translate_dma(u32::from(SID_A), 0x9000, rw),
        DmaTranslationResult::ok(0x9000)
    );
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // So is an event of a transaction which was still under way when translation was stopped.
    // The hardware writes its record out late: when a `CMD_SYNC` completes, or as the event
    // queue is disabled. Looking in the queue before either would miss it.
    for power_removed in [false, true] {
        sut.reset_default("passthru");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID_A as u64) else {
            return false;
        };
        sut.hw().hold_event(SID_A as u32, 0x08);
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.spec_mut().set_bti_streams_aborted_by_stream_id(SID_A);
        seq_check!(sut.hw().event_queue_empty());
        seq_check_eq!(sut.hw().events_dropped(), 0);
        seq_check!(sut.bti_in_fault_state(bti));
        if power_removed {
            sut.hw_power_off();
            sut.hw_power_on();
        }
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(!sut.translate_dma(u32::from(SID_A), 0x9000, rw).is_ok());
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    // A device which never stops causing events (ATS requests are refused, and recorded,
    // whether or not the SMMU is enabled) does not keep the SMMU from being prepared. What it
    // gets into the event queue before the queue is stopped is handled, and that is at most
    // the queue's size; nothing waits for the device to tire.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(SID_A as u64) else {
        return false;
    };
    let Ok(pmt) = sut.bti_map_contiguous(bti, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true) else {
        return false;
    };
    seq_check!(sut.verify_invariants());
    sut.hw().set_event_flood(Some(0x66));
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    seq_check!(!sut.has_hazard());
    seq_check!(sut.hw().flood_count() > 0);
    seq_check!(sut.hw().event_queue_empty());
    seq_check_eq!(sut.hw().read_cr0(), 0);
    seq_check!(sut.verify_invariants());
    sut.hw().set_event_flood(None);
    sut.pmt_unpin_and_drop(pmt);
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.verify_invariants());
    seq_check!(!sut.bti_in_fault_state(bti));
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // An event record which the hardware writes as soon as its event queue is enabled, before
    // the queue's interrupt can have been, raises no interrupt. It is found all the same, and
    // does not sit in the queue keeping every later record from raising one either.
    for power_removed in [false, true] {
        sut.reset_default("enforced");
        // (At boot too, for a stream nobody owns yet.)
        sut.hw().record_event_at_enable(0x66, 0x08);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(sut.verify_invariants());
        seq_check!(sut.hw().event_queue_empty());
        let Ok(bti) = sut.create_bti(SID_A as u64) else {
            return false;
        };
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        if power_removed {
            sut.hw_power_off();
            sut.hw_power_on();
        }
        let recorded = sut.hw().events_recorded();
        sut.hw().record_event_at_enable(SID_A as u32, 0x08);
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check_eq!(sut.hw().events_recorded(), recorded + 1);
        sut.spec_mut().set_bti_streams_aborted_by_stream_id(SID_A);
        seq_check!(sut.verify_invariants());
        seq_check!(sut.hw().event_queue_empty());
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);
        seq_check!(sut.verify_invariants());
        // The next record raises its interrupt.
        seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
        seq_check!(sut.bti_in_fault_state(bti));
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    // An interrupt line which cannot be unmasked fails the bring-up, and the hardware is left
    // disabled and aborting. At boot that goes for an SMMU with a handoff stream too, which
    // was bypassing while it was being set up: "disabled" must not mean "open".
    sut.reset_default("enforced");
    SmmuEnv::host_interrupt_mock_fail_unmasks(1);
    seq_check_eq!(
        sut.create_smmu_with_handoff(&[SID_HANDOFF as u64]).err(),
        Some(Status::NOT_SUPPORTED)
    );
    SmmuEnv::host_interrupt_mock_fail_unmasks(0);
    seq_check_eq!(sut.hw().read_cr0(), 0);
    seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
    seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // At a re-initialization the instance stays off, and can be re-initialized again: when it
    // was on before, and when it is being powered for the first time.
    for powered_at_boot in [true, false] {
        sut.reset_with_config(
            "enforced",
            SimV3Config { powered_at_boot, ..SimV3Config::default() },
        );
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID_A as u64) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        if powered_at_boot {
            seq_check_eq!(sut.prepare_power_off(), Ok(()));
            sut.hw_power_off();
        }
        sut.hw_power_on();
        SmmuEnv::host_interrupt_mock_fail_unmasks(1);
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::NOT_SUPPORTED));
        SmmuEnv::host_interrupt_mock_fail_unmasks(0);
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        seq_check!(sut.verify_invariants());
        // It is off, not on, and not unknown: a BTI still works on memory alone, and a second
        // attempt is a re-initialization like any other.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        let cmds = sut.hw().cmd_count();
        let Ok(pmt2) = sut.bti_map_contiguous(bti, 0xb000_0000, 2, 0, 2 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        seq_check_eq!(sut.hw().cmd_count(), cmds);
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(check_programmed_registers(sut));
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt2);
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // Torn down while prepared, and while without power: nothing is written to hardware which
    // is not there, and nothing is left allocated.
    for power_removed in [false, true] {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID_A as u64) else {
            return false;
        };
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        if power_removed {
            sut.hw_power_off();
        }
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // A disabled-mode instance is never programmed, whatever it is told about its power.
    sut.reset_default("disabled");
    seq_check!(SmmuV3::find_by_phys_base(DEFAULT_V3_MODEL_MMIO_PHYS).is_none());
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check!(SmmuV3::find_by_phys_base(DEFAULT_V3_MODEL_MMIO_PHYS).is_some());
    seq_check!(SmmuV3::find_by_phys_base(DEFAULT_V3_MODEL_MMIO_PHYS + 0x1000).is_none());
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw_power_off();
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(sut.hw().first_write_since_power_on(), None);
    seq_check_eq!(sut.hw().cmd_count(), 0);
    sut.destroy_smmu();
    seq_check!(SmmuV3::find_by_phys_base(DEFAULT_V3_MODEL_MMIO_PHYS).is_none());
    seq_check!(!sut.has_hazard());
    true
}

// What an SMMU which is off at boot is put through before and after it is first powered.
fn run_off_at_boot_scenario(sut: &mut RustSmmuV3Harness, mode: &str, cfg: SimV3Config) -> bool {
    const SID_A: u32 = 0x05;
    const SID_B: u32 = 0x1c;
    let enforced = mode == "enforced";
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    sut.reset_with_config(mode, SimV3Config { powered_at_boot: false, ..cfg });
    // With handoff stream IDs, which are ignored: nothing ran through an SMMU without power.
    seq_check_eq!(sut.create_smmu_with_handoff(&[0x0c]), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    sut.release_fetched_smmu();

    // BTIs, pins, a leaked pin and its quarantine, all before the hardware has been seen.
    let (Ok(bti_a), Ok(bti_b)) = (sut.create_bti(SID_A as u64), sut.create_bti(SID_B as u64))
    else {
        return false;
    };
    seq_check_eq!(sut.create_bti(SID_A as u64), Err(Status::ALREADY_EXISTS));
    let Ok(pmt_a) = sut.bti_map_contiguous(bti_a, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    let Ok(pmt_b) = sut.bti_map_contiguous(bti_b, 0xb000_0000, 300, 0, 300 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    let Ok(pmt_b2) = sut.bti_map_contiguous(bti_b, 0xc000_0000, 8, 0, 8 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    sut.pmt_unpin_and_drop(pmt_b);
    sut.pmt_leak_and_drop(pmt_b2);
    seq_check!(sut.bti_in_fault_state(bti_b));
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw().fire_spurious_interrupts();
    seq_check_eq!(sut.hw().off_access_count(), 0);
    seq_check!(!sut.has_hazard());

    // Powered for the first time.
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.hw().first_write_since_power_on(), Some(GBPA_OFFSET));
    seq_check_eq!(sut.hw().accesses_before_safe(), 0);
    seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
    seq_check_eq!(sut.hw().read_cr0(), EXPECT_CR0 | if cfg.ats { 1 << 4 } else { 0 });
    seq_check_eq!(sut.hw().read_strtab_base_cfg() & 0x3f, cfg.sid_bits);
    seq_check_eq!((sut.hw().read_strtab_base_cfg() >> 16) & 0x3, u32::from(cfg.sid_bits > 6));
    // The handoff stream ID was not adopted.
    seq_check!(!sut.translate_dma(0x0c, 0x5000, rw).is_ok());
    // What was built before fits the hardware: the model checks every structure it loads, and
    // every mapping is compared with the reference specification.
    seq_check!(sut.verify_invariants());
    let Ok(addr_a) = sut.pmt_query_address(pmt_a, 0, PAGE_SIZE_USIZE) else {
        return false;
    };
    let iova = addr_a.device_vaddr + 0x1234;
    seq_check_eq!(
        sut.device_access(u32::from(SID_A), iova, rw),
        sut.spec_translate_dma(u32::from(SID_A), iova, rw)
    );
    seq_check!(sut.translate_dma(u32::from(SID_A), iova, rw).is_ok());
    seq_check_eq!(sut.context_for_stream(u32::from(SID_A)).is_some(), enforced);
    if let Some(ctx) = sut.context_for_stream(u32::from(SID_A)) {
        // Its context descriptor was made for 8-bit ASIDs and 48-bit output, and now holds
        // what a BTI created on this hardware would have been given: ASID is CD[63:48], with
        // the driver's marker in the upper byte where there is one; IPS is CD[34:32].
        let Some(dw0) = sut.hw().cached_cd_dw(ctx, 0) else {
            return false;
        };
        seq_check_eq!((dw0 >> 56) as u8, if cfg.asid16 { 0x5a } else { 0 });
        seq_check_eq!(((dw0 >> 32) & 0x7) as u32, cfg.oas.min(5));
    }

    // From here on it is an SMMU like any other.
    sut.bti_release_quarantine(bti_b);
    seq_check!(sut.verify_invariants());
    let Ok(pmt_b3) = sut.bti_map_contiguous(bti_b, 0xd000_0000, 37, 0, 37 * PAGE_SIZE, rw, true)
    else {
        return false;
    };
    seq_check!(sut.verify_invariants());
    if enforced {
        seq_check!(sut.inject_stream_fault(u32::from(SID_B)));
        sut.bti_release_quarantine(bti_b);
        seq_check!(sut.verify_invariants());
    }
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.pmt_unpin_and_drop(pmt_b3);
    sut.hw_power_off();
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt_a);
    sut.drop_bti(bti_a);
    sut.drop_bti(bti_b);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Checks an SMMU which has no power at boot: that BTIs can be created and used before its
/// registers have ever been read, without touching them; that what was built then fits the
/// hardware once it is powered, whatever the hardware is; and what the capabilities the boot
/// data may promise change.
pub fn run_v3_designed_off_at_boot(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedOffAtBoot\n", sut.backend_name());
    let ok = for_each_hardware_variant(|what, cfg, _shared| {
        dprintf!(INFO, "[Backend: {}] off at boot: {}\n", sut.backend_name(), what);
        let ok = run_off_at_boot_scenario(sut, "enforced", cfg)
            && run_off_at_boot_scenario(sut, "passthru", cfg);
        if !ok {
            dprintf!(INFO, "MODEL SEQUENCE FAILURE: off at boot, hardware variant \"{}\"\n", what);
        }
        ok
    });
    seq_check!(ok);

    let off = SimV3Config { powered_at_boot: false, ..SimV3Config::default() };
    let exec_only = IOMMU_FLAG_PERM_EXECUTE;
    // An execute-only pin: its mapping denies reads, which only hardware with
    // SMMU_IDR1.ATTR_PERMS_OVR can enforce.
    let exec_only_pin = |sut: &mut RustSmmuV3Harness, bti| {
        let res = sut.bti_map_contiguous(bti, 0xa000_0000, 1, 0, PAGE_SIZE, exec_only, true);
        if let Ok(pmt) = res {
            sut.pmt_unpin_and_drop(pmt);
        }
        res.map(|_| ())
    };

    // Nothing promised: any stream ID the driver could ever support is accepted, and a pin
    // which needs ATTR_PERMS_OVR is refused, until the hardware has been seen. The default
    // hardware has 12 stream ID bits and the override.
    sut.reset_with_config("enforced", off);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(0x05) else {
        return false;
    };
    seq_check_eq!(exec_only_pin(sut, bti), Err(Status::NOT_SUPPORTED));
    let Some(smmu) = sut.smmu_ref().cloned() else {
        return false;
    };
    seq_check_eq!(smmu.sid_bits(), 16);
    sut.hw().activate();
    // Beyond what the hardware will turn out to have. Created behind the harness's back: the
    // reference specification has no notion of a BTI no transaction can reach.
    let Ok(beyond) = smmu.create_bti(0x2000) else {
        return false;
    };
    seq_check_eq!(smmu.create_bti(0x1_0000).err(), Some(Status::INVALID_ARGS));
    sut.hw().deactivate();
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(smmu.sid_bits(), 12);
    seq_check_eq!(exec_only_pin(sut, bti), Ok(()));
    sut.hw().activate();
    seq_check_eq!(smmu.create_bti(0x2001).err(), Some(Status::INVALID_ARGS));
    // The BTI which was early is still there, and still works as far as its holder can tell.
    seq_check_eq!(beyond.bti_id(), 0x2000);
    beyond.on_dispatcher_zero_handles();
    drop(beyond);
    sut.hw().deactivate();
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti);
    drop(smmu);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // Promised, and true: callers get the same answers before the hardware is powered as after.
    sut.reset_with_config("enforced", off);
    sut.set_expected_caps(Some(12), Some(true));
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(0x05) else {
        return false;
    };
    for powered in [false, true] {
        if powered {
            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        }
        seq_check_eq!(sut.create_bti(0x1000).err(), Some(Status::INVALID_ARGS));
        seq_check_eq!(exec_only_pin(sut, bti), Ok(()));
        seq_check!(sut.verify_invariants());
    }
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // Promised less than the hardware has: what was promised stays the limit.
    sut.reset_with_config("enforced", off);
    sut.set_expected_caps(Some(10), Some(false));
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(0x05) else {
        return false;
    };
    for powered in [false, true] {
        if powered {
            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            seq_check_eq!(sut.hw().read_strtab_base_cfg() & 0x3f, 10);
        }
        seq_check_eq!(sut.create_bti(0x400).err(), Some(Status::INVALID_ARGS));
        seq_check_eq!(exec_only_pin(sut, bti), Err(Status::NOT_SUPPORTED));
        seq_check!(sut.verify_invariants());
    }
    let Ok(pmt) =
        sut.bti_map_contiguous(bti, 0xa000_0000, 2, 0, 2 * PAGE_SIZE, IOMMU_FLAG_PERM_READ, true)
    else {
        return false;
    };
    // The stream table entries do force every stream to unprivileged, since the hardware can.
    seq_check_eq!(sut.hw().cached_ste_dw(0x05, 1).map(|dw1| (dw1 >> 48) & 0x3), Some(0b10));
    seq_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // A promise made of hardware which is powered at boot is only compared with it: the
    // hardware's own values are used, whichever way it differs.
    sut.reset_default("enforced");
    sut.set_expected_caps(Some(20), Some(false));
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.sid_bits()), Some(12));
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.forces_unprivileged()), Some(true));
    sut.destroy_smmu();
    sut.reset_with_config(
        "enforced",
        SimV3Config { attr_perms_ovr: false, ..SimV3Config::default() },
    );
    sut.set_expected_caps(Some(8), Some(true));
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.sid_bits()), Some(12));
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.forces_unprivileged()), Some(false));
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    // Hardware the driver cannot use, found out when it is first powered. It is left aborting
    // everything, with nothing enabled, and stays that way however often it is tried. This is
    // also the point at which ID registers which had changed across a power cycle would be
    // noticed (a panic, so not run here): after the hardware has been made safe.
    sut.reset_with_config("enforced", SimV3Config { s1p: false, ..off });
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(0x05) else {
        return false;
    };
    sut.hw_power_on();
    for _ in 0..2 {
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        for sid in [0x05u32, 0x06, 0x100] {
            seq_check_eq!(
                sut.hw().translate_dma(sid, 0x20_0000, IOMMU_FLAG_PERM_READ).fault,
                DmaFaultType::UnmappedStream
            );
        }
        seq_check!(!sut.has_hazard());
    }
    // Its BTIs carry on, in memory.
    let Ok(pmt) =
        sut.bti_map_contiguous(bti, 0xa000_0000, 2, 0, 2 * PAGE_SIZE, IOMMU_FLAG_PERM_READ, true)
    else {
        return false;
    };
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // Off-at-boot SMMU on a system whose PMM RAM extends past the driver's 48-bit descriptor
    // limit is rejected immediately at `init` in active modes without touching hardware or
    // allocating tables, and accepted in `disabled` mode.
    for mode in ["enforced", "passthru"] {
        sut.reset_with_config(mode, off);
        SmmuEnv::host_set_max_ram_paddr_exclusive(Some((1u64 << 48) + PAGE_SIZE));
        let res = sut.create_smmu();
        SmmuEnv::host_set_max_ram_paddr_exclusive(None);
        seq_check_eq!(res, Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().off_access_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    sut.reset_with_config("disabled", off);
    SmmuEnv::host_set_max_ram_paddr_exclusive(Some((1u64 << 48) + PAGE_SIZE));
    let res_disabled = sut.create_smmu();
    SmmuEnv::host_set_max_ram_paddr_exclusive(None);
    seq_check_eq!(res_disabled, Ok(()));
    sut.destroy_smmu();
    seq_check_eq!(sut.hw().off_access_count(), 0);
    seq_check!(!sut.has_hazard());

    // Likewise when first power-on reveals `IDR5.OAS` (`1` = 36 bits = 64 GiB) cannot address all
    // system PMM RAM (`128 GiB`): `probe_first` fails cleanly with `NOT_SUPPORTED`, leaving the
    // SMMU disabled and aborting.
    sut.reset_with_config("enforced", SimV3Config { oas: 1, ..off });
    SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 37));
    let oas_create = sut.create_smmu();
    let oas_reinit = if oas_create.is_ok() {
        sut.hw_power_on();
        sut.reinit_after_power_on()
    } else {
        Ok(())
    };
    SmmuEnv::host_set_max_ram_paddr_exclusive(None);
    seq_check_eq!(oas_create, Ok(()));
    seq_check_eq!(oas_reinit, Err(Status::NOT_SUPPORTED));
    seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
    seq_check_eq!(sut.hw().read_cr0(), 0);
    seq_check_eq!(sut.hw().read_irq_ctrl(), 0);
    seq_check_eq!(sut.hw().cmd_count(), 0);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // A BTI made for a StreamID which the hardware turns out not to have (nothing was promised
    // of it) is of no use, and is told of nothing: no command ever names its StreamID, which
    // would be out of range.
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    sut.reset_with_config("enforced", SimV3Config { sid_bits: 8, ..off });
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let (Ok(bti), Ok(beyond)) = (sut.create_bti(0x05), sut.create_bti(0x1234)) else {
        return false;
    };
    let Ok(pmt) = sut.bti_map_contiguous(beyond, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true) else {
        return false;
    };
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(!sut.has_hazard());
    // A leaked pin, the quarantine released, and the BTI closed: each changes its stream table
    // entry, in memory.
    sut.pmt_leak_and_drop(pmt);
    seq_check!(sut.bti_in_fault_state(beyond));
    sut.bti_release_quarantine(beyond);
    sut.drop_bti(beyond);
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.create_bti(0x1234).err(), Some(Status::INVALID_ARGS));
    // One it does have is told as ever.
    let cmds = sut.hw().cmd_count();
    sut.drop_bti(bti);
    seq_check!(sut.hw().cmd_count() > cmds);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // Out of memory when it is first powered: it can be tried again.
    sut.reset_with_config("enforced", off);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(0x05) else {
        return false;
    };
    sut.hw_power_on();
    // Its two queues are all that is left to allocate. Fail the first, then the second.
    let allocated = sut.pmm_allocated_page_count();
    for allowed in [0u64, 1] {
        sut.pmm_set_allocation_limit(allowed);
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::NO_MEMORY));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        seq_check_eq!(sut.pmm_allocated_page_count(), allocated);
        seq_check!(!sut.has_hazard());
    }
    sut.pmm_clear_allocation_limit();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // Disabled mode: its registers are read once it has power, for the console, and no more;
    // A disabled instance never reads or writes MMIO in `reinit_after_power_on` (matching
    // `init`), so `sid_bits()` stays at its provisional value across power cycles without
    // asserting.
    sut.reset_with_config("disabled", off);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(false));
    seq_check_eq!(sut.hw().off_access_count(), 0);
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(sut.hw().first_write_since_power_on(), None);
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.sid_bits()), Some(16));
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw_power_off();
    sut.hw_power_on();
    sut.hw().corrupt_id_registers();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.sid_bits()), Some(16));
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Runs sequences which know nothing of power with the SMMU prepared for power-off, and every
/// other time without power, around every operation or every third, and re-initialized straight
/// after: whatever is done to a BTI while the hardware is not in use must be what the hardware
/// does once it is. Also with an SMMU which is off at boot.
pub fn run_v3_designed_power_cycling_under_load(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedPowerCyclingUnderLoad\n", sut.backend_name());
    let base = SimV3Config::default();
    let variants: &[(&str, SimV3Config)] = &[
        ("default", base),
        ("resets to abort", SimV3Config { reset_gbpa_abort: true, ..base }),
        ("off at boot", SimV3Config { powered_at_boot: false, ..base }),
        ("8-bit ASIDs, off at boot", SimV3Config { asid16: false, powered_at_boot: false, ..base }),
        ("no range invalidation", SimV3Config { range_inval: false, ..base }),
        ("eager command consumption", SimV3Config { eager_cmds: true, ..base }),
        (
            "non-coherent, combined interrupt",
            SimV3Config { coherent: false, combined_irq: true, ..base },
        ),
        ("slow acknowledgments, MSI capable", SimV3Config { ack_polls: 9, msi: true, ..base }),
        (
            "no privilege override, off at boot",
            SimV3Config { attr_perms_ovr: false, powered_at_boot: false, ..base },
        ),
    ];
    let mut ok = true;
    for (what, cfg) in variants {
        for period in [1u32, 3] {
            dprintf!(
                INFO,
                "[Backend: {}] power cycling every {} operation(s): {}\n",
                sut.backend_name(),
                period,
                what
            );
            sut.set_default_config(*cfg);
            sut.set_power_cycling(period);
            ok = sequences::run_designed_bti_lifecycle_and_quarantine(sut)
                && sequences::run_designed_boundary_straddling_and_reclamation(sut)
                && sequences::run_designed_split_pmt_lifecycle(sut)
                && sequences::run_designed_orphan_and_quarantine_end_of_life(sut)
                && sequences::run_randomized_mini_stress(
                    sut,
                    ArmSmmuMode::Enforced,
                    0x706f_7700 + period as u64,
                    120,
                )
                && sequences::run_randomized_mini_stress(
                    sut,
                    ArmSmmuMode::Passthru,
                    0x706f_7780 + period as u64,
                    120,
                );
            if !ok {
                dprintf!(
                    INFO,
                    "MODEL SEQUENCE FAILURE: power cycling every {} operation(s), \"{}\"\n",
                    period,
                    what
                );
                break;
            }
        }
        if !ok {
            break;
        }
    }
    // Where it was off at boot, more than one operation happened before it was first powered.
    ok = ok && {
        dprintf!(
            INFO,
            "Most operations before a first power-on: {}\n",
            sut.most_operations_before_first_power_on()
        );
        sut.most_operations_before_first_power_on() >= 3
    };
    sut.set_power_cycling(0);
    sut.set_default_config(base);
    ok
}

/// Checks that stream IDs handed off by the bootloader bypass translation from the moment the
/// SMMU is enabled, permanently, and cannot be claimed by a BTI.
pub fn run_v3_designed_bootloader_handoff(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedBootloaderHandoff\n", sut.backend_name());
    for (mode, boot_smmuen) in
        [("enforced", false), ("passthru", false), ("enforced", true), ("passthru", true)]
    {
        // The bootloader's bypass attributes: Inner Shareable, memory type overridden.
        const BOOT_GBPA: u32 = (0b11 << 12) | (1 << 4) | 0xf;
        sut.reset_with_config(
            mode,
            SimV3Config { boot_smmuen, boot_gbpa: BOOT_GBPA, ..SimV3Config::default() },
        );
        // A single stream ID, a masked group of four, an invalid one (ignored with a
        // warning), and one which overlaps the group (also ignored).
        let handoff = [0x20u64, (0x3u64 << 32) | 0x140, 0x1_0000, 0x142];
        seq_check_eq!(sut.create_smmu_with_handoff(&handoff), Ok(()));
        seq_check!(!sut.has_hazard());
        // While it was set up, the handoff devices bypassed with the bootloader's attributes.
        seq_check_eq!(sut.hw().last_bypass_gbpa(), Some(BOOT_GBPA));
        // Transactions bypassed while the SMMU was being set up, for the sake of the handoff
        // devices, but a later disable must not open that bypass again.
        seq_check_eq!(sut.hw().read_gbpa(), EXPECT_GBPA);
        seq_check_eq!(sut.hw().read_cr0(), EXPECT_CR0);

        for sid in [0x20u32, 0x140, 0x141, 0x142, 0x143] {
            seq_check_eq!(
                sut.hw().translate_dma(sid, 0x9876_5000, IOMMU_FLAG_PERM_WRITE),
                DmaTranslationResult::ok(0x9876_5000)
            );
        }
        // Their neighbours, and everything else, are aborted.
        for sid in [0x1fu32, 0x21, 0x13f, 0x144, 0x0, 0xfff] {
            seq_check_eq!(
                sut.hw().translate_dma(sid, 0x9876_5000, IOMMU_FLAG_PERM_WRITE).fault,
                DmaFaultType::UnmappedStream
            );
        }

        // Adopted stream IDs are taken. `create_bti` takes the shared sequences' encoding.
        seq_check_eq!(sut.create_bti(0x20), Err(Status::ALREADY_EXISTS));
        seq_check_eq!(sut.create_bti(0x141), Err(Status::ALREADY_EXISTS));
        seq_check_eq!(sut.create_bti((0xf << 16) | 0x140), Err(Status::ALREADY_EXISTS));

        // Other BTIs come and go around them without disturbing them.
        let Ok(bti) = sut.create_bti(0x21) else {
            return false;
        };
        let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0xd000_0000, 2, 0, 2 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        seq_check!(sut.verify_invariants());
        seq_check_eq!(
            sut.hw().translate_dma(0x20, 0x1000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0x1000)
        );
        seq_check_eq!(sut.hw().events_recorded(), 0);

        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // Explicit `SMMU_GBPA` `SHCFG` / `ALLOCCFG` overrides with `MTCFG == 0` (`SMMUEN == 0`,
    // `ABORT == 0`, `ATTR_TYPES_OVR == 1`) are preserved on adopted and passthru STEs, while
    // default `GBPA == 0` keeps `STE_SHCFG_INCOMING` (`0b01`) rather than copying `0b00`
    // (Non-shareable).
    const GBPA_SH_ALLOC_ONLY: u32 = (0b11 << 12) | (0b1111 << 8);
    sut.reset_with_config(
        "passthru",
        SimV3Config { boot_smmuen: false, boot_gbpa: GBPA_SH_ALLOC_ONLY, ..SimV3Config::default() },
    );
    seq_check_eq!(sut.create_smmu_with_handoff(&[0x20]), Ok(()));
    let Ok(bti) = sut.create_bti(0x21) else {
        return false;
    };
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    seq_check_eq!(sut.hw().translate_dma(0x20, 0x1000, rw), DmaTranslationResult::ok(0x1000));
    seq_check_eq!(sut.translate_dma(0x21, 0x2000, rw), DmaTranslationResult::ok(0x2000));
    for sid in [0x20u32, 0x21] {
        let Some(raw_dw1) = sut.hw().cached_ste_dw(sid, 1) else {
            return false;
        };
        let dw1 = SteDw1::from_value(raw_dw1);
        seq_check_eq!(dw1.mtcfg(), 0);
        seq_check_eq!(dw1.shcfg(), 0b11);
        seq_check_eq!(dw1.alloccfg(), 0b1111);
    }
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());

    sut.reset_with_config(
        "passthru",
        SimV3Config { boot_smmuen: false, boot_gbpa: 0, ..SimV3Config::default() },
    );
    seq_check_eq!(sut.create_smmu_with_handoff(&[0x20]), Ok(()));
    seq_check_eq!(sut.hw().translate_dma(0x20, 0x1000, rw), DmaTranslationResult::ok(0x1000));
    let Some(default_dw1) = sut.hw().cached_ste_dw(0x20, 1).map(SteDw1::from_value) else {
        return false;
    };
    seq_check_eq!(default_dw1.mtcfg(), 0);
    seq_check_eq!(default_dw1.shcfg(), 0b01);
    seq_check_eq!(default_dw1.alloccfg(), 0);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    true
}

/// Checks the path from a device fault through the event queue to the owning BTI, and back out
/// of quarantine.
pub fn run_v3_designed_fault_handling(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedFaultHandling\n", sut.backend_name());
    for coherent in [true, false] {
        sut.reset_with_config("enforced", SimV3Config { coherent, ..SimV3Config::default() });
        seq_check_eq!(sut.create_smmu(), Ok(()));
        const SID: u32 = 0x61;
        const OTHER_SID: u32 = 0x62;
        let (Ok(bti), Ok(other)) = (sut.create_bti(SID as u64), sut.create_bti(OTHER_SID as u64))
        else {
            return false;
        };
        let Ok(pmt) =
            sut.bti_map_contiguous(bti, 0xe000_0000, 1, 0, PAGE_SIZE, IOMMU_FLAG_PERM_READ, true)
        else {
            return false;
        };
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        let iova = addr.device_vaddr;
        let Some(ctx) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        // R (bit 45) is set: faults are recorded.
        seq_check_eq!(sut.hw().cached_cd_dw(ctx, 0).map(|dw| (dw >> 45) & 1), Some(1));

        // A permitted access is not a fault.
        seq_check_eq!(
            sut.device_access(u32::from(SID), iova, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xe000_0000)
        );
        seq_check_eq!(sut.hw().events_recorded(), 0);
        seq_check!(!sut.bti_in_fault_state(bti));

        // A write to a read-only page is: one event, and the BTI is quarantined.
        seq_check_eq!(
            sut.device_access(u32::from(SID), iova, IOMMU_FLAG_PERM_WRITE).fault,
            DmaFaultType::PermissionFault
        );
        seq_check_eq!(sut.hw().events_recorded(), 1);
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(!sut.bti_in_fault_state(other));
        seq_check!(sut.verify_invariants());
        // The hardware was told to stop recording this context's faults...
        seq_check_eq!(sut.hw().cached_cd_dw(ctx, 0).map(|dw| (dw >> 45) & 1), Some(0));
        // ...so a device which keeps faulting produces no further events...
        for i in 0..20u64 {
            seq_check!(
                !sut.device_access(
                    u32::from(SID),
                    0x4000_0000 + i * PAGE_SIZE,
                    IOMMU_FLAG_PERM_READ
                )
                .is_ok()
            );
        }
        seq_check_eq!(sut.hw().events_recorded(), 1);
        // ...while translation is unchanged: what was pinned can still be read.
        seq_check_eq!(
            sut.device_access(u32::from(SID), iova, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0xe000_0000)
        );
        // A faulted BTI refuses new pins.
        seq_check_eq!(
            sut.bti_map_contiguous(bti, 0xe100_0000, 1, 0, PAGE_SIZE, IOMMU_FLAG_PERM_READ, true)
                .err(),
            Some(Status::BAD_STATE)
        );

        // Released from quarantine, it records faults again.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check_eq!(sut.hw().cached_cd_dw(ctx, 0).map(|dw| (dw >> 45) & 1), Some(1));
        seq_check!(sut.verify_invariants());
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check_eq!(sut.hw().events_recorded(), 2);
        seq_check!(sut.bti_in_fault_state(bti));
        // Injecting again finds the context quiet.
        seq_check!(!sut.inject_stream_fault(u32::from(SID)));

        // The other BTI was never involved, and faults on its own account.
        seq_check!(!sut.bti_in_fault_state(other));
        seq_check!(sut.inject_stream_fault(u32::from(OTHER_SID)));
        seq_check!(sut.bti_in_fault_state(other));
        seq_check_eq!(sut.hw().events_recorded(), 3);

        // A stream nobody owns is aborted silently.
        seq_check_eq!(
            sut.device_access(0x63, 0x1000, IOMMU_FLAG_PERM_READ).fault,
            DmaFaultType::UnmappedStream
        );
        seq_check_eq!(sut.hw().events_recorded(), 3);

        // A global error is logged and acknowledged.
        sut.hw().inject_global_error(2);
        seq_check!(!sut.hw().global_errors_acknowledged());
        seq_check!(sut.hw().service_pending_interrupts().gerror);
        seq_check!(sut.hw().global_errors_acknowledged());

        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.drop_bti(other);
        // A dropped BTI's stream is aborted silently again.
        seq_check_eq!(
            sut.device_access(u32::from(SID), iova, IOMMU_FLAG_PERM_READ).fault,
            DmaFaultType::UnmappedStream
        );
        seq_check_eq!(sut.hw().events_recorded(), 3);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks that a mapping which grants neither read nor write access denies reads where the
/// hardware can force a stream to unprivileged, and is refused where it cannot.
pub fn run_v3_designed_privilege_override(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedPrivilegeOverride\n", sut.backend_name());
    const SID: u32 = 0x2a;
    let base = SimV3Config::default();
    let rx = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_EXECUTE;
    for (mode, can_override) in
        [("enforced", true), ("enforced", false), ("passthru", true), ("passthru", false)]
    {
        sut.reset_with_config(mode, SimV3Config { attr_perms_ovr: can_override, ..base });
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let exec_only = sut.bti_map_contiguous(
            bti,
            0x6000_0000,
            2,
            0,
            2 * PAGE_SIZE,
            IOMMU_FLAG_PERM_EXECUTE,
            false,
        );
        if mode == "enforced" && !can_override {
            // A device could present its reads as privileged, which no stage 1 descriptor denies.
            seq_check_eq!(exec_only.err(), Some(Status::NOT_SUPPORTED));
        } else {
            let Ok(pmt) = exec_only else {
                return false;
            };
            if mode == "enforced" {
                let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
                    return false;
                };
                let iova = addr.device_vaddr + 0x80;
                seq_check!(
                    sut.translate_dma(u32::from(SID), iova, IOMMU_FLAG_PERM_EXECUTE).is_ok()
                );
                for perm in [IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE] {
                    seq_check_eq!(
                        sut.translate_dma(u32::from(SID), iova, perm).fault,
                        DmaFaultType::PermissionFault
                    );
                }
            }
            seq_check!(sut.verify_invariants());
            sut.pmt_unpin_and_drop(pmt);
        }
        // A mapping which grants read access is the same for either privilege.
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x6100_0000, 2, 0, 2 * PAGE_SIZE, rx, false)
        else {
            return false;
        };
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks that a burst of events larger than the interrupt handler will hold is still handled
/// in full: the handler stops and masks the interrupt, and the event worker takes the rest out
/// of the queue itself and unmasks it.
pub fn run_v3_designed_event_burst(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedEventBurst\n", sut.backend_name());
    // An event which is recorded whatever the stream's configuration, for a stream no BTI owns.
    const EVT_C_BAD_SUBSTREAMID: u64 = 0x08;
    const QUIET_SID: u32 = 0x300;
    const SID: u32 = 0x21;
    for combined_irq in [false, true] {
        sut.reset_with_config("enforced", SimV3Config { combined_irq, ..SimV3Config::default() });
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let irq = sut.hw().eventq_irq();
        for burst in [1usize, EVENT_RING_SIZE - 1, EVENT_RING_SIZE, EVENT_RING_SIZE + 1, 100, 128] {
            let before = sut.hw().events_recorded();
            for _ in 0..burst {
                sut.hw().inject_event(QUIET_SID, EVT_C_BAD_SUBSTREAMID);
            }
            seq_check_eq!(sut.hw().events_recorded(), before + burst);
            seq_check!(sut.hw().service_pending_interrupts().eventq);
            seq_check!(sut.hw().event_queue_empty());
            seq_check!(!SmmuEnv::host_interrupt_mock_is_masked(irq));
            seq_check!(sut.verify_invariants());
        }
        // The BTI was not disturbed, and its own faults still reach it. If several translation
        // faults for one BTI were already queued before the event worker ran, the BTI enters fault
        // mode once, logs exactly one translation fault for the quarantine epoch, and resets the
        // deduplication flag on `release_quarantine`.
        seq_check!(!sut.bti_in_fault_state(bti));
        let _ = crate::arm_smmu::common::host_env::take_v3_translation_fault_logs();
        let before = sut.hw().events_recorded();
        for _ in 0..3 {
            sut.hw().inject_event(SID as u32, EVT_F_TRANSLATION as u64);
        }
        seq_check_eq!(sut.hw().events_recorded(), before + 3);
        seq_check!(sut.hw().service_pending_interrupts().eventq);
        sut.spec_mut().set_bti_fault_by_stream_id(u32::from(SID), true);
        seq_check!(sut.hw().event_queue_empty());
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check_eq!(crate::arm_smmu::common::host_env::take_v3_translation_fault_logs(), 1);
        seq_check!(!sut.has_hazard());
        seq_check!(sut.verify_invariants());
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));

        // If the BTI is already in `BtiMode::Fault` (e.g. from a leaked PMT) when queued hardware
        // translation faults arrive, the first is still logged once (without re-entering
        // `handle_fault_locked`) and subsequent queued faults in the same epoch are dropped.
        let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
        let Ok(leaked) = sut.bti_map_contiguous(bti, 0x7000_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        sut.pmt_leak_and_drop(leaked);
        let _ = crate::arm_smmu::common::host_env::take_quarantine_warnings();
        seq_check!(sut.bti_in_fault_state(bti));
        for _ in 0..2 {
            sut.hw().inject_event(SID as u32, EVT_F_TRANSLATION as u64);
        }
        seq_check!(sut.hw().service_pending_interrupts().eventq);
        seq_check!(sut.hw().event_queue_empty());
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check_eq!(crate::arm_smmu::common::host_env::take_v3_translation_fault_logs(), 1);
        seq_check!(!sut.has_hazard());
        seq_check!(sut.verify_invariants());
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));

        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check_eq!(crate::arm_smmu::common::host_env::take_v3_translation_fault_logs(), 1);
        sut.bti_release_quarantine(bti);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks what the driver does about an event which no correctly operating device causes: it
/// aborts every stream of the owning BTI until the quarantine is released, in either mode, and
/// leaves a handoff stream alone.
pub fn run_v3_designed_forbidden_transactions(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedForbiddenTransactions\n", sut.backend_name());
    // An ATS Translated transaction, an ATS translation request, and a SubstreamID.
    const EVT_F_BAD_ATS_TREQ: u64 = 0x05;
    const EVT_F_TRANSL_FORBIDDEN: u64 = 0x07;
    const EVT_C_BAD_SUBSTREAMID: u64 = 0x08;
    const SID: u32 = 0x0113;
    const GROUP: u64 = (0x3 << 16) | 0x0108;
    const OTHER: u32 = 0x0120;
    const HANDOFF: u32 = 0x0031;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

    for mode in ["enforced", "passthru"] {
        let enforced = mode == "enforced";
        for code in [EVT_F_TRANSL_FORBIDDEN, EVT_F_BAD_ATS_TREQ, EVT_C_BAD_SUBSTREAMID] {
            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu_with_handoff(&[HANDOFF as u64]), Ok(()));
            let (Ok(bti), Ok(group), Ok(other)) =
                (sut.create_bti(SID as u64), sut.create_bti(GROUP), sut.create_bti(OTHER as u64))
            else {
                return false;
            };
            let map = |sut: &mut RustSmmuV3Harness, bti, base_pa| {
                sut.bti_map_contiguous(bti, base_pa, 3, 0, 3 * PAGE_SIZE, rw, false)
            };
            let (Ok(pmt), Ok(group_pmt), Ok(other_pmt)) = (
                map(sut, bti, 0x7000_0000),
                map(sut, group, 0x7100_0000),
                map(sut, other, 0x7200_0000),
            ) else {
                return false;
            };
            let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
                return false;
            };
            let iova = addr.device_vaddr + 0x40;
            seq_check!(sut.translate_dma(u32::from(SID), iova, rw).is_ok());
            seq_check!(sut.verify_invariants());

            // One event is enough. Every stream of the BTI is aborted, and it is in fault mode.
            seq_check!(sut.inject_forbidden_event(SID, code));
            seq_check!(sut.bti_in_fault_state(bti));
            seq_check_eq!(
                sut.hw().translate_dma(SID as u32, iova, rw).fault,
                DmaFaultType::UnmappedStream
            );
            seq_check!(sut.verify_invariants());
            seq_check_eq!(map(sut, bti, 0x7300_0000).err(), Some(Status::BAD_STATE));
            // Events which were already on their way are taken without further ado.
            let recorded = sut.hw().events_recorded();
            seq_check!(sut.inject_forbidden_event(SID, code));
            seq_check!(sut.inject_forbidden_event(SID, EVT_C_BAD_SUBSTREAMID));
            seq_check_eq!(sut.hw().events_recorded(), recorded + 2);
            seq_check!(sut.verify_invariants());

            // A BTI with several streams loses all of them to an event on one.
            seq_check!(sut.inject_forbidden_event(0x010a, code));
            seq_check!(sut.bti_in_fault_state(group));
            for sid in 0x0108..=0x010b {
                seq_check_eq!(
                    sut.hw().translate_dma(sid, 0x1000, IOMMU_FLAG_PERM_READ).fault,
                    DmaFaultType::UnmappedStream
                );
            }
            // Nobody else is affected.
            seq_check!(!sut.bti_in_fault_state(other));
            seq_check!(sut.verify_invariants());

            // Unpinning while aborted works, and so does pinning again once released.
            sut.pmt_unpin_and_drop(group_pmt);
            seq_check!(sut.verify_invariants());
            sut.bti_release_quarantine(bti);
            sut.bti_release_quarantine(group);
            seq_check!(!sut.bti_in_fault_state(bti));
            seq_check!(!sut.bti_in_fault_state(group));
            // The mapping made before the event translates again, as it did.
            seq_check_eq!(
                sut.translate_dma(u32::from(SID), iova, rw),
                sut.spec_translate_dma(u32::from(SID), iova, rw)
            );
            seq_check!(sut.translate_dma(u32::from(SID), iova, rw).is_ok());
            if enforced {
                seq_check!(sut.context_for_stream(u32::from(SID)).is_some());
            }
            let Ok(again) = map(sut, group, 0x7400_0000) else {
                return false;
            };
            seq_check!(sut.verify_invariants());

            // A handoff stream is never aborted, however often it does it.
            for _ in 0..5 {
                seq_check!(sut.inject_forbidden_event(HANDOFF, code));
            }
            seq_check_eq!(
                sut.hw().translate_dma(HANDOFF as u32, 0x5000, rw),
                DmaTranslationResult::ok(0x5000)
            );
            seq_check!(sut.verify_invariants());

            // A BTI which is aborted when its last handle goes is shut down like any other.
            seq_check!(sut.inject_forbidden_event(OTHER, code));
            seq_check!(sut.bti_in_fault_state(other));
            sut.pmt_unpin_and_drop(other_pmt);
            sut.drop_bti(other);
            seq_check!(sut.verify_invariants());

            sut.pmt_unpin_and_drop(again);
            sut.pmt_unpin_and_drop(pmt);
            sut.drop_bti(group);
            sut.drop_bti(bti);
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }
    true
}

/// Checks BTI ID validation, stream ID masks, and exhaustion of context descriptors.
pub fn run_v3_designed_stream_ids_and_limits(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedStreamIdsAndLimits\n", sut.backend_name());
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Some(smmu) = sut.smmu_ref().cloned() else {
        return false;
    };
    sut.hw().activate();

    // The default hardware has 12 stream ID bits.
    seq_check_eq!(smmu.sid_bits(), 12);
    seq_check_eq!(smmu.create_bti(0x1000).err(), Some(Status::INVALID_ARGS));
    seq_check_eq!(smmu.create_bti(0x1000u64 << 32).err(), Some(Status::INVALID_ARGS));
    // A mask may select at most 64 stream IDs.
    seq_check_eq!(smmu.create_bti(0x7fu64 << 32).err(), Some(Status::NOT_SUPPORTED));
    seq_check!(!sut.has_hazard());

    // A masked BTI owns every stream ID its mask selects, across two second-level tables
    // (mask bit 6 is the first level 1 index bit), all in one address space.
    let Ok(group) = smmu.create_bti((0x43u64 << 32) | 0x800) else {
        return false;
    };
    seq_check_eq!(group.bti_id(), (0x43u64 << 32) | 0x800);
    let members = [0x800u32, 0x801, 0x802, 0x803, 0x840, 0x841, 0x842, 0x843];
    let ctx = sut.hw().context_for_stream(0x800);
    seq_check!(ctx.is_some());
    for sid in members {
        seq_check_eq!(sut.hw().context_for_stream(sid), ctx);
    }
    seq_check!(sut.hw().context_for_stream(0x804).is_none());
    seq_check!(sut.hw().context_for_stream(0x7ff).is_none());
    seq_check_eq!(smmu.create_bti(0x841).err(), Some(Status::ALREADY_EXISTS));
    seq_check!(sut.hw().verify_quiescent());

    // Context descriptors run out after `MAX_CONTEXTS` translating BTIs.
    let count = (MAX_CONTEXTS as usize) - 1;
    let Ok(mut btis) = Box::<[Option<RefPtr<SmmuV3Bti>>]>::try_new_default_slice(count) else {
        return false;
    };
    for (i, slot) in btis.iter_mut().enumerate() {
        match smmu.create_bti(i as u64) {
            Ok(bti) => *slot = Some(bti),
            Err(status) => {
                dprintf!(INFO, "MODEL SEQUENCE FAILURE: BTI {} of {}: {:?}\n", i, count, status);
                return false;
            }
        }
    }
    seq_check_eq!(smmu.create_bti(0x400).err(), Some(Status::NO_RESOURCES));
    seq_check!(sut.hw().verify_quiescent());
    // Every one of them has its own context and its own ASID.
    for a in [0u32, 1, 63, 64, 126] {
        for b in [2u32, 65, 125] {
            seq_check!(sut.hw().context_for_stream(a) != sut.hw().context_for_stream(b));
        }
    }
    // Giving one back makes room for exactly one more.
    if let Some(bti) = btis[17].take() {
        bti.on_dispatcher_zero_handles();
    }
    let Ok(replacement) = smmu.create_bti(0x400) else {
        return false;
    };
    seq_check_eq!(smmu.create_bti(0x401).err(), Some(Status::NO_RESOURCES));
    seq_check!(sut.hw().context_for_stream(0x400).is_some());
    seq_check!(sut.hw().context_for_stream(17).is_none());
    seq_check!(sut.hw().verify_quiescent());

    replacement.on_dispatcher_zero_handles();
    drop(replacement);
    group.on_dispatcher_zero_handles();
    drop(group);
    for slot in btis.iter_mut() {
        if let Some(bti) = slot.take() {
            bti.on_dispatcher_zero_handles();
        }
    }
    seq_check!(sut.hw().verify_quiescent());
    sut.hw().deactivate();
    drop(smmu);
    sut.destroy_smmu();
    seq_check!(!sut.has_hazard());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Checks that `SmmuV3Bti`'s public query and quarantine-release methods are harmless once a BTI
/// has reached the end of its life or been orphaned.
///
/// `zx_object_get_info` does not hold off a concurrent close of the last handle, so its queries
/// can reach the driver's BTI after `on_dispatcher_zero_handles` has shut it down or orphaned it,
/// and `SmmuV3Bti::release_quarantine` likewise defends against direct calls in those states.
pub fn run_v3_designed_bti_calls_after_end_of_life(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedBtiCallsAfterEndOfLife\n", sut.backend_name());
    for &mode_str in &["enforced", "passthru"] {
        sut.reset_default(mode_str);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(0x0068) else {
            return false;
        };
        let Some(racing) = sut.bti_ref(bti).cloned() else {
            return false;
        };
        sut.drop_bti(bti);

        racing.release_quarantine();
        seq_check!(!racing.in_fault_state());
        seq_check_eq!(racing.aspace_size(), 0);
        seq_check_eq!(racing.minimum_contiguity(), PAGE_SIZE);
        seq_check_eq!(racing.pmo_count(), 0);
        seq_check_eq!(racing.quarantine_count(), 0);
        drop(racing);
        seq_check!(sut.verify_invariants());

        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // The same race one step earlier: the last handle has gone, but the BTI lives on because a
    // PMT was leaked in passthru mode. The release lost the race, and must leave the BTI as the
    // close left it, denying the device everything.
    const STREAM_ID: u32 = 0x0068;
    sut.reset_default("passthru");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let Ok(bti) = sut.create_bti(STREAM_ID as u64) else {
        return false;
    };
    let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let Ok(pmt) = sut.bti_map_contiguous(bti, 0x6800_0000, 1, 0, PAGE_SIZE, perms, true) else {
        return false;
    };
    sut.pmt_leak_and_drop(pmt);
    let Some(racing) = sut.bti_ref(bti).cloned() else {
        return false;
    };
    sut.drop_bti(bti);
    racing.release_quarantine();
    seq_check!(racing.in_fault_state());
    seq_check_eq!(racing.quarantine_count(), 1);
    drop(racing);
    seq_check!(
        sut.translate_dma(u32::from(STREAM_ID), 0x6800_0000, IOMMU_FLAG_PERM_READ).fault
            != DmaFaultType::None
    );
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    let _ = crate::arm_smmu::common::host_env::take_quarantine_warnings();
    true
}

/// Checks SMMUv3 `GICD_SETSPI_NSR` MSI interrupt delivery (`ArmSmmuV3Flags::MSI_IRQ`) across
/// separate and combined vectors, power cycles, `OFF_AT_BOOT` instances, and negative refusals.
pub fn run_v3_designed_msi_interrupts(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3DesignedMsiInterrupts\n", sut.backend_name());
    use zbi::ArmSmmuIrqFlags;

    const DOORBELL: u64 = 0x0588_0040;
    const SID: u16 = 0x42;
    const QUIET_SID: u32 = 0x300;
    const EVT_C_BAD_SUBSTREAMID: u64 = 0x08;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let base = SimV3Config::default();

    // 1. Separate-vector MSI delivery with wired lines disconnected (`wired_irqs: false`),
    //    covering Stage-1 fault quarantine/release, GError acknowledgement, and full power-off
    //    reset + re-initialization restoring `CFG0..2`.
    {
        sut.reset_with_config("enforced", SimV3Config { msi: true, wired_irqs: false, ..base });
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().read_eventq_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0));
        seq_check_eq!(sut.hw().read_gerror_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_GERROR_IRQ, 0));
        if let Some(smmu) = sut.smmu_ref().cloned() {
            sut.hw().activate();
            smmu.cmd_dump_regs();
            sut.hw().deactivate();
        }
        seq_check!(sut.verify_invariants());

        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x6200_0000, 2, 0, 2 * PAGE_SIZE, rw, true)
        else {
            return false;
        };
        // Stage-1 fault -> EventQ MSI -> BTI enters fault mode -> release_quarantine recovers.
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.hw().event_queue_empty());
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));

        // Global error -> GError MSI -> acknowledged.
        sut.hw().inject_global_error(2);
        seq_check!(!sut.hw().global_errors_acknowledged());
        seq_check!(sut.hw().service_pending_interrupts().gerror);
        seq_check!(sut.hw().global_errors_acknowledged());

        // Power cycle: `power_on` resets `CFG0..2` to garbage, and `reinit_after_power_on`
        // must reprogram them before enabling `SMMU_IRQ_CTRL`.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check!(sut.hw().read_eventq_irq_cfg().0 != DOORBELL);
        seq_check!(sut.hw().read_gerror_irq_cfg().0 != DOORBELL);
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check_eq!(sut.hw().read_eventq_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0));
        seq_check_eq!(sut.hw().read_gerror_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_GERROR_IRQ, 0));
        seq_check!(sut.verify_invariants());

        // Both MSIs work again after power-on.
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);
        sut.hw().inject_global_error(2);
        seq_check!(sut.hw().service_pending_interrupts().gerror);
        seq_check!(sut.hw().global_errors_acknowledged());

        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 2. Combined-vector `MSI_IRQ | COMBINED_IRQ` with `wired_irqs: false`: both `EVENTQ_IRQ_CFG1`
    //    and `GERROR_IRQ_CFG1` carry `eventq_irq`, and a GError raised while an event burst has
    //    masked the shared vector is still acknowledged via `poll_combined_gerror` on unmask.
    {
        sut.reset_with_config(
            "enforced",
            SimV3Config { msi: true, wired_irqs: false, combined_irq: true, ..base },
        );
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().read_eventq_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0));
        seq_check_eq!(sut.hw().read_gerror_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0));

        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);

        // Fill more than `EVENT_RING_SIZE` records and run only the hard-IRQ handler so the shared
        // vector is masked, then raise a global error while masked and let the worker drain.
        for _ in 0..(EVENT_RING_SIZE + 8) {
            sut.hw().inject_event(QUIET_SID, EVT_C_BAD_SUBSTREAMID);
        }
        sut.hw().activate();
        seq_check!(SmmuEnv::host_interrupt_mock_trigger_handler(DEFAULT_V3_MODEL_EVENTQ_IRQ));
        seq_check!(SmmuEnv::host_interrupt_mock_is_masked(DEFAULT_V3_MODEL_EVENTQ_IRQ));
        sut.hw().inject_global_error(2);
        seq_check!(!sut.hw().global_errors_acknowledged());
        SmmuEnv::host_run_deferred_work();
        sut.hw().deactivate();
        seq_check!(!SmmuEnv::host_interrupt_mock_is_masked(DEFAULT_V3_MODEL_EVENTQ_IRQ));
        seq_check!(sut.hw().event_queue_empty());
        seq_check!(sut.hw().global_errors_acknowledged());
        seq_check!(sut.verify_invariants());

        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 3. `OFF_AT_BOOT | MSI_IRQ` with `wired_irqs: false`: creates BTIs while powered off, then
    //    validates `IDR0.MSI` + `OAS` and programs `CFG0..2` on first `reinit_after_power_on`.
    {
        sut.reset_with_config(
            "enforced",
            SimV3Config { msi: true, wired_irqs: false, powered_at_boot: false, ..base },
        );
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().off_access_count(), 0);
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check_eq!(sut.hw().read_eventq_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0));
        seq_check_eq!(sut.hw().read_gerror_irq_cfg(), (DOORBELL, DEFAULT_V3_MODEL_GERROR_IRQ, 0));
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);
        sut.hw().inject_global_error(2);
        seq_check!(sut.hw().service_pending_interrupts().gerror);
        seq_check!(sut.hw().global_errors_acknowledged());

        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4. Negative refusals (hardware untouched and zero leaked pages) and >48-bit OAS doorbell.
    // 4a. Non-EDGE_RISING IRQ flags with `MSI_IRQ` -> `INVALID_ARGS`.
    for bad_flags in
        [ArmSmmuIrqFlags::ACTIVE_HIGH, ArmSmmuIrqFlags::ACTIVE_LOW, ArmSmmuIrqFlags::FALLING_EDGE]
    {
        sut.reset_with_config("enforced", SimV3Config { msi: true, ..base });
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        sut.set_irq_flags(Some(bad_flags));
        seq_check_eq!(sut.create_smmu(), Err(Status::INVALID_ARGS));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4b. Missing or malformed platform `SETSPI_NSR` doorbell -> `NOT_SUPPORTED`.
    for bad_doorbell in [None, Some(0), Some(0x0588_0042), Some(1u64 << 56)] {
        sut.reset_with_config("enforced", SimV3Config { msi: true, ..base });
        let _doorbell_guard = DoorbellGuard::set(bad_doorbell);
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4c. `IDR0.MSI == 0` at boot -> `NOT_SUPPORTED`.
    {
        sut.reset_with_config("enforced", SimV3Config { msi: false, ..base });
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4d. `IDR0.MSI == 0` on `OFF_AT_BOOT` first resume -> `NOT_SUPPORTED`, leaving hardware
    //     safed (aborting) and clean on teardown.
    {
        sut.reset_with_config(
            "enforced",
            SimV3Config { msi: false, powered_at_boot: false, ..base },
        );
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().read_gbpa() & (1 << 20), 1 << 20);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4e. Doorbell physical address `>= 2^OAS` at boot and on `OFF_AT_BOOT` first resume ->
    //     `NOT_SUPPORTED`. (`oas = 1` is 36 bits.)
    {
        const DOORBELL_ABOVE_36B: u64 = 1u64 << 36;
        sut.reset_with_config("enforced", SimV3Config { msi: true, oas: 1, ..base });
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL_ABOVE_36B));
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);

        sut.reset_with_config(
            "enforced",
            SimV3Config { msi: true, oas: 1, powered_at_boot: false, ..base },
        );
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4f. Doorbell above 48 bits (`50`-bit address) succeeds on 52-bit `SMMU_IDR5.OAS` (`oas = 6`)
    //     because `*_IRQ_CFG0.ADDR[55:2]` supports the full hardware `OAS` (unlike 48-bit stage-1
    //     PTEs), and is rejected with `NOT_SUPPORTED` on 48-bit `OAS` (`oas = 5`).
    {
        const DOORBELL_50B: u64 = (1u64 << 50) + 0x40;
        let _doorbell_guard = DoorbellGuard::set(Some(DOORBELL_50B));

        sut.reset_with_config(
            "enforced",
            SimV3Config { msi: true, wired_irqs: false, oas: 6, ..base },
        );
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(
            sut.hw().read_eventq_irq_cfg(),
            (DOORBELL_50B, DEFAULT_V3_MODEL_EVENTQ_IRQ, 0)
        );
        seq_check_eq!(
            sut.hw().read_gerror_irq_cfg(),
            (DOORBELL_50B, DEFAULT_V3_MODEL_GERROR_IRQ, 0)
        );
        sut.hw().inject_global_error(2);
        seq_check!(sut.hw().service_pending_interrupts().gerror);
        seq_check!(sut.hw().global_errors_acknowledged());
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);

        sut.reset_with_config("enforced", SimV3Config { msi: true, oas: 5, ..base });
        sut.set_msi_irq(true);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.hw().cmd_count(), 0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 4g. `Disabled` mode ignores `MSI_IRQ` and missing platform doorbell without touching HW.
    {
        sut.reset_with_config("disabled", SimV3Config { msi: false, ..base });
        let _doorbell_guard = DoorbellGuard::set(None);
        sut.set_msi_irq(true);
        sut.set_irq_flags(Some(ArmSmmuIrqFlags::ACTIVE_HIGH));
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().read_cr0(), 0);
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }
    true
}
