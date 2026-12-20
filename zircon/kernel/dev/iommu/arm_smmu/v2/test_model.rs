// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! SMMUv2 MMIO hardware simulation model (`SimSmmuV2`) and native Rust
//! [`SmmuUnderTest`] harness (`RustSmmuV2Harness`).
//!
//! Pairs the SMMUv2 global (`GR0`, `GR1`) and per-Context-Bank (`CB0..CBn`) register file with
//! the architecture-version-agnostic [`SimPhysMem`], [`SimStage1TlbAndPwc`], and
//! [`AbstractIommuSpec`] from `common::test_model`.

use core::ffi::{c_char, c_void};

use fbl::RefPtr;
use kalloc::prelude::*;
use zbi::{
    ArmSmmuIrqFlags, ArmSmmuV2Flags, DcfgArmSmmuIrq, DcfgArmSmmuV2Driver, DcfgArmSmmuV2Params,
    KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS, KERNEL_DRIVER_SMMU_MAX_IRQS,
};
use zx_status::Status;

use crate::arm_smmu::common::constants::{
    IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE_USIZE,
};
use crate::arm_smmu::common::env::{SmmuPage, TableCacheEvent};
pub use crate::arm_smmu::common::host_env::TestPoint;
use crate::arm_smmu::common::test_model::concurrent::{
    MtHarness, MtOutcome, MtPowerStep, MtRound, is_reported_fault, run_round,
};
use crate::arm_smmu::common::test_model::{
    AbstractIommuSpec, AccessPrivilege, BtiHandle, DmaFaultType, DmaTranslationResult, HwUse,
    MAX_MODEL_BTIS, MAX_MODEL_PMTS, MAX_SIM_CONTEXT_BANKS, PmtHandle, SimPhysMem,
    SimStage1TlbAndPwc, SmmuUnderTest, Stage1CbConfig, Stage1Root, SyncScope, VALID_ADDR_MASK,
};
use crate::arm_smmu::common::translation_table::table_slice;
use crate::arm_smmu::common::vmsav8_64::{
    make_page_entry, make_table_entry, write_pte, zero_table_page,
};
use crate::arm_smmu::common::{
    ArmSmmuMode, PAGE_SIZE, QueryAddressResult, RequireContiguousMapping, SmmuEnv, SmmuPinnedVmo,
    ZX_MAX_NAME_LEN, get_smmu_mode_cstr, validate_smmu_mode_cstr, zx_iommu_desc_arm_smmu_t,
};
use crate::arm_smmu::v2::{SmmuV2, SmmuV2Bti, SmmuV2Pmt};

/// Default MMIO physical base address for [`RustSmmuV2Harness`].
pub const DEFAULT_RUST_MODEL_MMIO_PHYS: u64 = 0x0a00_0000;
/// Default global fault IRQ vector for [`RustSmmuV2Harness`].
pub const DEFAULT_RUST_MODEL_GLOBAL_IRQ: u32 = 100;
/// Default base context fault IRQ vector for [`RustSmmuV2Harness`].
pub const DEFAULT_RUST_MODEL_BASE_CB_IRQ: u32 = 108;
/// Default interrupt table slot for [`RustSmmuV2Harness`].
pub const DEFAULT_RUST_MODEL_IRQ_SLOT: u32 = 0;

/// Invalidation scope tag for operations posted through the SMMUv2 global register space
/// (`TLBIALLNSNH` and friends). Context bank registers use the context bank index as their tag.
const GLOBAL_INVAL_SCOPE: u32 = u32::MAX;

/// Default number of context banks in a simulated SMMU ([`SimHardwareConfig::num_cb`]).
pub const DEFAULT_SIM_NUM_CB: u32 = 8;
/// Default number of stream match register groups ([`SimHardwareConfig::num_smrg`]).
pub const DEFAULT_SIM_NUM_SMRG: u32 = 32;

// Local SMMUv2 register field constants for the hardware model (ARM IHI 0062D.c).
const SMR_VALID: u32 = 1 << 31;
const S2CR_TYPE_SHIFT: u32 = 16;
const S2CR_TYPE_MASK: u32 = 0x3;
const S2CR_TYPE_TRANSLATION: u32 = 0;
const S2CR_TYPE_BYPASS: u32 = 1;
const S2CR_CBNDX_MASK: u32 = 0xff;
const SCR0_CLIENTPD: u32 = 1 << 0;
const SCR0_GFIE: u32 = 1 << 2;
const SCR0_USFCFG: u32 = 1 << 10;
const SCR0_MTCFG: u32 = 1 << 20;
const SCTLR_M: u32 = 1 << 0;
const SCTLR_CFIE: u32 = 1 << 6;
const TCR_EPD0: u32 = 1 << 7;
const CBAR_TYPE_SHIFT: u32 = 16;
const CBAR_TYPE_MASK: u32 = 0b11;
const CBA2R_VA64: u32 = 1 << 0;
/// `FSR.FORMAT = 0b10` (bits [10:9]): AArch64 translation table format (IHI 0062D.c §16.5.9).
const FSR_FORMAT_AARCH64: u32 = 0b10 << 9;

/// Stream ID ranges probed while the SMMU is in `HwUse::Prepared` to verify every transaction
/// faults (covering low test stream IDs `0..0x30` and handoff/high test stream IDs `0x100..0x130`).
const PREPARED_PROBE_SID_RANGES: [core::ops::Range<u16>; 2] = [0..0x30, 0x100..0x130];
/// Representative IOVAs probed in `HwUse::Prepared` (first non-zero page and a 2 MiB-aligned page).
const PREPARED_PROBE_IOVAS: [u64; 2] = [0x1000, 0x20_0000];

/// Hardware configuration parameters for a simulated SMMUv2 instance.
#[derive(Clone, Copy, Debug)]
pub struct SimHardwareConfig {
    /// The major part of the implementation's revision, `IDR7.MAJOR` (default `2`). Not the
    /// version of the architecture, whatever the field's name here suggests.
    pub major_version: u32,
    /// Whether Stream Matching is supported (`IDR0.SMS`, default `true`).
    pub sms: bool,
    /// Number of context bank interrupts (`IDR0.NUMIRPT`, default `1`).
    pub numirpt: u32,
    /// Number of stream match register groups (`IDR0.NUMSMRG`, default `32`).
    pub num_smrg: u32,
    /// Number of context banks (`IDR1.NUMCB`, default `8`).
    pub num_cb: u32,
    /// Number of stage-2-only context banks (`IDR1.NUMS2CB`, default `0`). Only shows the driver
    /// the ID field; stage 2 banks are not modelled.
    pub nums2cb: u32,
    /// Number of implemented stream ID bits (`IDR0.NUMSIDB`, default `15`). Stream match
    /// registers implement, and match on, only this many ID and mask bits.
    pub num_sid_bits: u32,
    /// Stage-1 translation support (`IDR0.S1P`, default `true`).
    pub s1p: bool,
    /// Stage-2 translation support (`IDR0.S2P`, default `true`).
    pub s2p: bool,
    /// Advertise Extended Stream ID support (`IDR0.EXIDS`, default `false`).
    ///
    /// Extended stream IDs themselves are not modelled: this only lets a test check how the
    /// driver reacts to the ID bit. If the driver then enables them (`sCR0.EXIDENABLE`), the
    /// model records a hazard.
    pub exids: bool,
    /// 64 KiB page shift (`IDR1.PAGESIZE`, default `false` = 4 KiB).
    pub pgshift_is_64k: bool,
    /// Whether to honour `SMMU_CBn_TCR2.PASize` (stage 1 output address size). Default `true`.
    ///
    /// The model's registers reset to zero, and a zero `TCR2` selects a 32-bit output size,
    /// which fails every mapping above 4 GiB: a driver which does not program the field does
    /// not get far. `TCR2.AS` (8-bit or 16-bit ASIDs) is honoured whatever this says.
    pub enforce_tcr2_fields: bool,
    /// `SMMU_IDR2.PTFSv8_4kB`: the AArch64 translation format with 4KB pages is implemented
    /// (default `true`).
    pub aarch64_4kb: bool,
    /// `SMMU_IDR2.UBS`: encoded upstream bus size (`0..=5` = 32, 36, 40, 42, 44, 49 bits,
    /// `0xf` = 64 bits; default `5` = 49 bits).
    pub ubs: u32,
    /// `SMMU_IDR2.OAS`: encoded downstream output address size (`0..=5` = 32, 36, 40, 42, 44,
    /// 48 bits; default `5` = 48 bits).
    pub oas: u32,
    /// Whether the model has power when it is reset (default `true`). If not, it is as the
    /// kernel finds an SMMU which is off at boot, and the boot data says so and what it is.
    pub powered_at_boot: bool,
    /// For a model which is off at boot: the boot data promises four stream match register
    /// groups, two context banks and one stream ID bit fewer than the hardware has
    /// (default `false`).
    pub promise_less: bool,
    /// How many of the hardware's stream match register groups the boot data gives the OS
    /// (`num_smr_override`), if not all of them (default `None`). The rest belong to firmware:
    /// any access to their registers by the driver is reported, the model does not follow them,
    /// and after a power cycle they hold what their owner restored, which the driver must leave
    /// alone.
    pub os_num_smrg: Option<u32>,
    /// How many of the hardware's context banks the boot data gives the OS
    /// (`num_context_banks_override`), if not all of them (default `None`).
    pub os_num_cb: Option<u32>,
    /// Override for the peripheral-map size registered with `host_env` (`None` uses the full
    /// `2 * page_size * num_pages` hardware aperture).
    pub mapped_mmio_size_override: Option<u64>,
    /// Whether this instance is an Arm CoreLink MMU-500-family SMMUv2 (`MMU_500` in `params`,
    /// resetting OS banks' `ACTLR` with `CMTLB | CPRE` and `r2p0+` `sACR` with `CACHE_LOCK`).
    pub mmu500: bool,
    /// Simulates Secure `SMMU_SACR.CACHE_LOCK == 1` keeping Non-secure `SMMU_sACR.CACHE_LOCK`
    /// (bit 26) read-only stuck at `1` so Non-secure `ACTLR` writes are ignored.
    pub acr_cache_lock_ro: bool,
    /// Optional mask of implemented `SMMU_SMRn.MASK` bits (`None` implements all `num_sid_bits`
    /// bits; unimplemented bits are RAZ/WI per IHI 0062D.c section 9.6.25).
    pub smr_implemented_mask: Option<u16>,
    /// Optional mask of implemented `SMMU_SMRn.ID` bits (`None` implements all `num_sid_bits`
    /// bits; unimplemented bits are RAZ/WI per IHI 0062D.c section 9.6.25).
    pub smr_implemented_id: Option<u16>,
}

impl SimHardwareConfig {
    /// Encoded `IDR1.NUMPAGENDXB` (`Number of pages = 2^(NUMPAGENDXB + 1)`), sized so that
    /// `num_cb` context bank pages fit while keeping at least 16 pages (`NUMPAGENDXB = 3`).
    #[inline]
    pub const fn numpagendxb(&self) -> u32 {
        if self.num_cb <= 16 {
            3
        } else if self.num_cb <= 32 {
            4
        } else if self.num_cb <= 64 {
            5
        } else {
            6
        }
    }

    /// Number of pages in each half of the SMMUv2 MMIO aperture (`2^(NUMPAGENDXB + 1)`).
    #[inline]
    pub const fn num_pages(&self) -> u64 {
        1u64 << (self.numpagendxb() + 1)
    }

    /// Page size in bytes (`65536` when `pgshift_is_64k`, `4096` otherwise).
    #[inline]
    pub const fn page_size(&self) -> u64 {
        if self.pgshift_is_64k { 65536 } else { 4096 }
    }
}

impl Default for SimHardwareConfig {
    fn default() -> Self {
        Self {
            major_version: 2,
            sms: true,
            numirpt: 1,
            num_smrg: DEFAULT_SIM_NUM_SMRG,
            num_cb: DEFAULT_SIM_NUM_CB,
            nums2cb: 0,
            num_sid_bits: 15,
            s1p: true,
            s2p: true,
            exids: false,
            pgshift_is_64k: false,
            enforce_tcr2_fields: true,
            powered_at_boot: true,
            aarch64_4kb: true,
            ubs: 5,
            oas: 5,
            promise_less: false,
            os_num_smrg: None,
            os_num_cb: None,
            mapped_mmio_size_override: None,
            mmu500: false,
            acr_cache_lock_ro: false,
            smr_implemented_mask: None,
            smr_implemented_id: None,
        }
    }
}

/// Which fault interrupt handlers [`SimSmmuV2::service_pending_interrupts`] ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServicedInterrupts {
    /// Whether the global fault handler ran.
    pub global: bool,
    /// Bit `n` is set if context bank `n`'s fault handler ran.
    pub contexts: u128,
}

/// Simulated SMMUv2 `GR0` global register space.
#[derive(Clone, Copy)]
struct Gr0Regs {
    cr0: u32,
    cr2: u32,
    acr: u32,
    idr0: u32,
    idr1: u32,
    idr2: u32,
    idr7: u32,
    gfar: u64,
    gfsr: u32,
    gfsynr0: u32,
    gfsynr1: u32,
    gfsynr2: u32,
    smr: [u32; MAX_SIM_CONTEXT_BANKS],
    s2cr: [u32; MAX_SIM_CONTEXT_BANKS],
}

impl Gr0Regs {
    fn reset(&mut self) {
        self.cr0 = 0x1; // CLIENTPD = 1 on reset
        self.cr2 = 0;
        self.acr = 0;
        self.idr0 = 0;
        self.idr1 = 0;
        self.idr2 = 0;
        self.idr7 = 0;
        self.gfar = 0;
        self.gfsr = 0;
        self.gfsynr0 = 0;
        self.gfsynr1 = 0;
        self.gfsynr2 = 0;
        self.smr.fill(0);
        self.s2cr.fill(0);
    }
}

/// Simulated SMMUv2 `GR1` global register space.
#[derive(Clone, Copy)]
struct Gr1Regs {
    cbar: [u32; MAX_SIM_CONTEXT_BANKS],
    cbfrsynra: [u32; MAX_SIM_CONTEXT_BANKS],
    cba2r: [u32; MAX_SIM_CONTEXT_BANKS],
}

impl Gr1Regs {
    fn reset(&mut self) {
        self.cbar.fill(0);
        self.cbfrsynra.fill(0);
        self.cba2r.fill(0);
    }
}

/// Simulated SMMUv2 per-Context-Bank register space.
#[derive(Clone, Copy, Default)]
struct ContextBankRegs {
    sctlr: u32,
    actlr: u32,
    tcr2: u32,
    ttbr0: u64,
    ttbr1: u64,
    tcr: u32,
    prrr_mair0: u32,
    nmrr_mair1: u32,
    contextidr: u32,
    fsr: u32,
    far: u64,
    ipafar: u64,
    fsynr0: u32,
    fsynr1: u32,
    /// Whether a `TLBSYNC` has been written whose completion has not yet been read back.
    sync_active: bool,
    tlb_poll_remaining: u32,
    /// Set when `TCR.EPD0` transitions `0 -> 1` while `SCTLR.M == 1`; cleared when a `TLBSYNC`
    /// (or global `sTLBGSYNC`) completes. Writing `TTBR0` while set violates IHI 0062D.c
    /// section 5.1 (an in-flight walk under the old `TCR` could observe the new `TTBR0`).
    epd_sync_pending: bool,
}

/// Mutable internal state of [`SimSmmuV2`], protected by a non-reentrant host [`std::sync::Mutex`]
/// so synchronous MMIO, PMM, and interrupt callbacks never alias an outer `&SimSmmuV2` reference
/// and `&SimSmmuV2` is `Send` across [`crate::arm_smmu::common::host_env::run_concurrently`]
/// threads.
struct SimSmmuV2State {
    cfg: SimHardwareConfig,
    smr_implemented_mask: u32,
    /// Whether a `sTLBGSYNC` has been written whose completion has not yet been read back.
    global_sync_active: bool,
    tlbg_poll_remaining: u32,
    zbi_config: DcfgArmSmmuV2Driver,
    gr0: Gr0Regs,
    gr1: Gr1Regs,
    cbs: [ContextBankRegs; MAX_SIM_CONTEXT_BANKS],
    /// Stream match register groups which were set up "by the bootloader" before the driver
    /// started. The driver adopts these without changing how they route, so the routing
    /// invariants in [`Self::check_routing`] do not apply to them.
    bootloader_smrg: [bool; MAX_SIM_CONTEXT_BANKS],
    /// Whether the model has power. Without it there are no registers to access, and any
    /// access is reported.
    powered: bool,
    /// Number of register accesses made while the model had no power.
    off_access_count: usize,
    /// Number of register accesses made, with or without power.
    access_count: usize,
    /// Translation has stopped, or the power has gone, and nobody is keeping the TLB up to
    /// date: what it holds is unknown until every entry has been invalidated. Until then the
    /// model does not follow the context banks. See [`SimSmmuV2::stop_translating`].
    tlb_unknown: bool,
    /// An invalidation of every TLB entry has been written since `tlb_unknown` was set, and
    /// awaits the completion of a global sync.
    /// Whether a `TLBIALLNSNH` has been posted and not yet latched by a `TLBGSYNC`.
    tlbi_all_pending: bool,
    /// Whether a `TLBIALLNSNH` has been latched by `TLBGSYNC` and is awaiting `TLBGSTATUS`
    /// completion.
    tlbi_all_syncing: bool,
    /// The driver has stopped using the hardware, or the hardware has been reset, and no
    /// invalidation of every TLB entry has completed since. Until one has, no context bank may
    /// be enabled with a translation table walk enabled. See
    /// [`SimSmmuV2::note_driver_stopped`].
    enable_awaits_flush: bool,
    /// Stream match registers which have been written since the model was last powered on.
    /// Until then they hold their UNKNOWN reset values.
    smr_written: [bool; MAX_SIM_CONTEXT_BANKS],
    /// Context banks whose `TTBR0` has been freshly written while translation walks are disabled
    /// and has not been enabled, freed, or retired since.
    cb_ttbr0_pre_enable: [bool; MAX_SIM_CONTEXT_BANKS],
    /// Whether the model has lost and regained power since it was reset.
    power_cycled: bool,
    /// Number of writes made to `SMMU_sACR` (`GR0 + 0x010`).
    acr_writes: usize,
    /// See [`SimSmmuV2::inherit_only_reads`].
    inherit_only_reads: usize,
    /// Set while a harness, not the driver, is reading registers.
    harness_reading: bool,
    /// Context banks whose fault interrupt handler has run and whose fault worker has not
    /// (`take_pending_context_interrupts`, `run_fault_worker`).
    taken_context_irqs: u128,
    phys_mem: SimPhysMem,
    stage1_tlb: SimStage1TlbAndPwc,
}

/// SMMUv2 hardware simulation model combining `GR0`, `GR1`, and `CB[0..num_cb]` MMIO
/// registers with [`SimPhysMem`] and [`SimStage1TlbAndPwc`].
///
/// # Safety invariant
///
/// `SimSmmuV2` is only constructed via [`SimSmmuV2::new_boxed`] as a heap-pinned
/// `Pin<kalloc::Box<Self>>` (`PhantomPinned`), so its address remains stable for `host_env`
/// MMIO and PMM observer callbacks until [`Drop`], which unregisters them for `self`.
pub struct SimSmmuV2 {
    mmio_phys_base: u64,
    global_irq_num: u32,
    base_context_irq_num: u32,
    irq_slot: u32,
    state: std::sync::Mutex<std::boxed::Box<SimSmmuV2State>>,
    _pin: core::marker::PhantomPinned,
}

impl core::fmt::Debug for SimSmmuV2 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimSmmuV2")
            .field("mmio_phys_base", &self.mmio_phys_base)
            .field("global_irq_num", &self.global_irq_num)
            .field("base_context_irq_num", &self.base_context_irq_num)
            .field("irq_slot", &self.irq_slot)
            .finish_non_exhaustive()
    }
}

impl SimSmmuV2 {
    #[inline]
    fn with_state<R>(&self, f: impl FnOnce(&SimSmmuV2State) -> R) -> R {
        let state = self.state.try_lock().expect("reentrant SimSmmuV2 state borrow");
        f(&state)
    }

    #[inline]
    fn with_state_mut<R>(&self, f: impl FnOnce(&mut SimSmmuV2State) -> R) -> R {
        let mut state = self.state.try_lock().expect("reentrant SimSmmuV2 state borrow");
        f(&mut state)
    }

    /// Allocates and initializes a new pinned [`SimSmmuV2`] on the heap without activating global
    /// MMIO or PMM callbacks yet.
    pub fn new_boxed(
        mmio_phys_base: u64,
        global_irq_num: u32,
        base_context_irq_num: u32,
        irq_slot: u32,
    ) -> Result<core::pin::Pin<kalloc::Box<Self>>, Status> {
        let mut uninit = std::boxed::Box::<SimSmmuV2State>::new_uninit();
        let state_ptr = uninit.as_mut_ptr();
        // SAFETY: `state_ptr` points to a freshly allocated `SimSmmuV2State` box. All
        // integer/bool/array fields are valid when zero-filled, and `cfg` (containing
        // `Option<u32>`), `phys_mem`, and `stage1_tlb` are explicitly written via raw pointers
        // before `assume_init`.
        let state = unsafe {
            core::ptr::write_bytes(
                state_ptr.cast::<u8>(),
                0,
                core::mem::size_of::<SimSmmuV2State>(),
            );
            (&raw mut (*state_ptr).cfg).write(SimHardwareConfig::default());
            (&raw mut (*state_ptr).zbi_config.mmio_phys).write(mmio_phys_base);
            SimPhysMem::init_in_place(&raw mut (*state_ptr).phys_mem);
            SimStage1TlbAndPwc::init_in_place(&raw mut (*state_ptr).stage1_tlb);
            uninit.assume_init()
        };
        let boxed = kalloc::Box::try_new(Self {
            mmio_phys_base,
            global_irq_num,
            base_context_irq_num,
            irq_slot,
            state: std::sync::Mutex::new(state),
            _pin: core::marker::PhantomPinned,
        })
        .map_err(|_| Status::NO_MEMORY)?;
        // SAFETY: `boxed` owns a dedicated heap allocation whose pointee is `!Unpin` and is
        // never moved out of the box.
        let pinned = unsafe { core::pin::Pin::new_unchecked(boxed) };
        pinned.with_state_mut(|s| s.reset_state_with_config(SimHardwareConfig::default()));
        SmmuEnv::host_interrupt_mock_select_slot(irq_slot);
        SmmuEnv::host_interrupt_mock_reset();
        Ok(pinned)
    }

    /// Returns the hardware configuration this model was last reset with.
    #[inline]
    pub fn hardware_config(&self) -> SimHardwareConfig {
        self.with_state(|s| s.cfg)
    }

    /// Returns the MMIO physical base address of this hardware model.
    #[inline]
    pub const fn mmio_phys_base(&self) -> u64 {
        self.mmio_phys_base
    }

    /// Returns the global fault IRQ vector number of this hardware model.
    #[inline]
    pub const fn global_irq_num(&self) -> u32 {
        self.global_irq_num
    }

    /// Returns the base context fault IRQ vector number of this hardware model.
    #[inline]
    pub const fn base_context_irq_num(&self) -> u32 {
        self.base_context_irq_num
    }

    /// Returns the interrupt mock slot index of this hardware model.
    #[inline]
    pub const fn irq_slot(&self) -> u32 {
        self.irq_slot
    }

    /// Returns the total MMIO aperture size in bytes (`2 * num_pages * page_size`).
    #[inline]
    pub fn mmio_size(&self) -> u64 {
        self.with_state(|s| s.cfg.page_size() * s.cfg.num_pages() * 2)
    }

    /// Resets the hardware model and reconfigures `IDR0..IDR7` according to `cfg`.
    pub fn reset_with_config(&self, cfg: SimHardwareConfig) {
        SmmuEnv::host_clear_test_hooks();
        self.with_state_mut(|s| s.reset_state_with_config(cfg));
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        SmmuEnv::host_interrupt_mock_reset();
        self.activate();
    }

    /// Returns how many stream match register groups the OS has been given.
    pub fn os_smrgs(&self) -> u32 {
        self.with_state(|s| s.os_smrgs())
    }

    /// Returns how many context banks the OS has been given.
    pub fn os_cbs(&self) -> u32 {
        self.with_state(|s| s.os_cbs())
    }

    /// Returns `true` if every register which is not the OS's still holds what its owner put
    /// there.
    pub fn firmware_registers_untouched(&self) -> bool {
        self.with_state(|s| s.firmware_registers_untouched())
    }

    /// Returns how many times a register which the driver never writes, and so can only want
    /// to read in order to keep it across a power cycle, has been read.
    #[inline]
    pub fn inherit_only_reads(&self) -> usize {
        self.with_state(|s| s.inherit_only_reads)
    }

    /// Says whether the register accesses which follow are a harness's own and not the driver's.
    pub fn set_harness_reading(&self, reading: bool) {
        self.with_state_mut(|s| s.harness_reading = reading);
    }

    /// Tells the model that what its TLB holds is not known: the hardware has lost power, or
    /// come out of reset.
    pub fn stop_translating(&self) {
        self.with_state_mut(|s| s.stop_translating());
    }

    /// Tells the model that the driver has reported the hardware prepared for power-off.
    pub fn note_driver_stopped(&self) {
        self.with_state_mut(|s| s.enable_awaits_flush = true);
    }

    /// Removes the model's power. Its registers are gone until [`SimSmmuV2::power_on`].
    pub fn power_off(&self) {
        self.with_state_mut(|s| s.power_off());
    }

    /// Gives the model power again in its architectural reset state.
    pub fn power_on(&self) {
        self.with_state_mut(|s| s.power_on());
    }

    /// Reads a 32-bit register of context bank `cb` as the hardware holds it.
    pub fn peek_cb(&self, cb: u32, offset: u64) -> u32 {
        self.with_state_mut(|s| s.read_cb_32(cb, offset))
    }

    /// Reads `SMMU_sACR` as the hardware holds it.
    pub fn peek_gr0_acr(&self) -> u32 {
        self.with_state(|s| s.gr0.acr)
    }

    /// Returns the number of writes made to `SMMU_sACR` since the model was reset.
    pub fn acr_write_count(&self) -> usize {
        self.with_state(|s| s.acr_writes)
    }

    /// Sets `TCR2` of context bank `cb` to what a bootloader or a reset left in it, without
    /// the checks made of a value the driver writes.
    pub fn preset_cb_tcr2(&self, cb: u32, val: u32) {
        self.with_state_mut(|s| s.cbs[cb as usize].tcr2 = val);
    }

    /// Writes a 32-bit register of context bank `cb`, as a bootloader would have before the
    /// driver started.
    pub fn poke_cb(&self, cb: u32, offset: u64, val: u32) {
        self.with_state_mut(|s| s.write_cb_32(cb, offset, val));
    }

    /// Returns `true` if the model has power.
    #[inline]
    pub fn is_powered(&self) -> bool {
        self.with_state(|s| s.powered)
    }

    /// Returns the number of register accesses made while the model had no power.
    #[inline]
    pub fn off_access_count(&self) -> usize {
        self.with_state(|s| s.off_access_count)
    }

    /// Returns the number of register accesses made since the model was reset.
    pub fn register_access_count(&self) -> usize {
        self.with_state(|s| s.access_count)
    }

    /// Changes one of the model's ID registers, as hardware would appear to have done if it
    /// were read before it was ready.
    pub fn corrupt_id_registers(&self) {
        self.with_state_mut(|s| s.gr0.idr1 ^= 0x3);
    }

    /// Runs the driver's handler for each of its interrupts whether or not it is asserted or
    /// masked: an interrupt line of hardware without power is not a signal of anything.
    ///
    /// Each line is unmasked first, as it is if the interrupt was taken just before the driver
    /// masked it. A handler which then returns with its line still unmasked is reported: a
    /// line which is stuck asserted would fire again at once, for ever.
    pub fn fire_spurious_interrupts(&self) {
        self.activate();
        let os_cbs = self.os_cbs();
        // (Of the OS's banks. The interrupt line of a bank which is firmware's is not this
        // driver's to field, and it has no handler there: `foreign_line_with_handler`.)
        let lines = core::iter::once(self.global_irq_num)
            .chain((0..os_cbs).map(|cb| self.base_context_irq_num + cb));
        for line in lines {
            let was_masked = SmmuEnv::host_interrupt_mock_is_masked(line);
            if let Err(status) = SmmuEnv::unmask_interrupt(line) {
                self.with_state_mut(|s| {
                    s.stage1_tlb.record_hazard_fmt(format_args!(
                        "Failed to unmask interrupt {line:#x} for spurious delivery: {status:?}"
                    ));
                });
            }
            let ran = SmmuEnv::host_interrupt_mock_trigger(line);
            if ran && !SmmuEnv::host_interrupt_mock_is_masked(line) {
                self.with_state_mut(|s| {
                    s.stage1_tlb.record_hazard_fmt(format_args!(
                        "The handler of interrupt {line:#x} returned with its line unmasked while \
                         the SMMU was not in use"
                    ));
                });
            }
            if !ran && was_masked {
                if let Err(status) = SmmuEnv::mask_interrupt(line) {
                    self.with_state_mut(|s| {
                        s.stage1_tlb.record_hazard_fmt(format_args!(
                            "Failed to re-mask interrupt {line:#x} after spurious delivery: \
                             {status:?}"
                        ));
                    });
                }
            }
        }
        self.deactivate();
    }

    /// Returns the first interrupt line of a context bank which is not the OS's on which
    /// something has registered a handler, if any.
    pub fn foreign_line_with_handler(&self) -> Option<u32> {
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        let (os_cbs, num_cb) = self.with_state(|s| (s.os_cbs(), s.cfg.num_cb));
        (os_cbs..num_cb)
            .map(|cb| self.base_context_irq_num + cb)
            .find(|line| SmmuEnv::host_interrupt_mock_has_handler(*line))
    }

    /// Delivers the fault interrupt of context bank `cb` with nothing recorded in the bank, if
    /// its line is unmasked: an interrupt which is not a fault. Returns `true` if a handler
    /// ran.
    pub fn fire_context_interrupt_without_fault(&self, cb: u32) -> bool {
        self.with_state(|s| assert_eq!(s.cbs[cb as usize].fsr, 0));
        let line = self.base_context_irq_num + cb;
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        if SmmuEnv::host_interrupt_mock_is_masked(line) {
            return false;
        }
        self.activate();
        let ran = SmmuEnv::host_interrupt_mock_trigger(line);
        self.deactivate();
        ran
    }

    /// Runs the driver's handler, and only the handler, for every context fault interrupt which
    /// is asserted, enabled and unmasked: the interrupts have been taken, and the thread which
    /// deals with them has not run yet (`run_fault_worker`). Returns the banks. The caller has
    /// made this model the active one.
    pub fn take_pending_context_interrupts(&self) -> u128 {
        let mut taken = 0u128;
        let num_cb = self.with_state(|s| (s.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS));
        for cb in 0..num_cb {
            let deliverable = self.with_state(|s| {
                s.context_irq_deliverable(cb, self.irq_slot, self.base_context_irq_num)
            });
            if deliverable
                && SmmuEnv::host_interrupt_mock_trigger_handler(
                    self.base_context_irq_num + (cb as u32),
                )
            {
                taken |= 1u128 << cb;
            }
        }
        self.with_state_mut(|s| s.taken_context_irqs |= taken);
        taken
    }

    /// Runs the driver's fault worker, as its thread would once it was scheduled. Returns the
    /// banks, of those whose interrupt had been taken, whose `FSR` transitioned from non-zero
    /// before the worker ran to zero afterwards: the ones it actually consumed and delivered a
    /// fault for. The caller has made this model the active one.
    pub fn run_fault_worker(&self) -> u128 {
        let before_fsr = self.with_state_mut(|s| {
            let num_cb = (s.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
            let mut before_fsr = 0u128;
            for cb in 0..num_cb {
                if (s.taken_context_irqs & (1u128 << cb)) != 0 && s.cbs[cb].fsr != 0 {
                    before_fsr |= 1u128 << cb;
                }
            }
            s.taken_context_irqs = 0;
            before_fsr
        });
        SmmuEnv::host_run_deferred_work();
        self.with_state(|s| {
            let num_cb = (s.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
            let mut with_fault = 0u128;
            for cb in 0..num_cb {
                if (before_fsr & (1u128 << cb)) != 0 && s.cbs[cb].fsr == 0 {
                    with_fault |= 1u128 << cb;
                }
            }
            with_fault
        })
    }

    /// Clears any `taken_context_irqs` bits for banks whose `FSR` has already been cleared (for
    /// example when deferred work drained indirectly).
    pub fn reconcile_taken_context_irqs(&self) {
        self.with_state_mut(|s| {
            let num_cb = (s.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
            for cb in 0..num_cb {
                if s.cbs[cb].fsr == 0 {
                    s.taken_context_irqs &= !(1u128 << cb);
                }
            }
        });
    }

    /// Returns the physical address of the register at `offset` in context bank `cb`'s page,
    /// for a test hook at an access to it.
    pub fn cb_reg_paddr(&self, cb: u32, offset: u64) -> u64 {
        self.with_state(|s| {
            let page_size = s.cfg.page_size();
            self.mmio_phys_base + page_size * (s.cfg.num_pages() + u64::from(cb)) + offset
        })
    }

    /// Returns the physical address of the register at `offset` in global register space 0.
    pub fn gr0_reg_paddr(&self, offset: u64) -> u64 {
        self.mmio_phys_base + offset
    }

    /// Returns whether the fault interrupt line of context bank `cb` is masked.
    pub fn context_line_masked(&self, cb: u32) -> bool {
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        SmmuEnv::host_interrupt_mock_is_masked(self.base_context_irq_num + cb)
    }

    /// Returns the first of the OS's interrupt lines which is not masked, if any.
    pub fn first_unmasked_line(&self) -> Option<u32> {
        let os_cbs = self.os_cbs();
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        core::iter::once(self.global_irq_num)
            .chain((0..os_cbs).map(|cb| self.base_context_irq_num + cb))
            .find(|line| !SmmuEnv::host_interrupt_mock_is_masked(*line))
    }

    /// Activates this hardware model's MMIO region, PMM observer callbacks, interrupt table slot,
    /// and PMM allocation limit.
    pub fn activate(&self) {
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        let mmio_size = self.with_state(|s| {
            s.phys_mem.activate_allocation_limit();
            s.cfg
                .mapped_mmio_size_override
                .unwrap_or_else(|| s.cfg.page_size() * s.cfg.num_pages() * 2)
        });
        let ctx = core::ptr::from_ref(self).cast_mut().cast::<c_void>();
        // SAFETY: `self` is heap-pinned inside `Pin<kalloc::Box<SimSmmuV2>>`, mutates interior
        // state strictly through `UnsafeCell<SimSmmuV2State>`, and unregisters its MMIO and PMM
        // callbacks in `Drop`.
        unsafe {
            SmmuEnv::host_register_mmio_handler(
                self.mmio_phys_base,
                mmio_size,
                ctx,
                Self::mmio_read32_cb,
                Self::mmio_write32_cb,
                Self::mmio_read64_cb,
                Self::mmio_write64_cb,
            );
            SmmuEnv::host_register_pmm_observers(
                ctx,
                Self::pmm_on_pte_write_cb,
                Self::pmm_on_cache_clean_cb,
                Self::pmm_on_page_free_cb,
                Self::pmm_on_page_alloc_cb,
            );
            SmmuEnv::host_set_unpin_observer(Self::pmm_on_page_unpinned_cb);
            SmmuEnv::host_set_table_cache_observer(Self::table_cache_cb);
        }
    }

    /// Saves the current PMM allocation limit back into `phys_mem` after an operation.
    #[inline]
    pub fn deactivate(&self) {
        self.with_state_mut(|s| s.phys_mem.save_allocation_limit());
    }

    /// Populates `zbi_config` in place matching this hardware model's MMIO base, IRQ numbers,
    /// and `handoff_smrs`.
    pub fn prepare_zbi_config(&self, handoff_smrs: &[u32]) {
        self.with_state_mut(|s| {
            s.prepare_zbi_config(
                handoff_smrs,
                self.mmio_phys_base,
                self.global_irq_num,
                self.base_context_irq_num,
            )
        });
    }

    /// Mutates the prepared [`DcfgArmSmmuV2Driver`] in place via `alter`.
    pub fn alter_zbi_config(&self, alter: impl FnOnce(&mut DcfgArmSmmuV2Driver)) {
        self.with_state_mut(|s| alter(&mut s.zbi_config));
    }

    /// Returns a copy of the [`DcfgArmSmmuV2Driver`] prepared by [`Self::prepare_zbi_config`].
    #[inline]
    pub fn zbi_config(&self) -> DcfgArmSmmuV2Driver {
        self.with_state(|s| s.zbi_config)
    }

    /// Preconfigures a bootloader SMRG and optional Context Bank before `SmmuV2::create`.
    #[allow(clippy::too_many_arguments)]
    pub fn preconfigure_bootloader_smrg(
        &self,
        smrg_idx: u32,
        sid: u16,
        mask: u16,
        s2cr_type: u32,
        cb_ndx: u32,
        cbar_type: u32,
        sctlr_m: bool,
        va64: bool,
        configure_cb: bool,
    ) {
        self.with_state_mut(|s| {
            s.preconfigure_bootloader_smrg(
                smrg_idx,
                sid,
                mask,
                s2cr_type,
                cb_ndx,
                cbar_type,
                sctlr_m,
                va64,
                configure_cb,
            );
        });
    }

    /// Directly sets simulated `SMMU_SMRn` without modifying `sCR0.CLIENTPD` or triggering
    /// `write_gr0_32` routing checks (used to model post-reset UNKNOWN `SMRn` contents).
    pub fn poke_gr0_smr(&self, idx: u32, val: u32) {
        self.with_state_mut(|s| s.poke_gr0_smr(idx, val));
    }

    /// Returns the memory type (as a `MemAttr` encoding, IHI 0062D.c section 9.4) with which a
    /// transaction of `stream_id` which the device presents as `incoming` leaves the SMMU, by
    /// the rules of section 2.4, or `None` if the stream is not routed to a context bank.
    ///
    /// Only what the driver's configurations use is modelled: a stage 1 context bank with
    /// stage 2 bypass. `S2CR` makes the first transformation (if its `MTCFG` is set); then
    /// either the bank's `SCTLR` (bank not translating, and its `MTCFG` set) or the translation
    /// table, by `MAIR0` attribute 0 (bank translating), gives the stage 1 type; and `CBAR`
    /// supplies the stage 2 type, which can only strengthen it.
    pub fn downstream_memattr(&self, stream_id: u16, incoming: u8) -> Option<u8> {
        self.with_state(|s| s.downstream_memattr(stream_id, incoming))
    }

    /// Finds the Context Bank index currently serving `stream_id` in `GR0_SMR` / `GR0_S2CR`.
    pub fn find_context_bank_for_stream_id(&self, stream_id: u16) -> Option<u32> {
        self.with_state(|s| s.find_context_bank_for_stream_id(stream_id))
    }

    /// Runs the driver's handler for every fault interrupt which is asserted, enabled and
    /// unmasked, and reports which ones ran.
    pub fn service_pending_interrupts(&self) -> ServicedInterrupts {
        let mut serviced = ServicedInterrupts::default();
        self.activate();
        let (global_deliverable, num_cb) = self.with_state(|s| {
            (s.global_irq_deliverable(self.irq_slot, self.global_irq_num), s.effective_num_cb())
        });
        if global_deliverable {
            serviced.global = SmmuEnv::host_interrupt_mock_trigger(self.global_irq_num);
            if serviced.global {
                self.with_state_mut(|s| {
                    if s.global_irq_deliverable(self.irq_slot, self.global_irq_num) {
                        let gfsr = s.gr0.gfsr;
                        s.stage1_tlb.record_hazard_fmt(format_args!(
                            "Global fault handler returned with the interrupt still asserted, \
                             enabled and unmasked (GFSR={gfsr:#x}): it would fire again immediately"
                        ));
                    }
                });
            }
        }
        for cb in 0..num_cb {
            if !self.with_state(|s| {
                s.context_irq_deliverable(cb, self.irq_slot, self.base_context_irq_num)
            }) {
                continue;
            }
            if SmmuEnv::host_interrupt_mock_trigger(self.base_context_irq_num + (cb as u32)) {
                serviced.contexts |= 1u128 << cb;
                self.with_state_mut(|s| {
                    if s.context_irq_deliverable(cb, self.irq_slot, self.base_context_irq_num) {
                        let fsr = s.cbs[cb].fsr;
                        s.stage1_tlb.record_hazard_fmt(format_args!(
                            "Context {cb} fault handler returned with the interrupt still \
                             asserted, enabled and unmasked (FSR={fsr:#x}): it would fire again \
                             immediately"
                        ));
                    }
                });
            }
        }
        self.with_state_mut(|s| s.taken_context_irqs &= !serviced.contexts);
        if serviced.global || serviced.contexts != 0 {
            self.reconcile_taken_context_irqs();
        }
        self.deactivate();
        serviced
    }

    /// Records a global fault with a syndrome chosen by the test, then delivers the global fault
    /// interrupt if the driver has it enabled and unmasked. Returns `true` if the handler ran.
    pub fn inject_global_fault_irq(
        &self,
        gfsr: u32,
        gfar: u64,
        gfsynr0: u32,
        gfsynr1: u32,
    ) -> bool {
        self.with_state_mut(|s| s.latch_global_fault(gfsr, gfar, gfsynr0, gfsynr1));
        self.service_pending_interrupts().global
    }

    /// Records a context fault on `cb_idx` with a syndrome chosen by the test, then delivers
    /// every fault interrupt the driver has enabled and unmasked. Reports which handlers ran.
    pub fn inject_context_fault_irq(
        &self,
        cb_idx: u32,
        fsr: u32,
        far: u64,
        fsynr0: u32,
        cbfrsynra_sid: u16,
    ) -> ServicedInterrupts {
        let cb = cb_idx as usize;
        self.with_state_mut(|s| {
            assert!(cb < s.cfg.num_cb as usize);
            s.latch_context_fault(cb, fsr, far, fsynr0, cbfrsynra_sid);
        });
        self.service_pending_interrupts()
    }

    /// Returns `true` if the global fault address and syndrome registers are all zero.
    pub fn global_fault_syndrome_is_clear(&self) -> bool {
        self.with_state(|s| s.gr0.gfar == 0 && s.gr0.gfsynr0 == 0 && s.gr0.gfsynr1 == 0)
    }

    /// Invokes the registered context fault interrupt handler of `cb` directly (even if the line
    /// was masked, modelling an in-flight GIC delivery) without draining deferred `fault_worker`
    /// items yet.
    pub(crate) fn force_context_irq_handler_only(&self, cb: u32) -> bool {
        let line = self.base_context_irq_num + cb;
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        self.activate();
        let ran = SmmuEnv::host_interrupt_mock_force_trigger_handler(line);
        self.deactivate();
        ran
    }

    /// Runs a single queued deferred work item with this hardware model active.
    pub(crate) fn run_one_deferred_work(&self) -> bool {
        self.activate();
        let ran = SmmuEnv::host_run_one_deferred_work();
        self.deactivate();
        ran
    }

    /// Drains all queued deferred work items with this hardware model active.
    pub(crate) fn run_deferred_work(&self) {
        self.activate();
        SmmuEnv::host_run_deferred_work();
        self.reconcile_taken_context_irqs();
        self.deactivate();
    }

    /// Records a context fault without delivering interrupts.
    pub fn latch_context_fault(&self, cb: usize, fsr: u32, far: u64, fsynr0: u32, sid: u16) {
        self.with_state_mut(|s| s.latch_context_fault(cb, fsr, far, fsynr0, sid));
    }

    /// Simulates one access by a device. If it faults, the fault is recorded as the hardware
    /// would record it and the fault interrupt is delivered if enabled and unmasked.
    pub fn device_access(
        &self,
        stream_id: u16,
        iova: u64,
        access_perms: u32,
    ) -> (DmaTranslationResult, ServicedInterrupts) {
        let res =
            self.with_state_mut(|s| s.device_access_latch_only(stream_id, iova, access_perms));
        let serviced = self.service_pending_interrupts();
        (res, serviced)
    }

    /// Simulates a hardware DMA translation for `(stream_id, iova, access_perms)`.
    pub fn translate_dma(
        &self,
        stream_id: u16,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        self.with_state_mut(|s| s.translate_dma(stream_id, iova, access_perms))
    }

    /// Checks the invariants that must hold whenever no driver operation is in progress.
    pub fn verify_quiescent(&self) -> bool {
        self.with_state_mut(|s| s.stage1_tlb.verify_quiescent(&s.phys_mem))
    }

    /// Returns `true` if an ordering or coherency hazard has been detected.
    pub fn has_hazard(&self) -> bool {
        self.with_state(|s| s.stage1_tlb.has_hazard())
    }

    /// Returns the description of the first detected hazard, or `""` if none.
    pub fn hazard_reason(&self) -> std::string::String {
        self.with_state(|s| std::string::String::from(s.stage1_tlb.hazard_reason()))
    }

    /// Returns `true` if any recorded hazard contains `needle`.
    pub fn hazards_contain(&self, needle: &str) -> bool {
        self.with_state(|s| s.stage1_tlb.hazards().contains(needle))
    }

    /// Returns the number of hazards detected since the last reset or clear.
    pub fn hazard_count(&self) -> usize {
        self.with_state(|s| s.stage1_tlb.hazards().count())
    }

    /// Clears any recorded hazard state.
    pub fn clear_hazard(&self) {
        self.with_state_mut(|s| s.stage1_tlb.clear_hazard());
    }

    /// Records a formatted hazard on the underlying [`SimStage1TlbAndPwc`].
    pub fn record_hazard_fmt(&self, args: core::fmt::Arguments<'_>) {
        self.with_state_mut(|s| s.stage1_tlb.record_hazard_fmt(args));
    }

    /// Sets `mid_operation` on the underlying [`SimStage1TlbAndPwc`].
    pub fn set_mid_operation(&self, mid: bool) {
        self.with_state_mut(|s| s.stage1_tlb.set_mid_operation(mid));
    }

    /// Returns the number of queued TLB invalidation operations.
    pub fn tlb_inval_count(&self) -> usize {
        self.with_state(|s| s.stage1_tlb.tlb_inval_count())
    }

    /// Returns the number of initiated TLB synchronization operations.
    pub fn tlb_sync_count(&self) -> usize {
        self.with_state(|s| s.stage1_tlb.tlb_sync_count())
    }

    /// Returns the number of descriptor writes observed in tracked translation tables.
    pub fn descriptor_write_count(&self) -> usize {
        self.with_state(|s| s.stage1_tlb.descriptor_write_count())
    }

    /// Returns the last stage-1 walk level recorded by `translate_stage1`.
    pub fn last_walk_level(&self) -> u32 {
        self.with_state(|s| s.stage1_tlb.last_walk_level())
    }

    /// Sets the PMM allocation limit in `phys_mem` and activates it.
    pub fn pmm_set_allocation_limit(&self, limit: u64) {
        self.with_state_mut(|s| {
            s.phys_mem.set_allocation_limit(limit);
            s.phys_mem.activate_allocation_limit();
        });
    }

    /// Clears the PMM allocation limit in `phys_mem` and activates it.
    pub fn pmm_clear_allocation_limit(&self) {
        self.with_state_mut(|s| {
            s.phys_mem.clear_allocation_limit();
            s.phys_mem.activate_allocation_limit();
        });
    }

    /// Reads the saved PMM allocation limit in `phys_mem`.
    pub fn pmm_allocation_limit(&self) -> Option<u64> {
        self.with_state(|s| s.phys_mem.allocation_limit())
    }

    /// Sets the saved PMM allocation limit in `phys_mem` without activating it.
    pub fn pmm_store_allocation_limit(&self, limit: Option<u64>) {
        self.with_state_mut(|s| match limit {
            Some(l) => s.phys_mem.set_allocation_limit(l),
            None => s.phys_mem.clear_allocation_limit(),
        });
    }

    /// Returns the number of pages currently allocated in `phys_mem`.
    pub fn pmm_allocated_page_count(&self) -> usize {
        self.with_state(|s| s.phys_mem.allocated_page_count())
    }

    /// Returns the number of CPU cache cleans observed in `phys_mem`.
    pub fn cache_clean_count(&self) -> usize {
        self.with_state(|s| s.phys_mem.cache_clean_count())
    }

    /// Reads a 64-bit word from PoC DRAM via `phys_mem`.
    pub fn read_poc_dram64(&self, pa: u64) -> Option<u64> {
        self.with_state(|s| s.phys_mem.read_poc_dram64(pa))
    }

    fn effective_asid(&self, idx: usize) -> u16 {
        self.with_state(|s| s.effective_asid(idx))
    }

    fn note_access(&self, offset: u64, write: bool) -> bool {
        self.with_state_mut(|s| s.note_access(offset, write))
    }

    fn read32(&self, offset: u64) -> u32 {
        self.with_state_mut(|s| s.read32(offset))
    }

    fn write32(&self, offset: u64, val: u32) {
        self.with_state_mut(|s| s.write32(offset, val));
    }

    fn read_gr0_32(&self, offset: u64) -> u32 {
        self.with_state_mut(|s| s.read_gr0_32(offset))
    }

    fn write_gr0_32(&self, offset: u64, val: u32) {
        self.with_state_mut(|s| s.write_gr0_32(offset, val));
    }

    fn read_gr1_32(&self, offset: u64) -> u32 {
        self.with_state_mut(|s| s.read_gr1_32(offset))
    }

    fn write_gr1_32(&self, offset: u64, val: u32) {
        self.with_state_mut(|s| s.write_gr1_32(offset, val));
    }

    fn read_cb_32(&self, cb_ndx: u32, offset: u64) -> u32 {
        self.with_state_mut(|s| s.read_cb_32(cb_ndx, offset))
    }

    fn read_cb_64(&self, cb_ndx: u32, offset: u64) -> u64 {
        self.with_state_mut(|s| s.read_cb_64(cb_ndx, offset))
    }

    fn write_cb_32(&self, cb_ndx: u32, offset: u64, val: u32) {
        self.with_state_mut(|s| s.write_cb_32(cb_ndx, offset, val));
    }

    fn write_cb_64(&self, cb_ndx: u32, offset: u64, val: u64) {
        self.with_state_mut(|s| s.write_cb_64(cb_ndx, offset, val));
    }
}

impl SimSmmuV2State {
    /// Returns `true` if `smr` is valid and matches `stream_id`.
    #[inline]
    const fn smr_matches(&self, smr: u32, stream_id: u16) -> bool {
        if (smr & SMR_VALID) == 0 {
            return false;
        }
        let id = (smr & self.sid_mask()) as u16;
        let mask = ((smr >> 16) & self.sid_mask()) as u16;
        ((stream_id ^ id) & !mask) == 0
    }

    #[inline]
    fn effective_num_smrg(&self) -> usize {
        (self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS)
    }

    #[inline]
    fn effective_num_cb(&self) -> usize {
        (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS)
    }

    fn reset_state_with_config(&mut self, cfg: SimHardwareConfig) {
        // `IDR0.NUMSMRG` and `IDR1.NUMCB` are 8-bit fields (0..=255); tests intentionally pass
        // reserved values > 128 (e.g. 129) to verify driver rejection, while model loops clamp to
        // `MAX_SIM_CONTEXT_BANKS`.
        assert!(
            cfg.num_cb <= 255,
            "SimHardwareConfig::num_cb ({}) exceeds 8-bit IDR1.NUMCB",
            cfg.num_cb
        );
        assert!(
            cfg.num_smrg <= 255,
            "SimHardwareConfig::num_smrg ({}) exceeds 8-bit IDR0.NUMSMRG",
            cfg.num_smrg
        );
        if cfg.promise_less {
            assert!(
                cfg.num_smrg >= 4 && cfg.num_cb >= 2 && cfg.num_sid_bits >= 1,
                "SimHardwareConfig::promise_less requires num_smrg >= 4, num_cb >= 2, num_sid_bits >= 1"
            );
        }
        self.cfg = cfg;
        self.global_sync_active = false;
        self.tlbg_poll_remaining = 0;
        self.gr0.reset();
        self.gr1.reset();
        self.cbs.fill(ContextBankRegs::default());
        self.bootloader_smrg.fill(false);
        self.powered = cfg.powered_at_boot;
        self.off_access_count = 0;
        self.access_count = 0;
        self.tlb_unknown = !cfg.powered_at_boot;
        self.tlbi_all_pending = false;
        self.tlbi_all_syncing = false;
        self.enable_awaits_flush = !cfg.powered_at_boot;
        self.smr_written.fill(true);
        self.cb_ttbr0_pre_enable.fill(false);
        self.power_cycled = false;
        self.acr_writes = 0;
        self.inherit_only_reads = 0;
        self.harness_reading = false;
        self.taken_context_irqs = 0;
        self.phys_mem.reset();
        self.stage1_tlb.reset();

        // Populate IDR0..IDR7 according to `cfg`.
        let mut idr0 = 1u32 << 28; // NTS = 1
        if cfg.s1p {
            idr0 |= 1u32 << 30; // S1TS
        }
        if cfg.s2p {
            idr0 |= 1u32 << 29; // S2TS
        }
        if cfg.sms {
            idr0 |= 1u32 << 27; // SMS
        }
        if cfg.exids {
            idr0 |= 1u32 << 8; // EXIDS
        }
        idr0 |= (cfg.numirpt & 0xff) << 16; // NUMIRPT
        idr0 |= (cfg.num_sid_bits & 0xf) << 9; // NUMSIDB
        idr0 |= cfg.num_smrg & 0xff; // NUMSMRG
        self.gr0.idr0 = idr0;

        // IDR1: PAGESIZE (bit 31), NUMPAGENDXB (bits [30:28]), NUMS2CB (bits [23:16]),
        // NUMCB = cfg.num_cb.
        let mut idr1 =
            (cfg.numpagendxb() << 28) | ((cfg.nums2cb & 0xff) << 16) | (cfg.num_cb & 0xff);
        if cfg.pgshift_is_64k {
            idr1 |= 1u32 << 31;
        }
        self.gr0.idr1 = idr1;

        // IDR2: PTFSv8_4kb (bit 12), UBS = cfg.ubs, OAS = cfg.oas, IAS = 5.
        self.gr0.idr2 = (u32::from(cfg.aarch64_4kb) << 12)
            | ((cfg.ubs & 0xf) << 8)
            | ((cfg.oas & 0xf) << 4)
            | 5u32;

        // IDR7: MAJOR = cfg.major_version, MINOR = 1.
        self.gr0.idr7 = ((cfg.major_version & 0xf) << 4) | 1u32;

        let sid_mask = (1u32 << cfg.num_sid_bits.min(15)) - 1;
        let impl_mask =
            cfg.smr_implemented_mask.map(|m| u32::from(m) & sid_mask).unwrap_or(sid_mask);
        let impl_id = cfg.smr_implemented_id.map(|id| u32::from(id) & sid_mask).unwrap_or(sid_mask);
        self.smr_implemented_mask = (impl_mask << 16) | impl_id;
        if cfg.mmu500 {
            // `0x700` models firmware bypass-TLB bits `[10:8]`
            // (`S2CRB_TLBEN | MMUDISB_TLBEN | SMTNMB_TLBEN`).
            self.gr0.acr =
                (if cfg.major_version >= 2 || cfg.acr_cache_lock_ro { 1 << 26 } else { 0 }) | 0x700;
            for cb in self.cbs.iter_mut().take((cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS)) {
                cb.actlr = 0x0000_0003;
            }
        }
        self.restore_firmware_registers();
    }

    fn os_smrgs(&self) -> u32 {
        let promised_less = !self.cfg.powered_at_boot && self.cfg.promise_less;
        self.cfg.os_num_smrg.unwrap_or(self.cfg.num_smrg - if promised_less { 4 } else { 0 })
    }

    fn os_cbs(&self) -> u32 {
        let promised_less = !self.cfg.powered_at_boot && self.cfg.promise_less;
        self.cfg.os_num_cb.unwrap_or(self.cfg.num_cb - if promised_less { 2 } else { 0 })
    }

    // What firmware keeps in a stream match register and a context bank which are not the
    // OS's: recognizable, and harmless (the stream match register is not valid, the bank is
    // not enabled).
    const FIRMWARE_SMR: u32 = 0x0000_0abc;
    const FIRMWARE_ACTLR: u32 = 0xf1f1_0000;

    // Puts every register which is not the OS's in the state its owner keeps it in.
    fn restore_firmware_registers(&mut self) {
        let num_smrg = (self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS);
        let os_smrg = (self.os_smrgs() as usize).min(num_smrg);
        for i in os_smrg..num_smrg {
            self.gr0.smr[i] = Self::FIRMWARE_SMR & self.smr_implemented_mask;
            self.gr0.s2cr[i] = 2 << 16;
            self.smr_written[i] = true;
        }
        let num_cb = (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
        let os_cb = (self.os_cbs() as usize).min(num_cb);
        for i in os_cb..num_cb {
            self.gr1.cbar[i] = 0;
            self.gr1.cba2r[i] = 0;
            self.gr1.cbfrsynra[i] = 0;
            self.cbs[i] = ContextBankRegs { actlr: Self::FIRMWARE_ACTLR, ..Default::default() };
        }
    }

    fn firmware_registers_untouched(&self) -> bool {
        let num_smrg = (self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS);
        let os_smrg = (self.os_smrgs() as usize).min(num_smrg);
        let num_cb = (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
        let os_cb = (self.os_cbs() as usize).min(num_cb);
        (os_smrg..num_smrg).all(|i| {
            self.gr0.smr[i] == Self::FIRMWARE_SMR & self.smr_implemented_mask
                && self.gr0.s2cr[i] == 2 << 16
        }) && (os_cb..num_cb)
            .all(|i| self.cbs[i].actlr == Self::FIRMWARE_ACTLR && self.cbs[i].sctlr == 0)
    }

    fn stop_translating(&mut self) {
        self.cb_ttbr0_pre_enable.fill(false);
        for cb in 0..self.cfg.num_cb {
            self.stage1_tlb.update_cb_config(&self.phys_mem, cb, Stage1CbConfig::default());
        }
        self.stage1_tlb.discard_all_cached();
        self.tlb_unknown = true;
        self.tlbi_all_pending = false;
        self.tlbi_all_syncing = false;
    }

    fn power_off(&mut self) {
        if !self.powered {
            return;
        }
        self.powered = false;
        self.stop_translating();
    }

    /// Gives the model power again. It comes up in reset state: `sCR0.CLIENTPD` set, so that
    /// every transaction bypasses; the global fault interrupt enables (`sCR0.GFIE`, `GCFGFIE`)
    /// clear; and everything else (table 9-2 of the specification gives no reset value for it)
    /// holding something unhelpful, including stream match registers which are valid and route to
    /// context banks which are enabled.
    fn power_on(&mut self) {
        if self.powered {
            return;
        }
        self.cb_ttbr0_pre_enable.fill(false);
        let (idr0, idr1, idr2, idr7) = (self.gr0.idr0, self.gr0.idr1, self.gr0.idr2, self.gr0.idr7);
        self.gr0.reset();
        self.gr1.reset();
        (self.gr0.idr0, self.gr0.idr1, self.gr0.idr2, self.gr0.idr7) = (idr0, idr1, idr2, idr7);
        // CLIENTPD, and attribute overrides nobody chose (MTCFG, MemAttr, SHCFG).
        self.gr0.cr0 = SCR0_CLIENTPD | SCR0_MTCFG | (0xa << 16) | (0x2 << 22);
        self.gr0.cr2 = 0x1;
        self.gr0.acr = if self.cfg.mmu500 {
            (if self.cfg.major_version >= 2 || self.cfg.acr_cache_lock_ro { 1 << 26 } else { 0 })
                | (0xdead_001c & !(1 << 26))
        } else {
            0xdead_0000
        };
        self.gr0.gfsr = 0x8000_0002;
        self.gr0.gfar = 0xdead_beef_0000;
        self.gr0.gfsynr0 = 0x3;
        self.gr0.gfsynr1 = 0x7fff;
        let num_cb = self.cfg.num_cb.max(1);
        for i in 0..(self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS) {
            // Every third one valid, each for a different stream ID, routed for translation
            // through some context bank or (every other one of those) to bypass.
            let valid = if i.is_multiple_of(3) { 1u32 << 31 } else { 0 };
            self.gr0.smr[i] =
                (valid | ((i as u32) * 0x11)) & (self.smr_implemented_mask | (1 << 31));
            self.gr0.s2cr[i] = if i.is_multiple_of(2) { (i as u32) % num_cb } else { 1 << 16 };
        }
        for i in 0..(self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS) {
            self.gr1.cbar[i] = 0x0001_0000 | ((i as u32) & 1) << 17;
            self.gr1.cba2r[i] = (i as u32) & 1;
            self.cbs[i] = ContextBankRegs {
                // MMU and fault interrupt enabled.
                sctlr: 0x41,
                actlr: if self.cfg.mmu500 {
                    0x5a5a_0003 | ((i as u32) << 2)
                } else {
                    0x5a5a_0000 | i as u32
                },
                tcr2: 0x3,
                ttbr0: 0x0000_00de_ad00_0000 + ((i as u64) << 16),
                ttbr1: 0x0000_00be_ef00_0000,
                tcr: 0x19,
                prrr_mair0: 0x1234_5678,
                nmrr_mair1: 0x9abc_def0,
                contextidr: 0x0bad_c0de,
                // `FSR.SS` (bit 30) resets to 0; all other fault bits have UNKNOWN reset values
                // (IHI 0062D.c section 16.5.9).
                fsr: 0x8000_0002,
                far: 0xbad0_0000,
                fsynr0: 0x13,
                ..ContextBankRegs::default()
            };
            self.gr1.cbfrsynra[i] = 0x7ffe;
        }
        self.global_sync_active = false;
        self.tlbg_poll_remaining = 0;
        self.smr_written.fill(false);
        // What is not the OS's has been through the reset too, and its owner has put it back.
        self.restore_firmware_registers();
        self.powered = true;
        self.power_cycled = true;
        self.enable_awaits_flush = true;
        self.stop_translating();
    }

    // Reports an access to a register which is not the OS's, and counts reads of registers
    // which are only ever read in order to be kept.
    fn check_whose_register(&mut self, offset: u64, write: bool) {
        if self.harness_reading {
            return;
        }
        let page_size = self.cfg.page_size();
        let cb0_offset = page_size * self.cfg.num_pages();
        let (os_smrgs, os_cbs) = (u64::from(self.os_smrgs()), u64::from(self.os_cbs()));
        let indexed =
            |base: u64, off: u64| (off >= base && off < base + 4 * 128).then(|| (off - base) / 4);
        let mut foreign = None;
        if offset < page_size {
            if let Some(i) = indexed(0x800, offset).or_else(|| indexed(0xc00, offset))
                && i >= os_smrgs
                && i < u64::from(self.cfg.num_smrg)
            {
                foreign = Some(("stream match register group", i));
            }
            if offset == 0x010 && !write && !self.cfg.mmu500 {
                self.inherit_only_reads += 1;
            }
        } else if offset < 2 * page_size {
            let off = offset - page_size;
            if let Some(i) =
                indexed(0x000, off).or_else(|| indexed(0x400, off)).or_else(|| indexed(0x800, off))
                && i >= os_cbs
                && i < u64::from(self.cfg.num_cb)
            {
                foreign = Some(("context bank", i));
            }
        } else if offset >= cb0_offset {
            let i = (offset - cb0_offset) / page_size;
            if i >= os_cbs && i < u64::from(self.cfg.num_cb) {
                foreign = Some(("context bank", i));
            }
            let cb_reg = (offset - cb0_offset) % page_size;
            if !write
                && (matches!(cb_reg, 0x034 | 0x038 | 0x03c)
                    || (cb_reg == 0x004 && !self.cfg.mmu500))
            {
                self.inherit_only_reads += 1;
            }
        }
        if let Some((what, i)) = foreign {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "Register {offset:#x} of {what} {i} was {}: the boot data did not give it to the \
                 OS",
                if write { "written" } else { "read" }
            ));
        }
    }

    // Notes a register access. Returns `false` if there is no register to access.
    fn note_access(&mut self, offset: u64, write: bool) -> bool {
        self.access_count += 1;
        if self.powered {
            self.check_whose_register(offset, write);
            return true;
        }
        self.off_access_count += 1;
        self.stage1_tlb.record_hazard_fmt(format_args!(
            "Register {offset:#x} was {} while the SMMU had no power",
            if write { "written" } else { "read" }
        ));
        false
    }

    fn prepare_zbi_config(
        &mut self,
        handoff_smrs: &[u32],
        mmio_phys_base: u64,
        global_irq_num: u32,
        base_context_irq_num: u32,
    ) {
        self.zbi_config.mmio_phys = mmio_phys_base;
        self.zbi_config.num_context_banks_override = 0;
        self.zbi_config.num_smr_override = 0;
        self.zbi_config.params = DcfgArmSmmuV2Params {
            flags: ArmSmmuV2Flags::empty(),
            numpagendxb: 0,
            numsidb: 0,
            oas: 0,
            reserved: 0,
        };
        self.zbi_config.reserved = [0; 20];
        if let Some(n) = self.cfg.os_num_smrg {
            self.zbi_config.num_smr_override = n;
        }
        if let Some(n) = self.cfg.os_num_cb {
            self.zbi_config.num_context_banks_override = n;
        }
        if self.cfg.mmu500 {
            self.zbi_config.params.flags |= ArmSmmuV2Flags::MMU_500;
        }
        if !self.cfg.powered_at_boot {
            // What the driver would have read from the ID registers.
            let less = |n: u32, by: u32| if self.cfg.promise_less { n - by } else { n };
            self.zbi_config.num_smr_override = less(self.cfg.num_smrg, 4);
            self.zbi_config.num_context_banks_override = less(self.cfg.num_cb, 2);
            let mut flags = self.zbi_config.params.flags | ArmSmmuV2Flags::OFF_AT_BOOT;
            if self.cfg.s1p {
                flags |= ArmSmmuV2Flags::S1_TS;
            }
            if self.cfg.pgshift_is_64k {
                flags |= ArmSmmuV2Flags::PAGESIZE;
            }
            self.zbi_config.params = DcfgArmSmmuV2Params {
                flags,
                numpagendxb: self.cfg.numpagendxb() as u8,
                numsidb: less(self.cfg.num_sid_bits, 1) as u8,
                oas: (self.cfg.oas & 0x7) as u8,
                reserved: 0,
            };
        }
        self.zbi_config.global_irq_cnt = 1;
        let num_cb = (self.cfg.num_cb as usize).min(KERNEL_DRIVER_SMMU_MAX_IRQS as usize - 1);
        self.zbi_config.irq_cnt = 1 + (num_cb as u32);
        self.zbi_config.irqs.fill(DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() });
        self.zbi_config.irqs[0] =
            DcfgArmSmmuIrq { num: global_irq_num, flags: ArmSmmuIrqFlags::ACTIVE_HIGH };
        for (i, slot) in self.zbi_config.irqs.iter_mut().skip(1).take(num_cb).enumerate() {
            *slot = DcfgArmSmmuIrq {
                num: base_context_irq_num + (i as u32),
                flags: ArmSmmuIrqFlags::ACTIVE_HIGH,
            };
        }
        self.zbi_config.handoff_smrs.fill(0);
        let copy_len = handoff_smrs.len().min(KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS as usize);
        self.zbi_config.handoff_smrs[..copy_len].copy_from_slice(&handoff_smrs[..copy_len]);
        self.zbi_config.handoff_smr_cnt = copy_len as u32;
    }

    #[allow(clippy::too_many_arguments)]
    fn preconfigure_bootloader_smrg(
        &mut self,
        smrg_idx: u32,
        sid: u16,
        mask: u16,
        s2cr_type: u32,
        cb_ndx: u32,
        cbar_type: u32,
        sctlr_m: bool,
        va64: bool,
        configure_cb: bool,
    ) {
        let idx = smrg_idx as usize;
        assert!(idx < self.cfg.num_smrg as usize);
        // A bootloader that configured active stream-matching handoff had client stream matching
        // enabled (`SMMU_sCR0.CLIENTPD == 0`).
        self.gr0.cr0 &= !0x1;
        self.bootloader_smrg[idx] = true;
        self.gr0.smr[idx] =
            (1u32 << 31) | ((((mask as u32) << 16) | (sid as u32)) & self.smr_implemented_mask);
        let mut s2cr = (s2cr_type & 0x3) << 16;
        if configure_cb {
            let cb = cb_ndx as usize;
            assert!(cb < self.cfg.num_cb as usize);
            s2cr |= cb_ndx & 0xff;
            self.gr1.cbar[cb] = (cbar_type & 0x3) << 16;
            self.gr1.cba2r[cb] = if va64 { 1 } else { 0 };
            self.cbs[cb].sctlr = if sctlr_m { 1 } else { 0 };
            // Preconfigure CB_TCR with EPD1 = 1 (bit 23), EPD0 = 1 (bit 7), and T0SZ = 16
            // (48-bit input address space) to model a bootloader-quarantined Context Bank.
            self.cbs[cb].tcr = (1u32 << 23) | (1u32 << 7) | 16u32;
            self.sync_cb_to_stage1_tlb(cb_ndx);
        }
        self.gr0.s2cr[idx] = s2cr;
    }

    fn poke_gr0_smr(&mut self, idx: u32, val: u32) {
        let idx = idx as usize;
        assert!(idx < self.cfg.num_smrg as usize);
        self.gr0.smr[idx] = val;
    }

    fn downstream_memattr(&self, stream_id: u16, incoming: u8) -> Option<u8> {
        let (s2cr, cb) = (0..(self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS))
            .find_map(|i| {
                let smr = self.gr0.smr[i];
                let id = (smr & self.sid_mask()) as u16;
                let mask = ((smr >> 16) & self.sid_mask()) as u16;
                ((smr & (1u32 << 31)) != 0 && ((stream_id ^ id) & !mask) == 0)
                    .then_some(self.gr0.s2cr[i])
            })
            .filter(|s2cr| ((s2cr >> 16) & 0x3) == 0)
            .map(|s2cr| (s2cr, (s2cr & 0xff) as usize))?;
        let mut attr = incoming & 0xf;
        if (s2cr & (1 << 11)) != 0 {
            attr = ((s2cr >> 12) & 0xf) as u8;
        }
        let sctlr = self.cbs[cb].sctlr;
        if (sctlr & 0x1) != 0 {
            // `MAIR` attribute to `MemAttr`: a Device type is `0b0000dd00`; otherwise the
            // upper nibble is the outer cacheability and the lower the inner.
            let mair = (self.cbs[cb].prrr_mair0 & 0xff) as u8;
            let two = |nibble: u8| match nibble {
                0b0100 => 0b01,
                n if n >= 0b1100 => 0b11,
                n if n >= 0b1000 => 0b10,
                _ => 0b01,
            };
            attr =
                if (mair >> 4) == 0 { mair >> 2 } else { (two(mair >> 4) << 2) | two(mair & 0xf) };
        } else if (sctlr & (1 << 20)) != 0 {
            attr = ((sctlr >> 16) & 0xf) as u8;
        }
        let stage2 = ((self.gr1.cbar[cb] >> 12) & 0xf) as u8;
        // The stronger of the two: a Device type beats a Normal one, a stronger Device type a
        // weaker (lower encodings are stronger), and of two Normal types the less cacheable
        // wins at each of inner and outer.
        let device = |a: u8| (a >> 2) == 0;
        Some(match (device(attr), device(stage2)) {
            (true, true) => attr.min(stage2),
            (true, false) => attr,
            (false, true) => stage2,
            (false, false) => ((attr >> 2).min(stage2 >> 2) << 2) | (attr & 0x3).min(stage2 & 0x3),
        })
    }

    fn find_context_bank_for_stream_id(&self, stream_id: u16) -> Option<u32> {
        for i in 0..(self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS) {
            if self.smr_matches(self.gr0.smr[i], stream_id) {
                let s2cr = self.gr0.s2cr[i];
                let s2cr_type = (s2cr >> S2CR_TYPE_SHIFT) & S2CR_TYPE_MASK;
                if s2cr_type == S2CR_TYPE_TRANSLATION {
                    return Some(s2cr & S2CR_CBNDX_MASK);
                }
                return None;
            }
        }
        None
    }

    fn global_irq_deliverable(&self, irq_slot: u32, global_irq_num: u32) -> bool {
        if !self.powered || self.gr0.gfsr == 0 || (self.gr0.cr0 & SCR0_GFIE) == 0 {
            return false;
        }
        SmmuEnv::host_interrupt_mock_select_slot(irq_slot);
        !SmmuEnv::host_interrupt_mock_is_masked(global_irq_num)
    }

    fn context_irq_deliverable(&self, cb: usize, irq_slot: u32, base_context_irq_num: u32) -> bool {
        if !self.powered || self.cbs[cb].fsr == 0 || (self.cbs[cb].sctlr & SCTLR_CFIE) == 0 {
            return false;
        }
        SmmuEnv::host_interrupt_mock_select_slot(irq_slot);
        !SmmuEnv::host_interrupt_mock_is_masked(base_context_irq_num + (cb as u32))
    }

    /// Records a global fault. A fault which arrives while one is already recorded sets `MULTI`
    /// (bit 31) and does not overwrite the first fault's syndrome.
    fn latch_global_fault(&mut self, gfsr: u32, gfar: u64, gfsynr0: u32, gfsynr1: u32) {
        if self.gr0.gfsr != 0 {
            self.gr0.gfsr |= gfsr | (1u32 << 31);
            return;
        }
        self.gr0.gfsr = gfsr;
        self.gr0.gfar = gfar;
        self.gr0.gfsynr0 = gfsynr0;
        self.gr0.gfsynr1 = gfsynr1;
    }

    fn latch_context_fault(&mut self, cb: usize, fsr: u32, far: u64, fsynr0: u32, sid: u16) {
        if self.cbs[cb].fsr != 0 {
            self.cbs[cb].fsr |= fsr | (1u32 << 31);
            return;
        }
        self.cbs[cb].fsr = fsr;
        self.cbs[cb].far = far;
        self.cbs[cb].fsynr0 = fsynr0;
        self.gr1.cbfrsynra[cb] = sid as u32;
    }

    fn device_access_latch_only(
        &mut self,
        stream_id: u16,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        let res = self.translate_dma(stream_id, iova, access_perms);
        let is_write = (access_perms & IOMMU_FLAG_PERM_WRITE) != 0;
        let is_exec = (access_perms & IOMMU_FLAG_PERM_EXECUTE) != 0;
        match res.fault {
            DmaFaultType::None | DmaFaultType::StaleTlbHit | DmaFaultType::TlbConflict => {}
            DmaFaultType::UnmappedStream | DmaFaultType::StreamMatchConflict => {
                let gfsr =
                    if res.fault == DmaFaultType::UnmappedStream { 1u32 << 1 } else { 1u32 << 2 };
                let gfsynr0 = (u32::from(is_write) << 1) | (u32::from(is_exec) << 3);
                self.latch_global_fault(gfsr, iova, gfsynr0, stream_id as u32);
            }
            DmaFaultType::TranslationFault
            | DmaFaultType::PermissionFault
            | DmaFaultType::AccessFlagFault
            | DmaFaultType::AddressSizeFault => {
                let num_cb = (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
                if let Some(cb_ndx) = self.find_context_bank_for_stream_id(stream_id)
                    && (cb_ndx as usize) < num_cb
                    && ((self.gr1.cbar[cb_ndx as usize] >> 16) & 0x3) == 1
                {
                    let fsr = match res.fault {
                        DmaFaultType::PermissionFault => 1u32 << 3,
                        DmaFaultType::AccessFlagFault => 1u32 << 2,
                        DmaFaultType::AddressSizeFault => 1u32 << 7,
                        _ => 1u32 << 1,
                    };
                    let fsynr0 = (self.stage1_tlb.last_walk_level() & 0x3)
                        | (u32::from(is_write) << 4)
                        | (u32::from(is_exec) << 6)
                        | (cb_ndx << 16);
                    self.latch_context_fault(cb_ndx as usize, fsr, iova, fsynr0, stream_id);
                }
            }
        }
        res
    }

    fn translate_dma(
        &mut self,
        stream_id: u16,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        if !self.powered {
            // UNPREDICTABLE, and not the driver's to decide. Harnesses do not compare what
            // happens here with anything.
            return DmaTranslationResult::fault(DmaFaultType::UnmappedStream);
        }
        if let Some(bus_bits) = crate::arm_smmu::v2::registers::ubs_bits(self.cfg.ubs)
            && bus_bits < 64
            && (iova >> bus_bits) != 0
        {
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }
        // 1. Check CR0.CLIENTPD (bit 0): when set, client transactions bypass SMMU translation.
        if (self.gr0.cr0 & SCR0_CLIENTPD) != 0 {
            return DmaTranslationResult::ok(iova);
        }

        // 2. Match stream_id against valid SMRGs.
        let mut matched_smrg = None;
        for (i, &smr) in self
            .gr0
            .smr
            .iter()
            .enumerate()
            .take((self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS))
        {
            if self.smr_matches(smr, stream_id) {
                if matched_smrg.is_some() {
                    return DmaTranslationResult::fault(DmaFaultType::StreamMatchConflict);
                }
                matched_smrg = Some(i);
            }
        }

        let Some(smrg_idx) = matched_smrg else {
            // Unmatched stream: check CR0.USFCFG (bit 10) to determine whether unmatched streams
            // fault (`USFCFG == 1`) or bypass (`USFCFG == 0`).
            let usfcfg = (self.gr0.cr0 & SCR0_USFCFG) != 0;
            return if usfcfg {
                DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
            } else {
                DmaTranslationResult::ok(iova)
            };
        };

        // 3. Check S2CR[smrg_idx] type.
        let s2cr = self.gr0.s2cr[smrg_idx];
        let s2cr_type = (s2cr >> S2CR_TYPE_SHIFT) & S2CR_TYPE_MASK;
        if s2cr_type == S2CR_TYPE_BYPASS {
            // S2crType::Bypass
            return DmaTranslationResult::ok(iova);
        }
        if s2cr_type != S2CR_TYPE_TRANSLATION {
            // S2crType::Fault or Reserved
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }

        let cb_ndx = s2cr & S2CR_CBNDX_MASK;
        if cb_ndx >= self.cfg.num_cb {
            return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
        }

        // 4. Inspect Context Bank `cb_ndx`. When `SCTLR.M == 0`, Stage-1 translation is disabled
        // for this Context Bank and transactions bypass flat (`PA = IOVA`).
        let cb = &self.cbs[cb_ndx as usize];
        let sctlr_m = (cb.sctlr & 0x1) != 0;
        if !sctlr_m {
            return DmaTranslationResult::ok(iova);
        }

        // 5. `CBAR.TYPE` (bits [17:16]) selects what the context bank does.
        let cbar_type = (self.gr1.cbar[cb_ndx as usize] >> 16) & 0x3;
        match cbar_type {
            1 => {}
            2 => return DmaTranslationResult::fault(DmaFaultType::TranslationFault),
            _ => {
                self.stage1_tlb.record_hazard_fmt(format_args!(
                    "Stream {stream_id:#x} is routed to context bank {cb_ndx} whose CBAR.TYPE \
                     is {cbar_type} (not a stage 1 context)"
                ));
                return DmaTranslationResult::fault(DmaFaultType::TranslationFault);
            }
        }
        if self.cfg.mmu500 && !self.cfg.acr_cache_lock_ro && (cb.actlr & (1 << 1)) != 0 {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "MMU-500 context bank {cb_ndx} translating with ACTLR.CPRE != 0 (ACTLR={:#x})",
                cb.actlr
            ));
        }

        // 6. `S2CR.PRIVCFG` (bits [25:24]) and `S2CR.INSTCFG` (bits [27:26]) may override the
        // privilege and instruction/data attributes the device presents.
        let privilege = match (s2cr >> 24) & 0x3 {
            2 => AccessPrivilege::Unprivileged,
            3 => AccessPrivilege::Privileged,
            _ => AccessPrivilege::AsPresented,
        };
        let mut perms = access_perms;
        match (s2cr >> 26) & 0x3 {
            2 if (perms & IOMMU_FLAG_PERM_EXECUTE) != 0 => {
                perms = (perms & !IOMMU_FLAG_PERM_EXECUTE) | IOMMU_FLAG_PERM_READ;
            }
            3 if (perms & IOMMU_FLAG_PERM_READ) != 0 => {
                perms = (perms & !IOMMU_FLAG_PERM_READ) | IOMMU_FLAG_PERM_EXECUTE;
            }
            _ => {}
        }

        self.stage1_tlb.translate_stage1(&self.phys_mem, cb_ndx, iova, perms, privilege)
    }

    /// Returns the mask of implemented stream ID bits (`IDR0.NUMSIDB` of them).
    #[inline]
    const fn sid_mask(&self) -> u32 {
        let bits = if self.cfg.num_sid_bits < 15 { self.cfg.num_sid_bits } else { 15 };
        (1u32 << bits) - 1
    }

    /// Returns `true` if context bank `idx` uses 16-bit ASIDs: `TCR2.AS` (bit 4) selects the
    /// width.
    fn asid_is_16_bit(&self, idx: usize) -> bool {
        (self.cbs[idx].tcr2 & (1u32 << 4)) != 0
    }

    /// Returns the ASID which tags context bank `idx`'s translations.
    ///
    /// `TCR.A1` (bit 22) selects whether it comes from `TTBR1` or `TTBR0`. With 8-bit ASIDs the
    /// upper 8 bits are treated as zero for TLB matching (IHI 0062D.c section 16.5.39).
    fn effective_asid(&self, idx: usize) -> u16 {
        let cb = &self.cbs[idx];
        let a1 = (cb.tcr & (1u32 << 22)) != 0;
        let asid = ((if a1 { cb.ttbr1 } else { cb.ttbr0 }) >> 48) as u16;
        if self.asid_is_16_bit(idx) { asid } else { asid & 0xff }
    }

    /// Checks the ASID operand of a TLB invalidation written to context bank `idx`. With 8-bit
    /// ASIDs the upper 8 bits "must be written as 0" (sections 16.5.31 and 16.5.32).
    fn check_tlbi_asid(&mut self, idx: usize, asid: u16) {
        if !self.asid_is_16_bit(idx) && (asid >> 8) != 0 {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "TLB invalidation on context bank {idx} names ASID {asid:#x} while TCR2.AS == 0: \
                 the upper 8 bits must be written as 0"
            ));
        }
    }

    fn sync_cb_to_stage1_tlb(&mut self, cb_ndx: u32) {
        let idx = cb_ndx as usize;
        // A bank which is not the OS's is firmware's business, and is not followed.
        if idx >= self.os_cbs() as usize || self.tlb_unknown {
            return;
        }
        let cb = &self.cbs[idx];
        let enabled = (cb.sctlr & 0x1) != 0;
        let epd0 = (cb.tcr & (1u32 << 7)) != 0;
        if enabled && !epd0 {
            self.cb_ttbr0_pre_enable[idx] = false;
        }
        let cb = &self.cbs[idx];
        let cfg = Stage1CbConfig {
            enabled,
            va64: (self.gr1.cba2r[idx] & 0x1) != 0,
            epd0,
            ttbr0_paddr: cb.ttbr0 & VALID_ADDR_MASK,
            vmid: (self.gr1.cbar[idx] & 0xff) as u16,
            asid: self.effective_asid(idx),
            t0sz: cb.tcr & 0x3f,
            tg0: (cb.tcr >> 14) & 0x3,
            epd1: (cb.tcr & (1u32 << 23)) != 0,
            t1sz: (cb.tcr >> 16) & 0x3f,
            ha: (cb.tcr2 & (1u32 << 10)) != 0,
            hd: (cb.tcr2 & (1u32 << 11)) != 0,
            output_addr_bits: if self.cfg.enforce_tcr2_fields {
                // `TCR2.PASize` (bits [2:0]); reserved encodings are treated as 48 bits.
                Some(match cb.tcr2 & 0x7 {
                    0 => 32,
                    1 => 36,
                    2 => 40,
                    3 => 42,
                    4 => 44,
                    _ => 48,
                })
            } else {
                None
            },
            track_disabled_root: self.cb_ttbr0_pre_enable[idx],
        };
        self.stage1_tlb.update_cb_config(&self.phys_mem, cb_ndx, cfg);
    }

    /// Checks where every stream currently goes. Called after each register write which can
    /// change routing, so that a state which exists only between two writes is still seen.
    ///
    /// Once the SMMU is enabled for client transactions (`sCR0.CLIENTPD == 0`):
    /// - No two valid stream match registers may match the same stream ID.
    /// - A stream routed for translation must point at an implemented, stage 1 context bank.
    /// - When the driver is operating in enforced mode, no stream may be able to bypass
    ///   translation: not through a bypass-type `S2CR`, not through a context bank whose
    ///   `SCTLR.M` is clear, and not by matching nothing while `sCR0.USFCFG` is clear.
    ///
    /// Groups set up by the bootloader are exempt: the driver adopts those as they are.
    fn check_routing(&mut self, cause: &str) {
        if (self.gr0.cr0 & 0x1) != 0 {
            return;
        }
        let enforced = SmmuEnv::boot_option_smmu_mode(Some(self.zbi_config.mmio_phys))
            == ArmSmmuMode::Enforced;
        let num_smrg = self.effective_num_smrg();

        if enforced && (self.gr0.cr0 & (1u32 << 10)) == 0 {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "After {cause}: client transactions are enabled with sCR0.USFCFG == 0 in enforced \
                 mode, so a stream which matches nothing bypasses translation"
            ));
        }

        for i in 0..num_smrg {
            let smr = self.gr0.smr[i];
            if (smr & (1u32 << 31)) == 0 {
                continue;
            }
            let sid_mask = self.sid_mask();
            let (id, mask) = (smr & sid_mask, (smr >> 16) & sid_mask);

            // Two match registers overlap if some stream ID satisfies both: their IDs agree on
            // every bit that neither one masks out.
            for j in (i + 1)..num_smrg {
                let other = self.gr0.smr[j];
                if (other & (1u32 << 31)) == 0 {
                    continue;
                }
                let (other_id, other_mask) = (other & sid_mask, (other >> 16) & sid_mask);
                if ((id ^ other_id) & !(mask | other_mask) & sid_mask) == 0 {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "After {cause}: stream match registers {i} ({smr:#x}) and {j} ({other:#x}) \
                         are both valid and match a common stream ID"
                    ));
                }
            }

            if self.bootloader_smrg[i] {
                continue;
            }
            let s2cr = self.gr0.s2cr[i];
            match (s2cr >> 16) & 0x3 {
                0 => {
                    let cb_ndx = (s2cr & 0xff) as usize;
                    if cb_ndx >= self.effective_num_cb() {
                        // Reported by `verify_smrg_enable_ordering`.
                        continue;
                    }
                    let cbar_type = (self.gr1.cbar[cb_ndx] >> 16) & 0x3;
                    if cbar_type != 1 && cbar_type != 2 {
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "After {cause}: valid stream match register {i} ({smr:#x}) routes to \
                             context bank {cb_ndx} whose CBAR.TYPE is {cbar_type} (not a stage 1 \
                             context)"
                        ));
                    } else if (self.cbs[cb_ndx].sctlr & 0x1) != 0
                        && (self.cbs[cb_ndx].tcr & (1u32 << 7)) == 0
                        && ((self.cbs[cb_ndx].tcr2 >> 15) & 0x7) != 0b111
                    {
                        // `TCR2.SEP` says which bit of an input address is its sign bit (IHI
                        // 0062D.c sections 1.6.4 and 16.5.39). The model does not implement sign
                        // extension: it translates every `[0, 2^48)` input address as given,
                        // through `TTBR0`. That matches hardware when `SEP` is `0b111` (following
                        // `SMMU_IDR2.UBS`: no sign extension on a 64-bit bus, sign extension from
                        // bit 48 on a 49-bit bus, and zero extension on narrower buses, keeping
                        // every `[0, 2^48)` address in `TTBR0`), so that is the one value the
                        // model accepts in a bank the driver programs. With any other, an address
                        // with the named bit set goes to `TTBR1`, which is disabled.
                        let tcr2 = self.cbs[cb_ndx].tcr2;
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "After {cause}: valid stream match register {i} ({smr:#x}) routes to \
                             translating context bank {cb_ndx} whose TCR2.SEP is not 0b111 \
                             (TCR2 {tcr2:#x}): input addresses with the sign bit it names set \
                             would fault"
                        ));
                    } else if ((self.gr1.cbar[cb_ndx] >> 12) & 0xf) != 0b1111
                        || ((self.gr1.cbar[cb_ndx] >> 8) & 0x3) != 0b11
                    {
                        // For a stage 1 bank with stage 2 bypass, `CBAR` supplies the stage 2
                        // attributes, which can only strengthen what stage 1 produced (section
                        // 2.4). Anything but the weakest memory type and shareability changes
                        // transactions on their way through: `MemAttr == 0`, the value of a
                        // field nobody wrote, makes every one of them Device-nGnRnE.
                        let cbar = self.gr1.cbar[cb_ndx];
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "After {cause}: valid stream match register {i} ({smr:#x}) routes to \
                             context bank {cb_ndx} whose CBAR ({cbar:#x}) strengthens the memory \
                             type or shareability of every transaction at stage 2 (MemAttr must be \
                             0b1111 and BPSHCFG 0b11 to change nothing)"
                        ));
                    } else if (self.cbs[cb_ndx].sctlr & 0x1) != 0
                        && (self.cbs[cb_ndx].tcr & (1u32 << 7)) == 0
                        && (self.cbs[cb_ndx].prrr_mair0 & 0xf0) == 0
                    {
                        // The bank translates through TTBR0, and every leaf descriptor the
                        // driver writes uses attribute index 0. `MAIR0.Attr0[7:4] == 0` is a
                        // Device memory type (or UNPREDICTABLE), not memory.
                        let mair0 = self.cbs[cb_ndx].prrr_mair0;
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "After {cause}: valid stream match register {i} ({smr:#x}) routes to \
                             translating context bank {cb_ndx} whose MAIR0 ({mair0:#x}) does not \
                             make attribute 0 normal memory"
                        ));
                    } else if enforced && (self.cbs[cb_ndx].sctlr & 0x1) == 0 {
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "After {cause}: valid stream match register {i} ({smr:#x}) routes to \
                             context bank {cb_ndx} whose SCTLR.M is 0, so its streams bypass \
                             translation in enforced mode"
                        ));
                    }
                }
                1 if enforced => {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "After {cause}: valid stream match register {i} ({smr:#x}) has a \
                         bypass-type S2CR ({s2cr:#x}) in enforced mode"
                    ));
                }
                _ => {}
            }
        }
    }

    fn verify_smrg_enable_ordering(&mut self, smrg_idx: usize) {
        let s2cr = self.gr0.s2cr[smrg_idx];
        let s2cr_type = (s2cr >> 16) & 0x3;
        if s2cr_type != 0 {
            return;
        }
        let cb_ndx = (s2cr & 0xff) as usize;
        if cb_ndx >= self.effective_num_cb() {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "SMRG {smrg_idx} enabled pointing to out-of-range Context Bank {cb_ndx} (NUMCB={})",
                self.cfg.num_cb
            ));
            return;
        }
        if self.stage1_tlb.has_incomplete_inval(SyncScope::Only(cb_ndx as u32)) {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "SMRG {smrg_idx} enabled while Context Bank {cb_ndx} still has unsynchronized TLBI \
                 operations"
            ));
        }
    }

    fn read32(&mut self, offset: u64) -> u32 {
        let page_size = self.cfg.page_size();
        let cb0_offset = page_size * self.cfg.num_pages();

        if offset < page_size {
            return self.read_gr0_32(offset);
        }
        if offset >= page_size && offset < 2 * page_size {
            return self.read_gr1_32(offset - page_size);
        }
        if offset >= cb0_offset {
            let cb_ndx = ((offset - cb0_offset) / page_size) as u32;
            let cb_off = (offset - cb0_offset) % page_size;
            if (cb_ndx as usize) < self.effective_num_cb() {
                return self.read_cb_32(cb_ndx, cb_off);
            }
        }
        self.stage1_tlb
            .record_hazard_fmt(format_args!("Read32 out-of-range MMIO offset {offset:#x}"));
        0
    }

    fn write32(&mut self, offset: u64, val: u32) {
        let page_size = self.cfg.page_size();
        let cb0_offset = page_size * self.cfg.num_pages();

        if offset < page_size {
            self.write_gr0_32(offset, val);
            return;
        }
        if offset >= page_size && offset < 2 * page_size {
            self.write_gr1_32(offset - page_size, val);
            return;
        }
        if offset >= cb0_offset {
            let cb_ndx = ((offset - cb0_offset) / page_size) as u32;
            let cb_off = (offset - cb0_offset) % page_size;
            if (cb_ndx as usize) < self.effective_num_cb() {
                self.write_cb_32(cb_ndx, cb_off, val);
                return;
            }
        }
        self.stage1_tlb.record_hazard_fmt(format_args!(
            "Write32 out-of-range MMIO offset {offset:#x} (val={val:#x})"
        ));
    }

    fn read64(&mut self, offset: u64) -> u64 {
        let page_size = self.cfg.page_size();
        let cb0_offset = page_size * self.cfg.num_pages();

        if offset < page_size {
            if offset == 0x040 {
                // GFAR (64-bit)
                return self.gr0.gfar;
            }
            self.stage1_tlb
                .record_hazard_fmt(format_args!("Read64 unexpected GR0 offset {offset:#x}"));
            return 0;
        }
        if offset >= cb0_offset {
            let cb_ndx = ((offset - cb0_offset) / page_size) as u32;
            let cb_off = (offset - cb0_offset) % page_size;
            if (cb_ndx as usize) < self.effective_num_cb() {
                return self.read_cb_64(cb_ndx, cb_off);
            }
        }
        self.stage1_tlb
            .record_hazard_fmt(format_args!("Read64 out-of-range MMIO offset {offset:#x}"));
        0
    }

    fn write64(&mut self, offset: u64, val: u64) {
        let page_size = self.cfg.page_size();
        let cb0_offset = page_size * self.cfg.num_pages();

        if offset < page_size {
            if offset == 0x040 {
                // GFAR (64-bit)
                self.gr0.gfar = val;
                return;
            }
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "Write64 unexpected GR0 offset {offset:#x} (val={val:#x})"
            ));
            return;
        }
        if offset >= cb0_offset {
            let cb_ndx = ((offset - cb0_offset) / page_size) as u32;
            let cb_off = (offset - cb0_offset) % page_size;
            if (cb_ndx as usize) < self.effective_num_cb() {
                self.write_cb_64(cb_ndx, cb_off, val);
                return;
            }
        }
        self.stage1_tlb.record_hazard_fmt(format_args!(
            "Write64 out-of-range MMIO offset {offset:#x} (val={val:#x})"
        ));
    }

    fn read_gr0_32(&mut self, offset: u64) -> u32 {
        match offset {
            0x000 => return self.gr0.cr0,
            0x008 => return self.gr0.cr2,
            0x010 => return self.gr0.acr,
            0x020 => return self.gr0.idr0,
            0x024 => return self.gr0.idr1,
            0x028 => return self.gr0.idr2,
            0x03c => return self.gr0.idr7,
            0x048 => return self.gr0.gfsr,
            0x050 => return self.gr0.gfsynr0,
            0x054 => return self.gr0.gfsynr1,
            0x058 => return self.gr0.gfsynr2,
            0x074 => {
                // TLBGSTATUS (bit 0 = SACTIVE). Simulate a bounded poll cycle so we exercise the
                // driver's poll loop.
                // `GSACTIVE` describes the most recent `sTLBGSYNC` (IHI 0062D.c section 9.6.21):
                // with no sync outstanding it reads as idle. The invalidations take effect at the
                // read which first reports completion, so a driver which does not poll never
                // sees them applied.
                if !self.global_sync_active {
                    return 0;
                }
                if self.tlbg_poll_remaining > 0 {
                    self.tlbg_poll_remaining -= 1;
                    return 1;
                }
                self.global_sync_active = false;
                self.stage1_tlb.complete_sync(&self.phys_mem, SyncScope::All);
                for cb in &mut self.cbs {
                    cb.epd_sync_pending = false;
                }
                if self.tlbi_all_syncing {
                    self.enable_awaits_flush = false;
                }
                if self.tlb_unknown && self.tlbi_all_syncing {
                    // Every entry has been invalidated. The TLB is known again (empty), and
                    // the model goes back to following the context banks as they now stand.
                    self.tlb_unknown = false;
                    for cb in 0..self.effective_num_cb() as u32 {
                        self.sync_cb_to_stage1_tlb(cb);
                    }
                }
                self.tlbi_all_syncing = false;
                return 0;
            }
            _ => {}
        }
        let num_smrg = (self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS);
        if (0x800..0x800 + 4 * 128).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x800) / 4) as usize;
            if idx < num_smrg {
                return self.gr0.smr[idx];
            }
            self.unmodelled("read of unimplemented SMR beyond NUMSMRG:", "GR0", offset, 0);
            return 0;
        }
        if (0xc00..0xc00 + 4 * 128).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0xc00) / 4) as usize;
            if idx < num_smrg {
                return self.gr0.s2cr[idx];
            }
            self.unmodelled("read of unimplemented S2CR beyond NUMSMRG:", "GR0", offset, 0);
            return 0;
        }
        // Registers which exist but which this model has no state for read as zero: sCR1 (0x004),
        // IDR3-IDR6 (0x02c-0x038) and the low and high halves of the 64-bit sGFAR (0x040, 0x044).
        if matches!(offset, 0x004 | 0x02c | 0x030 | 0x034 | 0x038 | 0x040 | 0x044) {
            return 0;
        }
        self.unmodelled("32-bit read of", "GR0", offset, 0);
        0
    }

    /// Records a hazard for an access to a register this model does not implement. Accepting
    /// such an access silently would make a wrong register offset in the driver look like a
    /// successful access.
    fn unmodelled(&mut self, access: &str, space: &str, offset: u64, val: u64) {
        self.stage1_tlb.record_hazard_fmt(format_args!(
            "{access} unmodelled {space} register at offset {offset:#x} (value {val:#x})"
        ));
    }

    fn write_gr0_32(&mut self, offset: u64, val: u32) {
        match offset {
            0x000 => {
                if (self.gr0.cr0 & 0x1) != 0 && (val & 0x1) == 0 && self.power_cycled {
                    // Client transactions are being enabled after a reset.
                    if self.tlb_unknown {
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "sCR0.CLIENTPD cleared ({val:#x}) before every TLB entry was \
                             invalidated since reset: the state of the TLBs is UNPREDICTABLE"
                        ));
                    }
                    let num_smrg = self.os_smrgs() as usize;
                    if let Some(i) = self.smr_written[..num_smrg].iter().position(|w| !w) {
                        self.stage1_tlb.record_hazard_fmt(format_args!(
                            "sCR0.CLIENTPD cleared ({val:#x}) while stream match register {i} \
                             still holds its UNKNOWN reset value"
                        ));
                    }
                }
                self.gr0.cr0 = val;
                // sCR0.EXIDENABLE is bit 3. Extended stream IDs change the layout and matching
                // of the stream match registers, which this model does not implement.
                if (val & (1u32 << 3)) != 0 {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "sCR0.EXIDENABLE set ({val:#x}): extended stream IDs are not modelled"
                    ));
                }
                for cb in 0..self.effective_num_cb() as u32 {
                    self.sync_cb_to_stage1_tlb(cb);
                }
                self.check_routing("a write to sCR0");
                return;
            }
            0x008 => {
                self.gr0.cr2 = val;
                return;
            }
            0x010 => {
                self.acr_writes += 1;
                self.gr0.acr = if self.cfg.acr_cache_lock_ro { val | (1 << 26) } else { val };
                return;
            }
            0x048 => {
                // GFSR is Write-1-to-Clear (W1C)
                self.gr0.gfsr &= !val;
                return;
            }
            0x04c => {
                // GFSRRESTORE
                self.gr0.gfsr |= val;
                return;
            }
            0x050 => {
                self.gr0.gfsynr0 = val;
                return;
            }
            0x054 => {
                self.gr0.gfsynr1 = val;
                return;
            }
            0x058 => {
                self.gr0.gfsynr2 = val;
                return;
            }
            0x060 => {
                // STLBIALL is Secure-only (WI/unmodelled in Non-secure access, IHI 0062D.c
                // section 16.2.19).
                self.unmodelled("write to Secure-only STLBIALL:", "GR0", offset, val as u64);
                return;
            }
            0x068 => {
                // TLBIALLNSNH: invalidates all Non-secure non-Hyp TLB entries (section 16.2.20).
                self.stage1_tlb.queue_inval_all(GLOBAL_INVAL_SCOPE);
                self.tlbi_all_pending = true;
                return;
            }
            0x06c => {
                // TLBIALLH: invalidates Non-secure Hyp TLB entries only; Non-secure non-Hyp
                // stage-1 entries are unaffected (section 16.2.21).
                return;
            }
            0x070 => {
                // TLBGSYNC
                // A sync accepted in the global address space covers invalidations accepted in
                // the global address space and in every context bank (section 5.4.2).
                self.global_sync_active = true;
                self.tlbg_poll_remaining = 1;
                self.tlbi_all_syncing |= core::mem::take(&mut self.tlbi_all_pending);
                self.stage1_tlb.begin_sync(SyncScope::All);
                return;
            }
            _ => {}
        }
        let num_smrg = (self.cfg.num_smrg as usize).min(MAX_SIM_CONTEXT_BANKS);
        if (0x800..0x800 + 4 * 128).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x800) / 4) as usize;
            if idx >= num_smrg {
                self.unmodelled(
                    "write to unimplemented SMR beyond NUMSMRG:",
                    "GR0",
                    offset,
                    val as u64,
                );
                return;
            }
            let valid_bit = val & (1u32 << 31);
            self.gr0.smr[idx] = valid_bit | (val & self.smr_implemented_mask);
            self.smr_written[idx] = true;
            if valid_bit != 0 && self.tlb_unknown && (self.gr0.cr0 & 0x1) == 0 {
                self.stage1_tlb.record_hazard_fmt(format_args!(
                    "Stream match register {idx} made valid ({val:#x}) while the TLB holds unknown \
                     contents: nothing has invalidated it since translation stopped"
                ));
            }
            if valid_bit != 0 {
                self.verify_smrg_enable_ordering(idx);
            }
            self.check_routing("a write to SMR");
            return;
        }
        if (0xc00..0xc00 + 4 * 128).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0xc00) / 4) as usize;
            if idx >= num_smrg {
                self.unmodelled(
                    "write to unimplemented S2CR beyond NUMSMRG:",
                    "GR0",
                    offset,
                    val as u64,
                );
                return;
            }
            self.gr0.s2cr[idx] = val;
            if (self.gr0.smr[idx] & (1u32 << 31)) != 0 {
                self.verify_smrg_enable_ordering(idx);
            }
            self.check_routing("a write to S2CR");
            return;
        }
        self.unmodelled("32-bit write to", "GR0", offset, val as u64);
    }

    fn read_gr1_32(&mut self, offset: u64) -> u32 {
        let num_cb = (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
        if offset < 0x400 && offset.is_multiple_of(4) {
            let idx = (offset / 4) as usize;
            if idx < num_cb {
                return self.gr1.cbar[idx];
            }
        }
        if (0x400..0x800).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x400) / 4) as usize;
            if idx < num_cb {
                return self.gr1.cbfrsynra[idx];
            }
        }
        if (0x800..0xc00).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x800) / 4) as usize;
            if idx < num_cb {
                return self.gr1.cba2r[idx];
            }
        }
        self.unmodelled("32-bit read of", "GR1", offset, 0);
        0
    }

    // Reports a context bank's configuration being rewritten while a stream is being
    // translated through it.
    //
    // Changing a bank takes several register writes, and IHI 0062D.c section 5.1 makes it
    // software's business that no transaction which could be affected is in progress meanwhile:
    // one which is could be handled with some old values and some new. The model applies each
    // write whole and in order and so would never show the effect; what it can see is the
    // cause. A bank is taken to be in use when it is enabled, is walking `TTBR0`, and a valid
    // stream match register which is not the bootloader's routes to it. A write to `TCR` is
    // not reported: one write which stops the walk is how a bank is taken out of use.
    fn check_live_reconfiguration(&mut self, idx: usize, what: &str) {
        if (self.gr0.cr0 & 0x1) != 0
            || idx >= self.os_cbs() as usize
            || (self.cbs[idx].sctlr & 0x1) == 0
            || (self.cbs[idx].tcr & (1u32 << 7)) != 0
        {
            return;
        }
        let routed = (0..self.os_smrgs() as usize).find(|&i| {
            (self.gr0.smr[i] & (1u32 << 31)) != 0
                && !self.bootloader_smrg[i]
                && ((self.gr0.s2cr[i] >> 16) & 0x3) == 0
                && (self.gr0.s2cr[i] & 0xff) as usize == idx
        });
        if let Some(i) = routed {
            self.stage1_tlb.record_hazard_fmt(format_args!(
                "{what} of context bank {idx} written while the bank is translating and stream \
                 match register {i} still routes to it: a transaction in progress could be handled \
                 with part of the old configuration and part of the new"
            ));
        }
    }

    fn write_gr1_32(&mut self, offset: u64, val: u32) {
        let num_cb = (self.cfg.num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
        if offset < 0x400 && offset.is_multiple_of(4) {
            let idx = (offset / 4) as usize;
            if idx < num_cb {
                self.check_live_reconfiguration(idx, "CBAR");
                self.gr1.cbar[idx] = val;
                self.sync_cb_to_stage1_tlb(idx as u32);
                self.check_routing("a write to CBAR");
                return;
            }
        }
        if (0x400..0x800).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x400) / 4) as usize;
            if idx < num_cb {
                self.gr1.cbfrsynra[idx] = val;
                return;
            }
        }
        if (0x800..0xc00).contains(&offset) && offset.is_multiple_of(4) {
            let idx = ((offset - 0x800) / 4) as usize;
            if idx < num_cb {
                self.check_live_reconfiguration(idx, "CBA2R");
                self.gr1.cba2r[idx] = val;
                self.sync_cb_to_stage1_tlb(idx as u32);
                return;
            }
        }
        self.unmodelled("32-bit write to", "GR1", offset, val as u64);
    }

    fn read_cb_32(&mut self, cb_ndx: u32, offset: u64) -> u32 {
        let idx = cb_ndx as usize;
        let is_s1 = ((self.gr1.cbar[idx] >> CBAR_TYPE_SHIFT) & CBAR_TYPE_MASK) != 0;
        let va64 = (self.gr1.cba2r[idx] & CBA2R_VA64) != 0;
        let s1_va64 = is_s1 && va64;
        let cb = &mut self.cbs[idx];
        let s1_short_desc = is_s1 && !va64 && (cb.tcr & (1 << 31)) == 0;
        match offset {
            0x000 => cb.sctlr,
            0x004 => cb.actlr,
            0x010 => cb.tcr2,
            // In Stage-1 AArch32 Short-descriptor format (`CBA2R.VA64 == 0 && TCR.EAE == 0`),
            // `SMMU_CBn_TTBR0` and `SMMU_CBn_TTBR1` are 32-bit registers (ARM IHI 0062D.c
            // section 16.2.1 Table 16-2), read by `smmuv2 dumpregs`.
            0x020 if s1_short_desc => cb.ttbr0 as u32,
            0x028 if s1_short_desc => cb.ttbr1 as u32,
            0x030 => cb.tcr,
            0x038 => cb.prrr_mair0,
            0x03c => cb.nmrr_mair1,
            // Stage-1 VA64 context banks always report `FSR.FORMAT = 0b10` (AArch64, bits [10:9],
            // read-only; ARM IHI 0062D.c section 16.5.9) even when no fault bit is latched.
            0x058 => {
                if s1_va64 {
                    cb.fsr | FSR_FORMAT_AARCH64
                } else {
                    cb.fsr
                }
            }
            0x068 => cb.fsynr0,
            0x06c => cb.fsynr1,
            0x7f4 => {
                // TLBSTATUS (bit 0 = SACTIVE). Simulate a bounded poll cycle so we exercise the
                // driver's poll loop.
                // `SACTIVE` describes the most recent `TLBSYNC` (section 16.5.36): with no sync
                // outstanding it reads as idle. The invalidations take effect at the read which
                // first reports completion.
                if !cb.sync_active {
                    return 0;
                }
                if cb.tlb_poll_remaining > 0 {
                    cb.tlb_poll_remaining -= 1;
                    return 1;
                }
                cb.sync_active = false;
                cb.epd_sync_pending = false;
                self.stage1_tlb.complete_sync(&self.phys_mem, SyncScope::Only(cb_ndx));
                0
            }
            // CONTEXTIDR exists but the model has no state for it.
            0x034 => cb.contextidr,
            _ => {
                self.unmodelled("32-bit read of", "context bank", offset, 0);
                0
            }
        }
    }

    fn write_cb_32(&mut self, cb_ndx: u32, offset: u64, val: u32) {
        let idx = cb_ndx as usize;
        match offset {
            0x000 => {
                // (`TCR.EPD0`, bit 7: the driver walks through `TTBR0` only, and a bank it
                // has locked down is enabled with that walk disabled.)
                if self.enable_awaits_flush
                    && idx < self.os_cbs() as usize
                    && (val & 0x1) != 0
                    && (self.cbs[idx].tcr & (1 << 7)) == 0
                {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "Context bank {idx} enabled (SCTLR {val:#x}) with a table walk enabled \
                         before the TLB was emptied on the way back from power-off: whoever owns \
                         its tables has been changing them with the invalidations dropped"
                    ));
                }
                self.cbs[idx].sctlr = val;
                self.sync_cb_to_stage1_tlb(cb_ndx);
                self.check_routing("a write to SCTLR");
            }
            0x004 => {
                // As on an Arm MMU-500 `r2p0+`: while `SMMU_sACR.CACHE_LOCK` (bit 26) is set,
                // writes to `ACTLR` are ignored.
                let cache_locked =
                    (!self.cfg.mmu500 || self.cfg.major_version >= 2 || self.cfg.acr_cache_lock_ro)
                        && (self.gr0.acr & (1 << 26)) != 0;
                if !cache_locked {
                    self.cbs[idx].actlr = val;
                }
            }
            0x010 => {
                // TCR2: verify HA (bit 10) and HD (bit 11) are 0 (hardware PTE updates disabled).
                if (val & ((1u32 << 10) | (1u32 << 11))) != 0 {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "Context Bank {cb_ndx} wrote non-zero TCR2.HA/HD (val={val:#x})"
                    ));
                }
                self.check_live_reconfiguration(idx, "TCR2");
                self.cbs[idx].tcr2 = val;
                self.sync_cb_to_stage1_tlb(cb_ndx);
                self.check_routing("a write to TCR2");
            }
            0x030 => {
                if self.enable_awaits_flush
                    && idx < self.os_cbs() as usize
                    && (val & TCR_EPD0) == 0
                    && (self.cbs[idx].sctlr & SCTLR_M) != 0
                {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "Context bank {idx} enabled table walks (TCR {val:#x}) while SCTLR.M=1 before the TLB was emptied on the way back from power-off: whoever owns its tables has been changing them with the invalidations dropped"
                    ));
                }
                let prev_tcr = self.cbs[idx].tcr;
                if (prev_tcr & TCR_EPD0) == 0
                    && (val & TCR_EPD0) != 0
                    && (self.cbs[idx].sctlr & SCTLR_M) != 0
                {
                    self.cbs[idx].epd_sync_pending = true;
                }
                self.cbs[idx].tcr = val;
                self.sync_cb_to_stage1_tlb(cb_ndx);
                self.check_routing("a write to TCR");
            }
            0x034 => {
                self.cbs[idx].contextidr = val;
            }
            0x038 => {
                self.cbs[idx].prrr_mair0 = val;
                self.check_routing("a write to MAIR0");
            }
            0x03c => {
                self.cbs[idx].nmrr_mair1 = val;
            }
            0x058 => {
                // FSR fault bits (`MULTI` bit 31 and `UUT..TF` bits [8:1]) are Write-1-to-Clear;
                // `SS` (bit 30) and `Format` (bits [10:9]) are read-only (section 16.5.9).
                self.cbs[idx].fsr &= !(val & 0x8000_01fe);
            }
            0x05c => {
                // FSRRESTORE restores fault bits (`MULTI` and `UUT..TF`) without affecting `SS`.
                self.cbs[idx].fsr |= val & 0x8000_01fe;
            }
            0x068 => {
                self.cbs[idx].fsynr0 = val;
            }
            0x06c => {
                self.cbs[idx].fsynr1 = val;
            }
            0x610 => {
                // TLBIASID
                let asid = (val & 0xffff) as u16;
                let vmid = (self.gr1.cbar[idx] & 0xff) as u16;
                self.check_tlbi_asid(idx, asid);
                self.stage1_tlb.queue_inval_asid(cb_ndx, vmid, asid);
            }
            0x618 => {
                // TLBIALL takes no argument. For a non-secure stage 1 context it "only has to
                // apply to TLB entries associated with the VMID" of the context bank (IHI
                // 0062D.c section 16.5.30), covering both current and retired ASIDs under this
                // bank's VMID (CBAR bits [7:0]).
                let vmid = (self.gr1.cbar[idx] & 0xff) as u16;
                self.stage1_tlb.queue_inval_vmid(cb_ndx, vmid);
            }
            0x7f0 => {
                // TLBSYNC
                // A sync accepted in a context bank covers only invalidations accepted in that
                // context bank (section 5.4.2).
                self.cbs[idx].sync_active = true;
                self.cbs[idx].tlb_poll_remaining = 1;
                self.stage1_tlb.begin_sync(SyncScope::Only(cb_ndx));
            }
            // 64-bit registers must be written with a single 64-bit access; the model does not
            // assemble them from two halves.
            0x020 | 0x024 | 0x028 | 0x02c | 0x060 | 0x064 | 0x600 | 0x604 | 0x620 | 0x624 => {
                self.unmodelled("32-bit write to 64-bit", "context bank", offset, val as u64);
            }
            _ => self.unmodelled("32-bit write to", "context bank", offset, val as u64),
        }
    }

    fn read_cb_64(&mut self, cb_ndx: u32, offset: u64) -> u64 {
        let idx = cb_ndx as usize;
        let is_s1 = (self.gr1.cbar[idx] & (0b11 << 16)) != 0;
        let va64 = (self.gr1.cba2r[idx] & 1) != 0;
        let cb = &self.cbs[idx];
        let s1_short_desc = is_s1 && !va64 && (cb.tcr & (1 << 31)) == 0;
        match offset {
            0x020 if !s1_short_desc => cb.ttbr0,
            0x028 if !s1_short_desc => cb.ttbr1,
            0x060 => cb.far,
            // Stage-2 `SMMU_CBn_IPAFAR` (`CBAR.TYPE == S2Translation == 0`).
            0x070 if ((self.gr1.cbar[idx] >> 16) & 0x3) == 0 => cb.ipafar,
            // PAR exists but the model has no state for it.
            0x050 => 0,
            _ => {
                self.unmodelled("64-bit read of", "context bank", offset, 0);
                0
            }
        }
    }

    fn write_cb_64(&mut self, cb_ndx: u32, offset: u64, val: u64) {
        let idx = cb_ndx as usize;
        match offset {
            0x020 => {
                self.check_live_reconfiguration(idx, "TTBR0");
                if self.cbs[idx].epd_sync_pending {
                    self.stage1_tlb.record_hazard_fmt(format_args!(
                        "Context bank {idx} wrote TTBR0 ({val:#x}) after TCR.EPD0 0->1 while \
                         SCTLR.M=1 without an intervening TLBSYNC (IHI 0062D.c section 5.1)"
                    ));
                }
                self.cbs[idx].ttbr0 = val;
                self.cb_ttbr0_pre_enable[idx] = (val & VALID_ADDR_MASK) != 0;
                self.sync_cb_to_stage1_tlb(cb_ndx);
            }
            0x028 => {
                self.cbs[idx].ttbr1 = val;
                self.sync_cb_to_stage1_tlb(cb_ndx);
            }
            0x060 => {
                self.cbs[idx].far = val;
            }
            // Stage-2 `SMMU_CBn_IPAFAR` (`CBAR.TYPE == S2Translation == 0`).
            0x070 if ((self.gr1.cbar[idx] >> 16) & 0x3) == 0 => {
                self.cbs[idx].ipafar = val;
            }
            0x600 => {
                // TLBIVA_AArch64: bits [63:48] = ASID, bits [43:0] = VA[55:12].
                let asid = (val >> 48) as u16;
                let vmid = (self.gr1.cbar[idx] & 0xff) as u16;
                let va = (val & 0x0000_0fff_ffff_ffff) << 12;
                self.check_tlbi_asid(idx, asid);
                self.stage1_tlb.queue_inval_va(cb_ndx, vmid, asid, va);
            }
            0x620 => {
                // TLBIVAL_AArch64: as TLBIVA, but only the last level entry is invalidated.
                let asid = (val >> 48) as u16;
                let vmid = (self.gr1.cbar[idx] & 0xff) as u16;
                let va = (val & 0x0000_0fff_ffff_ffff) << 12;
                self.check_tlbi_asid(idx, asid);
                self.stage1_tlb.queue_inval_va_leaf(cb_ndx, vmid, asid, va);
            }
            _ => self.unmodelled("64-bit write to", "context bank", offset, val),
        }
    }
}

impl SimSmmuV2 {
    /// 32-bit MMIO read callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn mmio_read32_cb(ctx: *mut c_void, offset: u64) -> u32 {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| if s.note_access(offset, false) { s.read32(offset) } else { 0 })
    }

    /// 32-bit MMIO write callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn mmio_write32_cb(ctx: *mut c_void, offset: u64, val: u32) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            if s.note_access(offset, true) {
                s.write32(offset, val);
            }
        });
    }

    /// 64-bit MMIO read callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn mmio_read64_cb(ctx: *mut c_void, offset: u64) -> u64 {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| if s.note_access(offset, false) { s.read64(offset) } else { 0 })
    }

    /// 64-bit MMIO write callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn mmio_write64_cb(ctx: *mut c_void, offset: u64, val: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            if s.note_access(offset, true) {
                s.write64(offset, val);
            }
        });
    }

    /// Page-table entry write observer callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn pmm_on_pte_write_cb(
        ctx: *mut c_void,
        page_pa: u64,
        entry_idx: u32,
        old_val: u64,
        new_val: u64,
        level: u32,
    ) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            s.stage1_tlb.on_pte_write(&s.phys_mem, page_pa, entry_idx, old_val, new_val, level);
        });
    }

    /// CPU cache clean observer callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn pmm_on_cache_clean_cb(
        ctx: *mut c_void,
        page_pa: u64,
        offset: usize,
        size: usize,
    ) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            if s.phys_mem.is_page_allocated(page_pa) {
                s.phys_mem.on_cache_clean();
                s.stage1_tlb.on_cache_clean(&s.phys_mem, page_pa + (offset as u64), size);
            }
        });
    }

    /// Physical page free observer callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn pmm_on_page_free_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            for (i, cb) in s.cbs.iter().enumerate() {
                if (cb.ttbr0 & VALID_ADDR_MASK) == page_pa {
                    s.cb_ttbr0_pre_enable[i] = false;
                }
            }
            s.stage1_tlb.on_page_free(&mut s.phys_mem, page_pa);
        });
    }

    /// Observer of the driver's translation table page caches, registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn table_cache_cb(ctx: *mut c_void, event: u32, page_pa: u64, cache: usize) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| match event {
            e if e == TableCacheEvent::Retired as u32 => {
                for (i, cb) in s.cbs.iter().enumerate() {
                    if (cb.ttbr0 & VALID_ADDR_MASK) == page_pa {
                        s.cb_ttbr0_pre_enable[i] = false;
                    }
                }
                s.stage1_tlb.on_table_retired(page_pa, cache)
            }
            e if e == TableCacheEvent::Reused as u32 => {
                for (i, cb) in s.cbs.iter().enumerate() {
                    if (cb.ttbr0 & VALID_ADDR_MASK) == page_pa {
                        s.cb_ttbr0_pre_enable[i] = false;
                    }
                }
                s.stage1_tlb.on_table_reused(page_pa, cache)
            }
            e if e == TableCacheEvent::Trim as u32 => s.stage1_tlb.on_table_cache_trim(cache),
            _ => unreachable!("unexpected TableCacheEvent: {event}"),
        });
    }

    /// Observer of the last pin of a page being released, registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn pmm_on_page_unpinned_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            s.stage1_tlb.on_page_unpinned(page_pa);
        });
    }

    /// Physical page allocation observer callback registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null pointer to an active `SimSmmuV2`.
    unsafe extern "C" fn pmm_on_page_alloc_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV2::activate` and points to a pinned `SimSmmuV2`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            s.phys_mem.on_page_alloc(page_pa);
        });
    }

    /// Reads `GR0_sCR0`.
    #[inline]
    pub fn read_gr0_cr0(&self) -> u32 {
        self.with_state(|s| s.gr0.cr0)
    }

    /// Reads `GR0_SMR[idx]`.
    #[inline]
    pub fn read_gr0_smr(&self, idx: u32) -> u32 {
        self.with_state(|s| s.gr0.smr[idx as usize])
    }

    /// Reads `GR0_S2CR[idx]`.
    #[inline]
    pub fn read_gr0_s2cr(&self, idx: u32) -> u32 {
        self.with_state(|s| s.gr0.s2cr[idx as usize])
    }

    /// Reads `GR0_sGFSR`.
    #[inline]
    pub fn read_gr0_gfsr(&self) -> u32 {
        self.with_state(|s| s.gr0.gfsr)
    }

    /// Reads `GR1_CBAR[cb_idx]`.
    #[inline]
    pub fn read_gr1_cbar(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.gr1.cbar[cb_idx as usize])
    }

    /// Reads `GR1_CBA2R[cb_idx]`.
    #[inline]
    pub fn read_gr1_cba2r(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.gr1.cba2r[cb_idx as usize])
    }

    /// Reads `CB_SCTLR` for `cb_idx`.
    #[inline]
    pub fn read_cb_sctlr(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.cbs[cb_idx as usize].sctlr)
    }

    /// Reads `CB_TCR` for `cb_idx`.
    #[inline]
    pub fn read_cb_tcr(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.cbs[cb_idx as usize].tcr)
    }

    /// Reads `CB_TCR2` for `cb_idx`.
    #[inline]
    pub fn read_cb_tcr2(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.cbs[cb_idx as usize].tcr2)
    }

    /// Reads `CB_TTBR0` for `cb_idx`.
    #[inline]
    pub fn read_cb_ttbr0(&self, cb_idx: u32) -> u64 {
        self.with_state(|s| s.cbs[cb_idx as usize].ttbr0)
    }

    /// Reads `CB_FSR` for `cb_idx`.
    #[inline]
    pub fn read_cb_fsr(&self, cb_idx: u32) -> u32 {
        self.with_state(|s| s.cbs[cb_idx as usize].fsr)
    }
}

impl Drop for SimSmmuV2 {
    fn drop(&mut self) {
        let ctx = core::ptr::from_ref(self).cast_mut().cast();
        SmmuEnv::host_clear_test_hooks();
        SmmuEnv::host_unregister_mmio_handler_for_ctx(self.mmio_phys_base, ctx);
        SmmuEnv::host_unregister_pmm_observers_for_ctx(ctx);
    }
}

/// RAII guard marking that the harness is currently executing a call into the driver.
struct DriverCallGuard {
    in_driver_call: std::rc::Rc<core::cell::Cell<bool>>,
    prev: bool,
}

impl Drop for DriverCallGuard {
    fn drop(&mut self) {
        self.in_driver_call.set(self.prev);
    }
}

/// Drop guard for a PMT moved into [`Injected::UnpinAndClose`] so an unfired hook still unpins
/// and closes the PMT cleanly when test hooks are cleared during teardown.
struct PendingUnpinPmt(Option<RefPtr<SmmuV2Pmt>>);

impl Drop for PendingUnpinPmt {
    fn drop(&mut self) {
        if let Some(pmt) = self.0.take() {
            pmt.release_pinned_memory();
            pmt.on_dispatcher_zero_handles();
            drop(pmt);
        }
    }
}

/// Native Rust [`SmmuUnderTest`] harness driving `v2::SmmuV2`, `v2::SmmuV2Bti`, and `v2::SmmuV2Pmt`
/// against an owned [`SimSmmuV2`] and [`AbstractIommuSpec`].
pub struct RustSmmuV2Harness {
    hw: std::rc::Rc<core::pin::Pin<kalloc::Box<SimSmmuV2>>>,
    spec: std::rc::Rc<core::cell::RefCell<kalloc::Box<AbstractIommuSpec>>>,
    in_driver_call: std::rc::Rc<core::cell::Cell<bool>>,
    smmu: Option<RefPtr<SmmuV2>>,
    fetched_smmu: Option<RefPtr<SmmuV2>>,
    btis: [Option<(RefPtr<SmmuV2Bti>, bool)>; MAX_MODEL_BTIS],
    pmts: [Option<RefPtr<SmmuV2Pmt>>; MAX_MODEL_PMTS],
    // The hardware configuration `reset_default` selects.
    default_cfg: SimHardwareConfig,
    // What the driver has been told of the hardware's power.
    hw_use: HwUse,
    // See `set_power_cycling`.
    power_cycle_period: u32,
    power_cycle_ops: u32,
    // The SMMU was off at boot and the driver has not yet been told that it has power.
    awaiting_first_power_on: bool,
    // Operations performed since, under power cycling (`set_power_cycling`).
    boot_off_ops: u32,
    // The most `boot_off_ops` has been when an SMMU was first powered. Not cleared by a reset.
    most_boot_off_ops: u32,
    power_cycle_failed: bool,
}

impl core::fmt::Debug for RustSmmuV2Harness {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RustSmmuV2Harness")
            .field("hw_use", &self.hw_use)
            .field("smmu_created", &self.smmu.is_some())
            .finish_non_exhaustive()
    }
}

/// Something a test has done inside a driver operation, at a point of its choosing, as another
/// thread or another CPU would have ([`RustSmmuV2Harness::inject`]).
#[derive(Clone, Copy, Debug)]
pub enum Injected {
    /// A device on this stream faults, and its context bank's fault interrupt is taken if it
    /// is enabled: the handler runs, the worker does not.
    ContextFault(u16),
    /// The fault worker runs.
    RunFaultWorker,
    /// `zx_bti_release_quarantine`.
    ReleaseQuarantine(BtiHandle),
    /// `zx_pmt_unpin`, and the PMT's handle closed. The handle is the injected operation's
    /// from the moment it is given to `inject`.
    UnpinAndClose(PmtHandle),
    /// Not an operation: a look at the driver. A fault interrupt of this context bank must be
    /// in flight (taken, and not yet dealt with), so that a BTI being shut down at this moment
    /// would wait. Reported as a hazard if it is not. (The shutdown itself cannot be injected
    /// to find out: where it would wait, it would wait forever, on the only thread.)
    ExpectInterruptInFlight(u32),
}

zr::static_assert!(MAX_SIM_CONTEXT_BANKS <= u128::BITS as usize);

fn trigger_context_fault_on(hw: &SimSmmuV2, stream_id: u16) -> bool {
    let Some(cb) = hw.find_context_bank_for_stream_id(stream_id) else {
        return false;
    };
    if (cb as usize) >= hw.with_state(SimSmmuV2State::effective_num_cb) {
        return false;
    }
    // FSR.TF (bit 1), a recognizable fault address, and an arbitrary non-zero FSYNR0.
    hw.latch_context_fault(cb as usize, 0x2, 0xbad0_0000, 0x1, stream_id);
    (hw.take_pending_context_interrupts() & (1u128 << cb)) != 0
}

fn run_fault_worker_on(hw: &SimSmmuV2, spec: &core::cell::RefCell<kalloc::Box<AbstractIommuSpec>>) {
    let mut with_fault = hw.run_fault_worker();
    // Defer borrowing `spec` until after `hw.run_fault_worker()` returns so any nested hook
    // running inside the worker cannot overlap with a `RefCell` borrow.
    let mut spec = spec.borrow_mut();
    // The worker puts the BTI which holds a bank into its fault state if the bank had a
    // fault to deliver, and only then.
    while with_fault != 0 {
        let cb = with_fault.trailing_zeros();
        with_fault &= with_fault - 1;
        spec.set_bti_fault_by_context(cb, |sid| {
            u16::try_from(sid).ok().and_then(|s| hw.find_context_bank_for_stream_id(s))
        });
    }
}

impl RustSmmuV2Harness {
    /// Returns a shared reference to the pinned [`SimSmmuV2`] hardware model.
    #[inline]
    pub fn hw(&self) -> &SimSmmuV2 {
        self.hw.as_ref().as_ref().get_ref()
    }

    /// Returns a shared borrow of the [`AbstractIommuSpec`].
    #[inline]
    pub fn spec(&self) -> core::cell::Ref<'_, AbstractIommuSpec> {
        core::cell::Ref::map(self.spec.borrow(), |b| &**b)
    }

    /// Returns a mutable borrow of the [`AbstractIommuSpec`].
    #[inline]
    pub fn spec_mut(&mut self) -> core::cell::RefMut<'_, AbstractIommuSpec> {
        core::cell::RefMut::map(self.spec.borrow_mut(), |b| &mut **b)
    }

    fn enter_driver_call(&self) -> DriverCallGuard {
        let prev = self.in_driver_call.replace(true);
        DriverCallGuard { in_driver_call: self.in_driver_call.clone(), prev }
    }

    /// A device on `stream_id` faults and its context bank's fault interrupt is taken, if it is
    /// enabled: the handler runs and the fault worker does not, until `run_fault_worker`.
    /// Returns whether the handler ran.
    pub fn take_context_fault(&mut self, stream_id: u16) -> bool {
        let _driver_call = self.enter_driver_call();
        self.hw.activate();
        let taken = trigger_context_fault_on(self.hw(), stream_id);
        self.hw.deactivate();
        taken
    }

    /// Runs the driver's fault worker, as its thread would.
    pub fn run_fault_worker(&mut self) {
        let _driver_call = self.enter_driver_call();
        self.hw.activate();
        run_fault_worker_on(self.hw(), &self.spec);
        self.hw.deactivate();
    }

    /// Has `op` done when the driver next reaches `point`, having passed it `skip` times
    /// before: inside whichever of this harness's operations gets there, on this thread, as
    /// another thread or CPU could have done it at that moment.
    ///
    /// The reference specification is told of `op` when it is done, which is before it is told
    /// of the operation it was done inside. A test for which that order is wrong has to state
    /// what it expects by hand.
    ///
    /// `op` must not need a lock the driver holds at `point`, nor wait for the operation it
    /// runs inside: there is one thread, and either would never return. The host environment
    /// ends the test run if it does not.
    pub fn inject(&mut self, point: TestPoint, skip: u32, op: Injected) {
        let hw = self.hw.clone();
        let spec = self.spec.clone();
        let in_driver_call = self.in_driver_call.clone();
        let (what, action): (&'static str, std::boxed::Box<dyn FnOnce()>) = match op {
            Injected::ContextFault(stream_id) => (
                "a context fault and its interrupt",
                std::boxed::Box::new(move || {
                    assert!(
                        in_driver_call.get(),
                        "injected hook ran outside an active driver call on its harness"
                    );
                    trigger_context_fault_on(hw.as_ref().as_ref().get_ref(), stream_id);
                }),
            ),
            Injected::RunFaultWorker => (
                "the fault worker",
                std::boxed::Box::new(move || {
                    assert!(
                        in_driver_call.get(),
                        "injected hook ran outside an active driver call on its harness"
                    );
                    run_fault_worker_on(hw.as_ref().as_ref().get_ref(), &spec);
                }),
            ),
            Injected::ReleaseQuarantine(bti) => {
                let bti_ref = self.btis[bti.0].as_ref().expect("a BTI to release").0.clone();
                (
                    "zx_bti_release_quarantine",
                    std::boxed::Box::new(move || {
                        assert!(
                            in_driver_call.get(),
                            "injected hook ran outside an active driver call on its harness"
                        );
                        bti_ref.release_quarantine();
                        spec.borrow_mut().on_bti_release_quarantine(bti.0);
                    }),
                )
            }
            Injected::UnpinAndClose(pmt) => {
                let mut pending =
                    PendingUnpinPmt(Some(self.pmts[pmt.0].take().expect("a PMT to unpin")));
                (
                    "zx_pmt_unpin and the close of its handle",
                    std::boxed::Box::new(move || {
                        assert!(
                            in_driver_call.get(),
                            "injected hook ran outside an active driver call on its harness"
                        );
                        let pmt_ref = pending.0.take().expect("PMT still held");
                        pmt_ref.release_pinned_memory();
                        spec.borrow_mut().on_pmt_unpinned(pmt.0);
                        pmt_ref.on_dispatcher_zero_handles();
                        spec.borrow_mut().on_pmt_zero_handles(pmt.0);
                        drop(pmt_ref);
                        spec.borrow_mut().on_pmt_dropped(pmt.0);
                    }),
                )
            }
            Injected::ExpectInterruptInFlight(cb) => {
                let smmu = self.smmu.clone().expect("an SMMU to look at");
                (
                    "a look at whether an interrupt is in flight",
                    std::boxed::Box::new(move || {
                        assert!(
                            in_driver_call.get(),
                            "injected hook ran outside an active driver call on its harness"
                        );
                        if !smmu.host_context_irq_in_flight(cb) {
                            hw.record_hazard_fmt(format_args!(
                                "No fault interrupt of context bank {cb} is in flight \
                                 at {point:?}: a BTI could be shut down under one which has been \
                                 taken"
                            ));
                        }
                    }),
                )
            }
        };
        SmmuEnv::host_add_test_hook(point, skip, what, action);
    }

    /// Returns whether everything given to `inject` has been done. If not, the operation meant
    /// to reach the point did not, and the test has not tested what it set out to.
    pub fn injected_all_done(&self) -> bool {
        SmmuEnv::host_pending_test_hooks() == 0
    }

    /// Tells the reference specification about fault interrupts the hardware model delivered:
    /// the driver's context fault handler puts the owning BTI into its fault state.
    fn note_serviced_interrupts(&mut self, serviced: ServicedInterrupts) {
        let mut contexts = serviced.contexts;
        while contexts != 0 {
            let cb = contexts.trailing_zeros();
            contexts &= contexts - 1;
            let hw = &self.hw;
            self.spec.borrow_mut().set_bti_fault_by_context(cb, |sid| {
                u16::try_from(sid).ok().and_then(|s| hw.find_context_bank_for_stream_id(s))
            });
        }
    }

    /// Creates and initializes a new [`RustSmmuV2Harness`] with default MMIO base and IRQ
    /// parameters.
    pub fn new_default() -> Result<Self, Status> {
        Self::new(
            DEFAULT_RUST_MODEL_MMIO_PHYS,
            DEFAULT_RUST_MODEL_GLOBAL_IRQ,
            DEFAULT_RUST_MODEL_BASE_CB_IRQ,
            DEFAULT_RUST_MODEL_IRQ_SLOT,
        )
    }

    /// Creates and initializes a new [`RustSmmuV2Harness`].
    pub fn new(
        mmio_phys_base: u64,
        global_irq_num: u32,
        base_context_irq_num: u32,
        irq_slot: u32,
    ) -> Result<Self, Status> {
        let hw =
            SimSmmuV2::new_boxed(mmio_phys_base, global_irq_num, base_context_irq_num, irq_slot)?;
        let mut spec_uninit =
            kalloc::Box::<AbstractIommuSpec>::try_new_uninit().map_err(|_| Status::NO_MEMORY)?;
        // SAFETY: `spec_uninit` is a freshly allocated box initialized by `init_in_place`.
        let spec = unsafe {
            AbstractIommuSpec::init_in_place(spec_uninit.as_mut_ptr());
            spec_uninit.assume_init()
        };
        Ok(Self {
            hw: std::rc::Rc::new(hw),
            spec: std::rc::Rc::new(core::cell::RefCell::new(spec)),
            in_driver_call: std::rc::Rc::new(core::cell::Cell::new(false)),
            smmu: None,
            fetched_smmu: None,
            btis: [const { None }; MAX_MODEL_BTIS],
            pmts: [const { None }; MAX_MODEL_PMTS],
            default_cfg: SimHardwareConfig::default(),
            hw_use: HwUse::NotOurs,
            power_cycle_period: 0,
            power_cycle_ops: 0,
            awaiting_first_power_on: false,
            boot_off_ops: 0,
            most_boot_off_ops: 0,
            power_cycle_failed: false,
        })
    }

    /// Allocates and initializes a new [`RustSmmuV2Harness`] on the heap with default MMIO base and
    /// IRQ parameters.
    pub fn new_default_boxed() -> Result<kalloc::Box<Self>, Status> {
        kalloc::Box::try_new(Self::new_default()?).map_err(|_| Status::NO_MEMORY)
    }

    /// Allocates and initializes a new [`RustSmmuV2Harness`] on the heap.
    pub fn new_boxed(
        mmio_phys_base: u64,
        global_irq_num: u32,
        base_context_irq_num: u32,
        irq_slot: u32,
    ) -> Result<kalloc::Box<Self>, Status> {
        kalloc::Box::try_new(Self::new(
            mmio_phys_base,
            global_irq_num,
            base_context_irq_num,
            irq_slot,
        )?)
        .map_err(|_| Status::NO_MEMORY)
    }

    fn parse_mode_from_str(mode_str: &str, mmio_phys: u64) -> ArmSmmuMode {
        crate::arm_smmu::common::get_smmu_mode(mode_str, Some(mmio_phys))
            .unwrap_or(ArmSmmuMode::Disabled)
    }

    fn cleanup_handles(&mut self) {
        // A sequence which gave up halfway may have left something to be done at a point which
        // was never reached (the closures hold BTIs and PMTs), or an interrupt taken and its
        // worker not run, which closing its BTI would wait for forever.
        self.hw.activate();
        SmmuEnv::host_clear_test_hooks();
        self.in_driver_call.set(false);
        let _ = self.hw.run_fault_worker();
        for slot in &mut self.pmts {
            if let Some(pmt) = slot.take() {
                pmt.release_pinned_memory();
                pmt.on_dispatcher_zero_handles();
                drop(pmt);
            }
        }
        for slot in &mut self.btis {
            if let Some((bti, closed)) = slot.take() {
                if bti.in_fault_state() {
                    bti.release_quarantine();
                }
                if !closed {
                    bti.on_dispatcher_zero_handles();
                }
                drop(bti);
            }
        }
        self.fetched_smmu = None;
        if let Some(smmu) = self.smmu.take() {
            SmmuV2::destroy_for_test(smmu);
        }
        self.hw.deactivate();
    }
}

impl RustSmmuV2Harness {
    /// Makes every `period`th operation on a BTI or a pin happen while the SMMU is prepared for
    /// power-off (and, every other time, without power), with the SMMU re-initialized
    /// straight after it. Zero switches this off. Not cleared by a reset.
    ///
    /// The shared sequences know nothing of power. Run this way, they check that whatever was
    /// done to a BTI while the hardware was not in use is what the hardware does once it is in
    /// use again.
    pub fn set_power_cycling(&mut self, period: u32) {
        self.power_cycle_period = period;
        self.power_cycle_ops = 0;
    }

    fn create_from_boot_data(&mut self) -> Result<(), Status> {
        let zbi_cfg = self.hw.zbi_config();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = SmmuV2::create(&zbi_cfg);
        drop(_driver_call);
        self.hw.deactivate();
        let smmu = res?;
        let mode = smmu.op_mode();
        self.smmu = Some(smmu);
        self.spec.borrow_mut().on_smmu_created(mode);
        self.hw_use = if self.hw.is_powered() && mode != ArmSmmuMode::Disabled {
            HwUse::On
        } else {
            HwUse::NotOurs
        };
        self.awaiting_first_power_on = !self.hw.is_powered() && mode != ArmSmmuMode::Disabled;
        self.boot_off_ops = 0;
        Ok(())
    }

    /// Creates the SMMU from the boot data as `alter` leaves it.
    pub fn create_smmu_with_boot_data(
        &mut self,
        alter: impl FnOnce(&mut DcfgArmSmmuV2Driver),
    ) -> Result<(), Status> {
        self.hw.prepare_zbi_config(&[]);
        self.hw.alter_zbi_config(alter);
        self.create_from_boot_data()
    }

    /// Returns the SMMU under test, if one has been created.
    pub fn smmu_ref(&self) -> Option<&RefPtr<SmmuV2>> {
        self.smmu.as_ref()
    }

    /// Selects the hardware configuration which [`SmmuUnderTest::reset_default`] resets to, so
    /// that the shared sequences (which always reset to "the default") can be run against
    /// different hardware.
    pub fn set_default_config(&mut self, cfg: SimHardwareConfig) {
        self.default_cfg = cfg;
    }

    /// Returns what the driver has been told of the hardware's power.
    pub const fn hw_use(&self) -> HwUse {
        self.hw_use
    }

    fn mode(&self) -> ArmSmmuMode {
        self.smmu.as_ref().map_or_else(
            || SmmuEnv::boot_option_smmu_mode(Some(self.hw.mmio_phys_base())),
            |smmu| smmu.op_mode(),
        )
    }

    /// Tells the driver to prepare the SMMU for power-off.
    pub fn prepare_power_off(&mut self) -> Result<(), Status> {
        let Some(smmu) = self.smmu.as_ref() else {
            return Err(Status::BAD_STATE);
        };
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = smmu.prepare_power_off();
        drop(_driver_call);
        self.hw.reconcile_taken_context_irqs();
        self.hw.deactivate();
        if res.is_ok() && self.hw_use == HwUse::On {
            // The model is told nothing: it goes on following the context banks and its TLB
            // as before, so a bank left enabled while its BTI's invalidations are dropped, or
            // a TLB not emptied before a stream is matched again, shows as the stale entry it
            // is. That the hardware faults everything is checked in `verify_invariants`.
            self.hw.note_driver_stopped();
            self.hw_use = HwUse::Prepared;
        }
        res
    }

    /// Removes the hardware's power.
    pub fn hw_power_off(&mut self) {
        self.hw.power_off();
        self.hw_use = HwUse::NotOurs;
    }

    /// Runs the console's register dump (`k smmuv2 dumpregs`) on the SMMU.
    pub fn console_dump_regs(&mut self) {
        if let Some(smmu) = self.smmu.as_ref() {
            self.hw.activate();
            let _driver_call = self.enter_driver_call();
            smmu.cmd_dump_regs();
            drop(_driver_call);
            self.hw.deactivate();
        }
    }

    /// Gives the hardware power. It is in reset state until the driver re-initializes it.
    pub fn hw_power_on(&mut self) {
        self.hw.power_on();
        self.hw_use = HwUse::NotOurs;
    }

    /// Tells the driver that the SMMU has power and is to be re-initialized.
    pub fn reinit_after_power_on(&mut self) -> Result<(), Status> {
        let Some(smmu) = self.smmu.as_ref() else {
            return Err(Status::BAD_STATE);
        };
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = smmu.reinit_after_power_on();
        drop(_driver_call);
        self.hw.deactivate();
        if res.is_ok() {
            if self.awaiting_first_power_on {
                self.most_boot_off_ops = self.most_boot_off_ops.max(self.boot_off_ops);
                if let Some(bits) =
                    crate::arm_smmu::v2::registers::ubs_bits(self.hw.hardware_config().ubs)
                {
                    self.spec.borrow_mut().set_enforced_aspace_size(1u64 << bits.min(48));
                }
            }
            self.awaiting_first_power_on = false;
            self.hw_use =
                if self.mode() == ArmSmmuMode::Disabled { HwUse::NotOurs } else { HwUse::On };
        }
        res
    }

    // See `set_power_cycling`. Returns whether the operation which follows happens with the
    // hardware not in use, in which case `end_power_cycle` must be called after it.
    fn begin_power_cycle(&mut self) -> bool {
        if self.power_cycle_period == 0
            || self.smmu.is_none()
            || self.mode() == ArmSmmuMode::Disabled
        {
            return false;
        }
        if self.hw_use == HwUse::NotOurs {
            // Off at boot, and not yet powered: the operation happens before the driver has
            // ever seen the hardware.
            if self.awaiting_first_power_on {
                self.boot_off_ops += 1;
            }
            return self.awaiting_first_power_on;
        }
        if self.hw_use != HwUse::On {
            return false;
        }
        self.power_cycle_ops += 1;
        if !self.power_cycle_ops.is_multiple_of(self.power_cycle_period) {
            return false;
        }
        if self.prepare_power_off().is_err() {
            self.power_cycle_failed = true;
            return false;
        }
        // Every other time the power really goes; otherwise the hardware keeps whatever it
        // held, a stale TLB included.
        if (self.power_cycle_ops / self.power_cycle_period).is_multiple_of(2) {
            self.hw_power_off();
        }
        true
    }

    // How many operations happen on an SMMU which is off at boot before it is first powered,
    // under power cycling, if the sequence does not look at what the hardware does sooner.
    const OPS_BEFORE_FIRST_POWER_ON: u32 = 4;

    // Powers an SMMU which is still off since boot and has the driver initialize it, for a
    // sequence which is about to look at what the hardware does. Sequences which know nothing
    // of power expect it to do something.
    fn power_on_to_observe(&mut self) {
        if !self.awaiting_first_power_on || self.power_cycle_period == 0 || self.smmu.is_none() {
            return;
        }
        self.first_power_on();
    }

    // Powers an SMMU which has been off since boot, and has the driver initialize it.
    //
    // A sequence may have a limit on page allocations in force at this moment. It put it there
    // for the operation it is testing, and knows nothing of an SMMU which allocates when it is
    // first powered (SMMUv3 allocates its queues then). The limit is lifted for this and put
    // back. (That a first power-on can fail for want of memory, and be tried again, has a
    // sequence of its own.)
    fn first_power_on(&mut self) {
        let limit = self.hw.pmm_allocation_limit();
        self.hw.pmm_clear_allocation_limit();
        self.hw_power_on();
        if self.reinit_after_power_on().is_err() {
            self.power_cycle_failed = true;
        }
        self.hw.pmm_store_allocation_limit(limit);
    }

    /// Returns the largest number of operations which power cycling has let happen on an SMMU
    /// which was off at boot before it was first powered.
    pub const fn most_operations_before_first_power_on(&self) -> u32 {
        self.most_boot_off_ops
    }

    fn end_power_cycle(&mut self, cycling: bool) {
        if !cycling {
            return;
        }
        if self.awaiting_first_power_on && self.boot_off_ops < Self::OPS_BEFORE_FIRST_POWER_ON {
            // Off at boot, and left so for a few operations more, unless the sequence looks at
            // what the hardware does first (`power_on_to_observe`).
            return;
        }
        if self.awaiting_first_power_on {
            self.first_power_on();
            return;
        }
        if !self.hw.is_powered() {
            self.hw_power_on();
        }
        if self.reinit_after_power_on().is_err() {
            self.power_cycle_failed = true;
        }
    }

    /// What a `zx_iommu_create` does when it fails after fetching the SMMU: gives up the
    /// reference and undoes the binding.
    pub fn abandon_fetched_smmu(&mut self) {
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        if let Some(smmu) = self.fetched_smmu.take() {
            smmu.unbind_user_mode();
        }
        drop(_driver_call);
        self.hw.deactivate();
    }

    /// Returns the driver's BTI object behind `bti`, for tests which need to reach it directly.
    pub fn bti_ref(&self, bti: BtiHandle) -> Option<&RefPtr<SmmuV2Bti>> {
        self.btis.get(bti.0).and_then(|slot| slot.as_ref()).map(|(bti_ref, _)| bti_ref)
    }
}

impl Drop for RustSmmuV2Harness {
    fn drop(&mut self) {
        self.cleanup_handles();
    }
}

/// SMMUv2-specific register inspection extension trait for [`SmmuUnderTest`] harnesses.
///
/// Keeps SMMUv2 `GR0`/`GR1`/`CB` register layout in `arm_smmu::v2` while allowing shared
/// Stage-1 test sequences in `arm_smmu::common::test_model` to remain architecture-agnostic.
pub trait SmmuV2UnderTest: SmmuUnderTest {
    /// Reads simulated `SMMU_sCR0`.
    fn read_gr0_cr0(&self) -> u32;
    /// Reads simulated `SMMU_SMR[idx]`.
    fn read_gr0_smr(&self, idx: u32) -> u32;
    /// Reads simulated `SMMU_S2CR[idx]`.
    fn read_gr0_s2cr(&self, idx: u32) -> u32;
    /// Reads simulated `SMMU_sGFSR`.
    fn read_gr0_gfsr(&self) -> u32;
    /// Reads simulated `SMMU_CBAR[cb_idx]`.
    fn read_gr1_cbar(&self, cb_idx: u32) -> u32;
    /// Reads simulated `SMMU_CBA2R[cb_idx]`.
    fn read_gr1_cba2r(&self, cb_idx: u32) -> u32;
    /// Reads simulated `SMMU_CBn_SCTLR`.
    fn read_cb_sctlr(&self, cb_idx: u32) -> u32;
    /// Reads simulated `SMMU_CBn_TCR`.
    fn read_cb_tcr(&self, cb_idx: u32) -> u32;
    /// Reads simulated `SMMU_CBn_TCR2`.
    fn read_cb_tcr2(&self, cb_idx: u32) -> u32;
    /// Reads simulated `SMMU_CBn_TTBR0`.
    fn read_cb_ttbr0(&self, cb_idx: u32) -> u64;
    /// Reads simulated `SMMU_CBn_FSR`.
    fn read_cb_fsr(&self, cb_idx: u32) -> u32;

    /// Resets the simulated SMMUv2 hardware with identification registers taken from `cfg`, and
    /// the PMM state, interrupt table and reference model, and selects operating mode
    /// `mode_str`.
    fn reset_with_config(&mut self, mode_str: &str, cfg: SimHardwareConfig);

    /// Returns the hardware configuration last passed to [`Self::reset_with_config`].
    fn hardware_config(&self) -> SimHardwareConfig;

    /// Preconfigures a bootloader SMRG and optional Context Bank before `create_smmu`.
    #[allow(clippy::too_many_arguments)]
    fn preconfigure_bootloader_smrg(
        &mut self,
        smrg_idx: u32,
        sid: u16,
        mask: u16,
        s2cr_type: u32,
        cb_ndx: u32,
        cbar_type: u32,
        sctlr_m: bool,
        va64: bool,
        configure_cb: bool,
    );

    /// Directly sets simulated `SMMU_SMRn` without clearing `sCR0.CLIENTPD`.
    fn poke_gr0_smr(&mut self, idx: u32, val: u32);

    /// Returns the global fault IRQ vector number configured for this backend.
    fn global_irq_num(&self) -> u32;

    /// Returns the base context fault IRQ vector number configured for this backend.
    fn base_context_irq_num(&self) -> u32;

    /// Creates and initializes the SMMU instance, telling it that the bootloader handed off the
    /// stream match registers in `handoff_smrs`.
    fn create_smmu_with_handoff(&mut self, handoff_smrs: &[u32]) -> Result<(), Status>;

    /// Attempts to create a duplicate SMMU instance with `handoff_smrs` without replacing the
    /// active instance (used to verify `Status::ALREADY_BOUND`).
    fn try_create_duplicate_smmu_with_handoff(
        &mut self,
        handoff_smrs: &[u32],
    ) -> Result<(), Status>;

    /// Injects a global fault and triggers the global IRQ handler.
    fn inject_global_fault_irq(&mut self, gfsr: u32, gfar: u64, gfsynr0: u32, gfsynr1: u32)
    -> bool;

    /// Records a context fault on `cb_idx` without servicing pending interrupts yet.
    fn latch_context_fault(
        &mut self,
        cb_idx: u32,
        fsr: u32,
        far: u64,
        fsynr0: u32,
        cbfrsynra_sid: u16,
    );

    /// Injects a context fault on `cb_idx` and triggers the context bank's IRQ handler.
    fn inject_context_fault_irq(
        &mut self,
        cb_idx: u32,
        fsr: u32,
        far: u64,
        fsynr0: u32,
        cbfrsynra_sid: u16,
    ) -> bool;

    /// Returns `true` if interrupt `vector` is currently masked.
    fn is_irq_masked(&mut self, vector: u32) -> bool;

    /// Returns `true` if the global fault status has been cleared in hardware (`0`), along with
    /// the fault address and syndrome registers.
    fn is_global_fault_status_cleared(&self) -> bool;

    /// Returns `true` if the context fault status for `context_idx` has been cleared in hardware
    /// (`0`).
    fn is_context_fault_status_cleared(&self, context_idx: u32) -> bool;

    /// Returns `true` if context fault interrupts are enabled in hardware for `context_idx`.
    fn is_context_fault_irq_enabled(&self, context_idx: u32) -> bool;
}

/// A device address the concurrent sequences never map (the driver hands out addresses from
/// the bottom of the address space), for a device to fault on.
const MT_NEVER_MAPPED_IOVA: u64 = 0x7f_ffff_f000;

impl MtHarness for RustSmmuV2Harness {
    type Bti = RefPtr<SmmuV2Bti>;
    type Pmt = RefPtr<SmmuV2Pmt>;

    fn mt_begin(&mut self) -> bool {
        // The harness makes no power transition of its own around a round's requests (a
        // round has its own), and the hardware must be in use when a round starts.
        if self.smmu.is_none() || self.power_cycle_period != 0 || self.awaiting_first_power_on {
            return false;
        }
        self.hw.activate();
        self.hw.set_mid_operation(true);
        true
    }

    fn mt_end(&mut self) {
        self.hw.set_mid_operation(false);
        self.hw.deactivate();
    }

    fn mt_spec(&mut self) -> &mut AbstractIommuSpec {
        std::rc::Rc::get_mut(&mut self.spec).expect("no live inject hooks during mt_spec").get_mut()
    }

    fn mt_bti(&self, bti: BtiHandle) -> Option<Self::Bti> {
        self.btis[bti.0].as_ref().map(|(bti, _)| bti.clone())
    }

    fn mt_take_bti(&mut self, bti: BtiHandle) -> Option<Self::Bti> {
        self.btis[bti.0].take().map(|(bti, _)| bti)
    }

    fn mt_bti_slot_free(&self, slot: usize) -> bool {
        self.btis[slot].is_none() && self.spec.borrow().is_bti_slot_free(slot)
    }

    fn mt_store_bti(&mut self, slot: usize, bti: Self::Bti) {
        self.btis[slot] = Some((bti, false));
    }

    fn mt_take_pmt(&mut self, pmt: PmtHandle) -> Option<Self::Pmt> {
        self.pmts[pmt.0].take()
    }

    fn mt_pmt_slot_free(&self, slot: usize) -> bool {
        self.pmts[slot].is_none()
    }

    fn mt_store_pmt(&mut self, slot: usize, pmt: Self::Pmt) {
        self.pmts[slot] = Some(pmt);
    }

    fn mt_bti_creator(&self) -> std::boxed::Box<dyn Fn(u64) -> Result<Self::Bti, Status> + Send> {
        let smmu = self.smmu.clone().expect("checked by the caller's `mt_begin`");
        std::boxed::Box::new(move |bti_id| smmu.create_bti(bti_id))
    }

    fn mt_device(&self) -> std::boxed::Box<dyn FnMut(Option<u16>) -> (bool, bool) + Send + '_> {
        let hw = self.hw();
        std::boxed::Box::new(move |fault| {
            let out;
            if let Some(stream_id) = fault {
                // Recorded if the stream is routed to a context bank, and the access is not one
                // the model answers with a diagnostic of its own.
                let has_bank = hw.find_context_bank_for_stream_id(stream_id).is_some();
                let (res, serviced) =
                    hw.device_access(stream_id, MT_NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
                out = (
                    has_bank && is_reported_fault(res.fault),
                    serviced.global || serviced.contexts != 0,
                );
            } else {
                let serviced = hw.service_pending_interrupts();
                out = (false, serviced.global || serviced.contexts != 0);
            }
            // (Both end by making the model inactive, which only puts the allocation limit
            // aside.)
            hw.activate();
            out
        })
    }

    fn mt_power(&self) -> std::boxed::Box<dyn FnMut(MtPowerStep) -> bool + Send + '_> {
        let smmu = self.smmu.clone().expect("checked by the caller's `mt_begin`");
        let hw = self.hw();
        std::boxed::Box::new(move |step| match step {
            MtPowerStep::Prepare => {
                let ok = smmu.prepare_power_off().is_ok();
                if ok {
                    hw.note_driver_stopped();
                }
                ok
            }
            MtPowerStep::Off => {
                hw.power_off();
                true
            }
            MtPowerStep::On => {
                hw.power_on();
                true
            }
            MtPowerStep::Reinit => smmu.reinit_after_power_on().is_ok(),
        })
    }

    fn mt_power_done(&mut self, succeeded: bool) {
        if !succeeded {
            self.power_cycle_failed = true;
        }
        self.hw_use = if self.mode() == ArmSmmuMode::Disabled { HwUse::NotOurs } else { HwUse::On };
    }

    fn mt_close_bti(bti: Self::Bti) {
        bti.on_dispatcher_zero_handles();
    }

    fn mt_map(
        bti: &Self::Bti,
        vmo: SmmuPinnedVmo,
        perms: u32,
        contiguous: RequireContiguousMapping,
    ) -> Result<Self::Pmt, Status> {
        bti.map(vmo, perms, contiguous)
    }

    fn mt_pmt_iova(pmt: &Self::Pmt) -> u64 {
        pmt.query_address(0, PAGE_SIZE as usize).map(|q| q.device_vaddr).unwrap_or(0)
    }

    fn mt_unpin(pmt: Self::Pmt) {
        pmt.release_pinned_memory();
        pmt.on_dispatcher_zero_handles();
    }

    fn mt_leak(pmt: Self::Pmt) {
        pmt.on_dispatcher_zero_handles();
    }

    fn mt_release_quarantine(bti: &Self::Bti) {
        bti.release_quarantine();
    }

    fn mt_bti_state(bti: &Self::Bti) -> (bool, usize) {
        (bti.in_fault_state(), bti.quarantine_count())
    }
}

impl SmmuUnderTest for RustSmmuV2Harness {
    fn backend_name(&self) -> &'static str {
        "Rust->Rust"
    }

    fn set_boot_option_mode(&mut self, mode_str: &str) {
        SmmuEnv::host_set_boot_option_mode(mode_str);
        let mode = Self::parse_mode_from_str(mode_str, self.hw.mmio_phys_base());
        self.spec.borrow_mut().set_mode(mode);
    }

    unsafe fn validate_mode_cstr(&mut self, mode_str: *const c_char) -> bool {
        // SAFETY: Caller guarantees `mode_str` is null or a valid C string.
        unsafe { validate_smmu_mode_cstr(mode_str) }
    }

    unsafe fn get_mode_cstr(
        &mut self,
        mode_str: *const c_char,
        base_addr: Option<u64>,
    ) -> Option<ArmSmmuMode> {
        // SAFETY: Caller guarantees `mode_str` is null or a valid C string.
        unsafe { get_smmu_mode_cstr(mode_str, base_addr) }
    }

    fn fetch_smmu(&mut self) -> Result<bool, Status> {
        zr::static_assert!(core::mem::size_of::<zx_iommu_desc_arm_smmu_t>() == 8);
        let desc_bytes = self.hw.mmio_phys_base().to_ne_bytes();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = SmmuV2::fetch(&desc_bytes);
        drop(_driver_call);
        self.hw.deactivate();
        match res {
            Ok(Some(smmu)) => {
                self.fetched_smmu = Some(smmu);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(status) => Err(status),
        }
    }

    fn release_fetched_smmu(&mut self) {
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        // As the IOMMU dispatcher does when its last handle is closed: the binding ends with
        // the reference.
        if let Some(smmu) = self.fetched_smmu.take() {
            smmu.unbind_user_mode();
        }
        drop(_driver_call);
        self.hw.deactivate();
    }

    fn destroy_smmu(&mut self) {
        self.cleanup_handles();
        self.spec.borrow_mut().on_smmu_destroyed();
    }

    fn create_bti(&mut self, bti_id: u64) -> Result<BtiHandle, Status> {
        if self.smmu.is_none() {
            return Err(Status::BAD_STATE);
        }
        let free_idx = (0..MAX_MODEL_BTIS)
            .find(|&idx| self.btis[idx].is_none() && self.spec.borrow().is_bti_slot_free(idx))
            .ok_or(Status::NO_RESOURCES)?;

        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = self.smmu.as_ref().expect("checked above").create_bti(bti_id);
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
        match res {
            Ok(bti) => {
                self.btis[free_idx] = Some((bti, false));
                let sid_mask = ((bti_id >> 16) & 0x7fff) as u32;
                let sid_val = ((bti_id & 0x7fff) as u32) & !sid_mask;
                let canon_bti_id = (u64::from(sid_mask) << 16) | u64::from(sid_val);
                self.spec.borrow_mut().on_bti_created(free_idx, canon_bti_id, sid_val, sid_mask);
                Ok(BtiHandle(free_idx))
            }
            Err(status) => Err(status),
        }
    }

    fn drop_bti(&mut self, bti: BtiHandle) {
        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        if let Some((bti_ref, closed)) = self.btis[bti.0].take() {
            if !closed {
                bti_ref.on_dispatcher_zero_handles();
                self.spec.borrow_mut().on_bti_zero_handles(bti.0);
            }
            drop(bti_ref);
            self.spec.borrow_mut().on_bti_dropped(bti.0);
        }
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
    }

    fn bti_release_quarantine(&mut self, bti: BtiHandle) {
        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        if let Some((bti_ref, _)) = self.btis[bti.0].as_ref() {
            bti_ref.release_quarantine();
            self.spec.borrow_mut().on_bti_release_quarantine(bti.0);
        }
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
    }

    fn bti_in_fault_state(&mut self, bti: BtiHandle) -> bool {
        self.btis[bti.0].as_ref().map(|(b, _)| b.in_fault_state()).unwrap_or(false)
    }

    fn bti_minimum_contiguity(&mut self, bti: BtiHandle) -> u64 {
        self.btis[bti.0].as_ref().map(|(b, _)| b.minimum_contiguity()).unwrap_or(0)
    }

    fn bti_aspace_size(&mut self, bti: BtiHandle) -> u64 {
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let size = self.btis[bti.0].as_ref().map(|(b, _)| b.aspace_size()).unwrap_or(0);
        drop(_driver_call);
        self.hw.deactivate();
        size
    }

    fn bti_pmo_count(&mut self, bti: BtiHandle) -> u64 {
        self.btis[bti.0].as_ref().map(|(b, _)| b.pmo_count()).unwrap_or(0)
    }

    fn bti_quarantine_count(&mut self, bti: BtiHandle) -> usize {
        self.btis[bti.0].as_ref().map(|(b, _)| b.quarantine_count()).unwrap_or(0)
    }

    fn bti_id(&mut self, bti: BtiHandle) -> u64 {
        self.btis[bti.0].as_ref().map(|(b, _)| b.bti_id()).unwrap_or(0)
    }

    fn bti_get_name(&mut self, bti: BtiHandle) -> [u8; ZX_MAX_NAME_LEN] {
        self.btis[bti.0]
            .as_ref()
            .map(|(bti_ref, _)| bti_ref.get_name().into_array())
            .unwrap_or([0u8; ZX_MAX_NAME_LEN])
    }

    fn bti_set_name(&mut self, bti: BtiHandle, name: &[u8]) {
        if let Some((bti_ref, _)) = self.btis[bti.0].as_ref() {
            bti_ref.set_name(name);
            self.spec.borrow_mut().on_bti_set_name(bti.0, name);
        }
    }

    fn bti_map_contiguous(
        &mut self,
        bti: BtiHandle,
        base_pa: u64,
        total_pages: usize,
        pin_offset: u64,
        pin_size: u64,
        perms: u32,
        require_contiguous: bool,
    ) -> Result<PmtHandle, Status> {
        if self.btis[bti.0].is_none() {
            return Err(Status::BAD_STATE);
        }
        let free_pmt_idx =
            self.pmts.iter().position(|slot| slot.is_none()).ok_or(Status::NO_RESOURCES)?;

        let vmo =
            SmmuPinnedVmo::new_contiguous_with_offset(base_pa, total_pages, pin_offset, pin_size);
        let req = if require_contiguous {
            RequireContiguousMapping::Yes
        } else {
            RequireContiguousMapping::No
        };

        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = self.btis[bti.0].as_ref().expect("checked above").0.map(vmo, perms, req);
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
        match res {
            Ok(pmt) => {
                let iova_base = match pmt.query_address(0, PAGE_SIZE as usize) {
                    Ok(q) => q.device_vaddr,
                    Err(status) => {
                        self.hw.record_hazard_fmt(format_args!(
                            "query_address(0, PAGE_SIZE) failed after contiguous map: {status:?}"
                        ));
                        self.pmts[free_pmt_idx] = Some(pmt);
                        return Err(status);
                    }
                };
                self.pmts[free_pmt_idx] = Some(pmt);
                self.spec.borrow_mut().on_pmt_mapped_contiguous(
                    free_pmt_idx,
                    bti.0,
                    iova_base,
                    base_pa + pin_offset,
                    pin_size,
                    perms,
                );
                Ok(PmtHandle(free_pmt_idx))
            }
            Err(status) => Err(status),
        }
    }

    fn bti_map_discontiguous(
        &mut self,
        bti: BtiHandle,
        page_paddrs: &[u64],
        pin_offset: u64,
        pin_size: u64,
        perms: u32,
        require_contiguous: bool,
    ) -> Result<PmtHandle, Status> {
        if self.btis[bti.0].is_none() {
            return Err(Status::BAD_STATE);
        }
        let free_pmt_idx =
            self.pmts.iter().position(|slot| slot.is_none()).ok_or(Status::NO_RESOURCES)?;

        let vmo = SmmuPinnedVmo::new_discontiguous_with_offset(page_paddrs, pin_offset, pin_size);
        let req = if require_contiguous {
            RequireContiguousMapping::Yes
        } else {
            RequireContiguousMapping::No
        };

        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = self.btis[bti.0].as_ref().expect("checked above").0.map(vmo, perms, req);
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
        match res {
            Ok(pmt) => {
                let iova_base = match pmt.query_address(0, PAGE_SIZE as usize) {
                    Ok(q) => q.device_vaddr,
                    Err(status) => {
                        self.hw.record_hazard_fmt(format_args!(
                            "query_address(0, PAGE_SIZE) failed after discontiguous map: {status:?}"
                        ));
                        self.pmts[free_pmt_idx] = Some(pmt);
                        return Err(status);
                    }
                };
                let start_page = (pin_offset / PAGE_SIZE) as usize;
                let num_pages = (pin_size / PAGE_SIZE) as usize;
                self.pmts[free_pmt_idx] = Some(pmt);
                self.spec.borrow_mut().on_pmt_mapped_discontiguous(
                    free_pmt_idx,
                    bti.0,
                    iova_base,
                    &page_paddrs[start_page..start_page + num_pages],
                    pin_size,
                    perms,
                );
                Ok(PmtHandle(free_pmt_idx))
            }
            Err(status) => Err(status),
        }
    }

    fn pmt_query_address(
        &mut self,
        pmt: PmtHandle,
        offset: u64,
        size: usize,
    ) -> Result<QueryAddressResult, Status> {
        let Some(pmt_ref) = self.pmts[pmt.0].as_ref() else {
            return Err(Status::BAD_STATE);
        };
        pmt_ref.query_address(offset, size)
    }

    fn pmt_unpin(&mut self, pmt: PmtHandle) {
        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        if let Some(pmt_ref) = self.pmts[pmt.0].as_ref() {
            pmt_ref.release_pinned_memory();
            self.spec.borrow_mut().on_pmt_unpinned(pmt.0);
        }
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
    }

    fn pmt_close(&mut self, pmt: PmtHandle) {
        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        if let Some(pmt_ref) = self.pmts[pmt.0].take() {
            pmt_ref.on_dispatcher_zero_handles();
            self.spec.borrow_mut().on_pmt_zero_handles(pmt.0);
            drop(pmt_ref);
            self.spec.borrow_mut().on_pmt_dropped(pmt.0);
        }
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
    }

    fn device_access(&mut self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult {
        self.power_on_to_observe();
        let Ok(sid) = u16::try_from(stream_id) else {
            return DmaTranslationResult::fault(DmaFaultType::UnmappedStream);
        };
        let (res, serviced) = self.hw.device_access(sid, iova, perms);
        self.note_serviced_interrupts(serviced);
        res
    }

    fn pmm_set_allocation_limit(&mut self, limit: u64) {
        self.hw.pmm_set_allocation_limit(limit);
    }

    fn pmm_clear_allocation_limit(&mut self) {
        self.hw.pmm_clear_allocation_limit();
    }

    fn pmm_allocated_page_count(&self) -> usize {
        self.hw.pmm_allocated_page_count()
    }

    fn cache_clean_count(&self) -> usize {
        self.hw.cache_clean_count()
    }

    fn tlb_inval_count(&self) -> usize {
        self.hw.tlb_inval_count()
    }

    fn tlb_sync_count(&self) -> usize {
        self.hw.tlb_sync_count()
    }

    fn has_hazard(&self) -> bool {
        self.hw.has_hazard()
    }

    fn hazard_reason(&self) -> std::string::String {
        self.hw.hazard_reason()
    }

    fn hazard_count(&self) -> usize {
        self.hw.hazard_count()
    }

    fn clear_hazards(&mut self) {
        self.hw.clear_hazard();
    }

    fn translate_dma(&mut self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult {
        self.power_on_to_observe();
        let Ok(sid) = u16::try_from(stream_id) else {
            return DmaTranslationResult::fault(DmaFaultType::UnmappedStream);
        };
        self.hw.translate_dma(sid, iova, perms)
    }

    fn spec_translate_dma(&self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult {
        self.spec.borrow().translate_dma(stream_id, iova, perms)
    }

    fn spec_expected_bti_aspace_size(&self) -> u64 {
        self.spec.borrow().expected_bti_aspace_size()
    }

    fn read_poc_dram64(&self, pa: u64) -> Option<u64> {
        self.hw.read_poc_dram64(pa)
    }

    fn verify_invariants(&mut self) -> bool {
        // A fault interrupt which became deliverable during the last operation (for example
        // one recorded while the interrupt was disabled, and since re-enabled) fires now.
        let _driver_call = self.enter_driver_call();
        let serviced = self.hw.service_pending_interrupts();
        self.note_serviced_interrupts(serviced);
        if !self.hw.verify_quiescent() {
            return false;
        }
        if self.power_cycle_failed {
            debug::dprintf!(INFO, "A power cycle made around an operation failed\n");
            return false;
        }
        if self.smmu.is_some() && self.mode() != ArmSmmuMode::Disabled && self.hw_use != HwUse::On {
            // No interrupt line of hardware which is not in use is listened to.
            if let Some(line) = self.hw.first_unmasked_line() {
                debug::dprintf!(
                    INFO,
                    "Interrupt {:#x} is unmasked while the SMMU is not in use\n",
                    line
                );
                return false;
            }
            if self.hw_use == HwUse::Prepared {
                // Nothing gets through, whatever the BTIs hold, handoff streams included.
                for range in PREPARED_PROBE_SID_RANGES {
                    for sid in range {
                        for iova in PREPARED_PROBE_IOVAS {
                            let res = self.hw.translate_dma(sid, iova, IOMMU_FLAG_PERM_READ);
                            if res.is_ok() {
                                debug::dprintf!(
                                    INFO,
                                    "[Prepared for power-off] sid={:#x} iova={:#x} got through: {:?}\n",
                                    sid,
                                    iova,
                                    res
                                );
                                return false;
                            }
                        }
                    }
                }
            }
            // The hardware is not translating, so there is nothing to compare with the
            // reference specification, nor is the hardware expected to hold what the shadow does.
            return true;
        }
        // With the hardware in use, every register which holds state equals the driver's copy
        // of it: nothing the driver wrote was lost or altered, and nothing changed a register
        // behind the driver's back.
        if let Some(smmu) = self.smmu.as_ref() {
            self.hw.activate();
            let _driver_call = self.enter_driver_call();
            self.hw.set_harness_reading(true);
            let matches = smmu.shadow_matches_hardware_for_test();
            self.hw.set_harness_reading(false);
            drop(_driver_call);
            self.hw.deactivate();
            if !matches {
                debug::dprintf!(INFO, "The register shadow differs from the hardware\n");
                return false;
            }
        }
        if !self.spec.borrow().verify_distinct_contexts(|sid| {
            u16::try_from(sid).ok().and_then(|s| self.hw.find_context_bank_for_stream_id(s))
        }) {
            return false;
        }
        let hw = self.hw();
        self.spec.borrow().verify_all_mappings(|sid, iova, perms| match u16::try_from(sid) {
            Ok(s) => hw.translate_dma(s, iova, perms),
            Err(_) => DmaTranslationResult::fault(DmaFaultType::UnmappedStream),
        })
    }

    fn reset_default(&mut self, mode_str: &str) {
        SmmuV2UnderTest::reset_with_config(self, mode_str, self.default_cfg);
    }

    fn create_smmu(&mut self) -> Result<(), Status> {
        SmmuV2UnderTest::create_smmu_with_handoff(self, &[])
    }

    fn try_create_duplicate_smmu(&mut self) -> Result<(), Status> {
        SmmuV2UnderTest::try_create_duplicate_smmu_with_handoff(self, &[])
    }

    fn context_for_stream(&self, stream_id: u32) -> Option<u32> {
        u16::try_from(stream_id).ok().and_then(|s| self.hw.find_context_bank_for_stream_id(s))
    }

    fn inject_stream_fault(&mut self, stream_id: u32) -> bool {
        self.power_on_to_observe();
        let Ok(sid) = u16::try_from(stream_id) else {
            return false;
        };
        let Some(cb_ndx) = self.hw.find_context_bank_for_stream_id(sid) else {
            return false;
        };
        // FSR.TF (bit 1), a recognisable fault address, and an arbitrary non-zero FSYNR0.
        SmmuV2UnderTest::inject_context_fault_irq(self, cb_ndx, 0x2, 0xbad0_0000, 0x1, sid)
    }

    fn stage1_roots(&self, out: &mut [Stage1Root; MAX_SIM_CONTEXT_BANKS]) -> usize {
        // One entry for every implemented context bank, in index order.
        let count = (self.hw.hardware_config().num_cb as usize).min(MAX_SIM_CONTEXT_BANKS);
        for (cb, root) in out.iter_mut().enumerate().take(count) {
            let ttbr0 = self.hw.read_cb_ttbr0(cb as u32);
            *root = Stage1Root {
                context: cb as u32,
                enabled: (self.hw.read_cb_sctlr(cb as u32) & 1) != 0,
                asid: self.hw.effective_asid(cb),
                root_pa: ttbr0 & VALID_ADDR_MASK,
            };
        }
        count
    }

    fn run_concurrent_round(&mut self, round: &MtRound) -> Option<Vec<Vec<MtOutcome>>> {
        run_round(self, round)
    }
}

impl SmmuV2UnderTest for RustSmmuV2Harness {
    fn read_gr0_cr0(&self) -> u32 {
        self.hw.read_gr0_cr0()
    }

    fn read_gr0_smr(&self, idx: u32) -> u32 {
        self.hw.read_gr0_smr(idx)
    }

    fn read_gr0_s2cr(&self, idx: u32) -> u32 {
        self.hw.read_gr0_s2cr(idx)
    }

    fn read_gr0_gfsr(&self) -> u32 {
        self.hw.read_gr0_gfsr()
    }

    fn read_gr1_cbar(&self, cb_idx: u32) -> u32 {
        self.hw.read_gr1_cbar(cb_idx)
    }

    fn read_gr1_cba2r(&self, cb_idx: u32) -> u32 {
        self.hw.read_gr1_cba2r(cb_idx)
    }

    fn read_cb_sctlr(&self, cb_idx: u32) -> u32 {
        self.hw.read_cb_sctlr(cb_idx)
    }

    fn read_cb_tcr(&self, cb_idx: u32) -> u32 {
        self.hw.read_cb_tcr(cb_idx)
    }

    fn read_cb_tcr2(&self, cb_idx: u32) -> u32 {
        self.hw.read_cb_tcr2(cb_idx)
    }

    fn read_cb_ttbr0(&self, cb_idx: u32) -> u64 {
        self.hw.read_cb_ttbr0(cb_idx)
    }

    fn read_cb_fsr(&self, cb_idx: u32) -> u32 {
        self.hw.read_cb_fsr(cb_idx)
    }

    fn reset_with_config(&mut self, mode_str: &str, cfg: SimHardwareConfig) {
        self.cleanup_handles();
        SmmuEnv::host_set_boot_option_mode(mode_str);
        let mode = Self::parse_mode_from_str(mode_str, self.hw.mmio_phys_base());
        {
            let mut spec = self.spec.borrow_mut();
            spec.reset(mode);
            if cfg.powered_at_boot {
                if let Some(bits) = crate::arm_smmu::v2::registers::ubs_bits(cfg.ubs) {
                    spec.set_enforced_aspace_size(1u64 << bits.min(48));
                }
            } else {
                // An off-at-boot SMMUv2 starts provisionally capped at the architectural 32-bit
                // minimum until first power-on probes `IDR2.UBS`.
                spec.set_enforced_aspace_size(1u64 << 32);
            }
        }
        self.hw.reset_with_config(cfg);
        self.hw_use = HwUse::NotOurs;
        self.power_cycle_ops = 0;
        self.awaiting_first_power_on = false;
        self.boot_off_ops = 0;
        self.power_cycle_failed = false;
    }

    fn preconfigure_bootloader_smrg(
        &mut self,
        smrg_idx: u32,
        sid: u16,
        mask: u16,
        s2cr_type: u32,
        cb_ndx: u32,
        cbar_type: u32,
        sctlr_m: bool,
        va64: bool,
        configure_cb: bool,
    ) {
        self.hw.preconfigure_bootloader_smrg(
            smrg_idx,
            sid,
            mask,
            s2cr_type,
            cb_ndx,
            cbar_type,
            sctlr_m,
            va64,
            configure_cb,
        );
    }

    fn poke_gr0_smr(&mut self, idx: u32, val: u32) {
        self.hw.poke_gr0_smr(idx, val);
    }

    fn global_irq_num(&self) -> u32 {
        self.hw.global_irq_num()
    }

    fn base_context_irq_num(&self) -> u32 {
        self.hw.base_context_irq_num()
    }

    fn create_smmu_with_handoff(&mut self, handoff_smrs: &[u32]) -> Result<(), Status> {
        self.hw.prepare_zbi_config(handoff_smrs);
        self.create_from_boot_data()
    }

    fn try_create_duplicate_smmu_with_handoff(
        &mut self,
        handoff_smrs: &[u32],
    ) -> Result<(), Status> {
        self.hw.prepare_zbi_config(handoff_smrs);
        let zbi_cfg = self.hw.zbi_config();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = SmmuV2::create(&zbi_cfg);
        match res {
            Ok(dup) => {
                SmmuV2::destroy_for_test(dup);
                drop(_driver_call);
                self.hw.deactivate();
                Ok(())
            }
            Err(status) => {
                drop(_driver_call);
                self.hw.deactivate();
                Err(status)
            }
        }
    }

    fn inject_global_fault_irq(
        &mut self,
        gfsr: u32,
        gfar: u64,
        gfsynr0: u32,
        gfsynr1: u32,
    ) -> bool {
        self.power_on_to_observe();
        let _driver_call = self.enter_driver_call();
        self.hw.inject_global_fault_irq(gfsr, gfar, gfsynr0, gfsynr1)
    }

    fn latch_context_fault(
        &mut self,
        cb_idx: u32,
        fsr: u32,
        far: u64,
        fsynr0: u32,
        cbfrsynra_sid: u16,
    ) {
        self.power_on_to_observe();
        assert!((cb_idx as usize) < self.hw.hardware_config().num_cb as usize);
        self.hw.latch_context_fault(cb_idx as usize, fsr, far, fsynr0, cbfrsynra_sid);
    }

    fn inject_context_fault_irq(
        &mut self,
        cb_idx: u32,
        fsr: u32,
        far: u64,
        fsynr0: u32,
        cbfrsynra_sid: u16,
    ) -> bool {
        self.power_on_to_observe();
        let _driver_call = self.enter_driver_call();
        let serviced = self.hw.inject_context_fault_irq(cb_idx, fsr, far, fsynr0, cbfrsynra_sid);
        self.note_serviced_interrupts(serviced);
        (serviced.contexts & (1u128 << cb_idx)) != 0
    }

    fn is_irq_masked(&mut self, vector: u32) -> bool {
        SmmuEnv::host_interrupt_mock_select_slot(self.hw.irq_slot());
        SmmuEnv::host_interrupt_mock_is_masked(vector)
    }

    fn is_global_fault_status_cleared(&self) -> bool {
        self.hw.read_gr0_gfsr() == 0 && self.hw.global_fault_syndrome_is_clear()
    }

    fn is_context_fault_status_cleared(&self, cb_idx: u32) -> bool {
        self.hw.read_cb_fsr(cb_idx) == 0
    }

    fn is_context_fault_irq_enabled(&self, cb_idx: u32) -> bool {
        // SMMUv2 `SMMU_CBn_SCTLR.CFIE` is bit 6.
        (self.hw.read_cb_sctlr(cb_idx) & (1 << 6)) != 0
    }

    fn hardware_config(&self) -> SimHardwareConfig {
        self.hw.hardware_config()
    }
}

/// Maximum number of translation table pages a [`DetectorFixture`] can own.
const MAX_FIXTURE_PAGES: usize = 8;

/// Context bank used by the detector self-tests.
const FIXTURE_CB: u32 = 0;
/// `CBAR` as the fixture programs it: `TYPE` stage 1 with stage 2 bypass, `MemAttr` 0b1111,
/// `BPSHCFG` 0b11.
const FIXTURE_CBAR: u32 = (1 << 16) | (0b1111 << 12) | (0b11 << 8);
/// `TCR2` as the fixture programs it: `SEP` upstream, 16-bit ASIDs, 48-bit output.
const FIXTURE_TCR2: u32 = (0b111 << 15) | (1 << 4) | 5;
/// `TCR` as the fixture programs it: `EPD1`, `T0SZ = 16` (48-bit input).
const FIXTURE_TCR: u32 = (1 << 23) | 16;
/// Stream ID used by the detector self-tests.
const FIXTURE_SID: u16 = 0x0010;
/// ASID used by the detector self-tests.
const FIXTURE_ASID: u16 = 0x5a00;

/// Hand-built translation tables driven straight into a [`SimSmmuV2`], with no driver
/// in between.
///
/// The model exists to catch driver mistakes, so each of its detectors needs a test that makes
/// the mistake on purpose and checks that the detector fires. Those tests cannot go through the
/// driver (which does not make the mistakes), so they program the simulated registers and write
/// descriptors directly.
struct DetectorFixture {
    hw: core::pin::Pin<kalloc::Box<SimSmmuV2>>,
    pages: [Option<SmmuPage>; MAX_FIXTURE_PAGES],
}

impl DetectorFixture {
    fn new() -> Option<Self> {
        let hw = match SimSmmuV2::new_boxed(
            DEFAULT_RUST_MODEL_MMIO_PHYS,
            DEFAULT_RUST_MODEL_GLOBAL_IRQ,
            DEFAULT_RUST_MODEL_BASE_CB_IRQ,
            DEFAULT_RUST_MODEL_IRQ_SLOT,
        ) {
            Ok(hw) => hw,
            Err(status) => {
                debug::dprintf!(
                    INFO,
                    "DETECTOR SELF-TEST FAILURE: SimSmmuV2::new_boxed failed: {:?}\n",
                    status
                );
                return None;
            }
        };
        hw.activate();
        // The routing checks depend on the operating mode the driver was asked for.
        SmmuEnv::host_set_boot_option_mode("enforced");
        Some(Self { hw, pages: [None; MAX_FIXTURE_PAGES] })
    }

    fn assert_owned(&self, table_pa: u64) {
        assert!(
            self.pages.iter().any(|p| p.is_some_and(|page| page.paddr() == table_pa)),
            "DetectorFixture: table page {table_pa:#x} is not owned by this fixture"
        );
    }

    /// Allocates a translation table page which is zero in both the CPU and PoC views.
    fn alloc_table(&mut self) -> u64 {
        self.hw.activate();
        let page = SmmuEnv::alloc_page(0).expect("fixture page allocation");
        let slot = self.pages.iter_mut().find(|p| p.is_none()).expect("fixture page slot");
        *slot = Some(page);
        let pa = page.paddr();
        self.zero_and_clean(pa);
        pa
    }

    /// Zeroes and cleans `table_pa` directly, deliberately bypassing `zero_table_page` so that
    /// preparing a freshly allocated or about-to-be-freed page does not trigger the PTE write
    /// observer.
    fn zero_and_clean(&mut self, table_pa: u64) {
        self.assert_owned(table_pa);
        self.hw.activate();
        let vaddr = SmmuEnv::paddr_to_physmap(table_pa);
        // SAFETY: `vaddr` is the physmap address of a page owned by this fixture.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
                0,
                PAGE_SIZE_USIZE,
            );
        }
        // SAFETY: This is the physmap address of a page owned by this fixture.
        unsafe {
            SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
        }
    }

    /// Writes descriptor `val` into the CPU view of `table_pa[idx]`, as the driver would.
    fn write(&mut self, table_pa: u64, idx: usize, val: u64, level: u32) {
        self.assert_owned(table_pa);
        self.hw.activate();
        // SAFETY: `table_pa` is a page owned by this fixture.
        let table = unsafe { table_slice(SmmuEnv::paddr_to_physmap(table_pa)) };
        write_pte(&table[idx], val, level);
    }

    /// Cleans the whole of `table_pa` to the PoC.
    fn clean(&mut self, table_pa: u64) {
        self.assert_owned(table_pa);
        self.hw.activate();
        // SAFETY: This is the physmap address of a page owned by this fixture.
        unsafe {
            SmmuEnv::clean_dcache_range(SmmuEnv::paddr_to_physmap(table_pa), PAGE_SIZE_USIZE);
        }
    }

    /// Returns `table_pa` to the PMM. The page must already be zero in both views.
    fn free(&mut self, table_pa: u64) {
        self.hw.activate();
        let slot = self
            .pages
            .iter_mut()
            .find(|p| p.is_some_and(|page| page.paddr() == table_pa))
            .expect("fixture page to free");
        let page = slot.take().unwrap();
        // SAFETY: `page` was allocated by `alloc_table` and is no longer referenced here.
        unsafe {
            SmmuEnv::free_page(page);
        }
    }

    /// Programs `FIXTURE_CB` for stage 1 AArch64 translation through `root_pa`.
    fn enable_context(&mut self, root_pa: u64) {
        // CBAR: stage 1 with stage 2 bypass, and a stage 2 attribute step which changes nothing.
        self.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), FIXTURE_CBAR);
        self.hw.write_gr1_32(0x800 + 4 * u64::from(FIXTURE_CB), 1); // CBA2R.VA64
        // TCR2: SEP upstream, 16-bit ASIDs, 48-bit output.
        self.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2);
        self.hw.write_cb_32(FIXTURE_CB, 0x038, 0xff); // MAIR0: attribute 0 is normal memory
        self.hw.write_cb_64(FIXTURE_CB, 0x020, (u64::from(FIXTURE_ASID) << 48) | root_pa); // TTBR0
        self.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16); // TCR: EPD1, T0SZ = 16
        self.hw.write_cb_32(FIXTURE_CB, 0x000, 1); // SCTLR.M
        // Route `FIXTURE_SID` to the context, forced to unprivileged as the driver does.
        self.hw.write_gr0_32(0x000, 1 << 10); // sCR0: CLIENTPD = 0, USFCFG = 1
        self.route_stream(2);
        self.hw.write_gr0_32(0x800, (1 << 31) | u32::from(FIXTURE_SID)); // SMR0: valid
    }

    /// Points `S2CR0` at the fixture's context with the given `PRIVCFG` encoding.
    fn route_stream(&mut self, privcfg: u32) {
        self.hw.write_gr0_32(0xc00, (privcfg << 24) | FIXTURE_CB); // TYPE = translation
    }

    /// Simulates a device access by `FIXTURE_SID`.
    fn translate(&mut self, iova: u64, perms: u32) -> DmaTranslationResult {
        self.hw.translate_dma(FIXTURE_SID, iova, perms)
    }

    fn tlbi_va(&mut self, iova: u64) {
        self.hw.write_cb_64(FIXTURE_CB, 0x600, (u64::from(FIXTURE_ASID) << 48) | (iova >> 12));
    }

    /// Posts a "last level only" invalidation by address (`TLBIVAL`).
    fn tlbi_va_leaf(&mut self, iova: u64) {
        self.hw.write_cb_64(FIXTURE_CB, 0x620, ((FIXTURE_ASID as u64) << 48) | (iova >> 12));
    }

    fn tlbi_asid(&mut self) {
        self.hw.write_cb_32(FIXTURE_CB, 0x610, FIXTURE_ASID as u32);
    }

    /// Issues `TLBSYNC` and polls `TLBSTATUS` until the sync is complete.
    fn sync(&mut self) {
        self.sync_on(FIXTURE_CB);
    }

    /// Issues `TLBSYNC` on context bank `cb` and polls that bank's `TLBSTATUS` to completion.
    fn sync_on(&mut self, cb: u32) {
        self.hw.write_cb_32(cb, 0x7f0, 0);
        while self.hw.read_cb_32(cb, 0x7f4) != 0 {}
    }

    /// Writes `TLBSYNC` without waiting for it to complete.
    fn sync_without_waiting(&mut self) {
        self.hw.write_cb_32(FIXTURE_CB, 0x7f0, 0);
    }

    /// Issues `sTLBGSYNC` and polls `sTLBGSTATUS` until the sync is complete.
    fn global_sync(&mut self) {
        self.hw.write_gr0_32(0x070, 0);
        while self.hw.read_gr0_32(0x074) != 0 {}
    }

    /// Checks that no hazard has been recorded so far.
    fn expect_no_hazard(&mut self, what: &str) -> bool {
        if self.hw.has_hazard() {
            debug::dprintf!(
                INFO,
                "DETECTOR SELF-TEST FAILURE: {}: unexpected hazard: {}\n",
                what,
                self.hw.hazard_reason()
            );
            return false;
        }
        true
    }

    /// Checks that a hazard whose text contains `needle` was recorded, then clears all hazards.
    fn expect_hazard(&mut self, what: &str, needle: &str) -> bool {
        let found = self.hw.hazards_contain(needle);
        if !found {
            debug::dprintf!(
                INFO,
                "DETECTOR SELF-TEST FAILURE: {}: expected a hazard containing \"{}\" ({} recorded, \
                 first: \"{}\")\n",
                what,
                needle,
                self.hw.hazard_count(),
                self.hw.hazard_reason()
            );
        }
        self.hw.clear_hazard();
        found
    }
}

impl Drop for DetectorFixture {
    fn drop(&mut self) {
        // Stop routing and translation first so that tearing the tables down is not itself
        // reported.
        self.hw.write_gr0_32(0x000, 1); // sCR0.CLIENTPD
        self.hw.write_cb_32(FIXTURE_CB, 0x000, 0);
        self.tlbi_asid();
        self.sync();
        for i in 0..MAX_FIXTURE_PAGES {
            if let Some(page) = self.pages[i] {
                let pa = page.paddr();
                self.zero_and_clean(pa);
                self.free(pa);
            }
        }
    }
}

/// Builds a fixture whose context is enabled with `root -> l1 -> l2 -> l3` linked for IOVA 0 and
/// one valid leaf at IOVA 0, all visible in PoC DRAM. Returns `(fixture, [root, l1, l2, l3])`.
fn fixture_with_one_mapping() -> Option<(DetectorFixture, [u64; 4])> {
    let mut f = DetectorFixture::new()?;
    let t = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];
    f.write(t[3], 0, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.clean(t[3]);
    for level in (0..3usize).rev() {
        f.write(t[level], 0, make_table_entry(t[level + 1]), level as u32);
        f.clean(t[level]);
    }
    f.enable_context(t[0]);
    Some((f, t))
}

macro_rules! detector_check {
    ($cond:expr) => {
        if !($cond) {
            debug::dprintf!(INFO, "DETECTOR SELF-TEST FAILURE at {}:{}\n", file!(), line!());
            return false;
        }
    };
}

/// A table is unlinked and freed with no TLB invalidation while no leaf was ever cached under
/// it. Only a walk cache (not a leaf-only TLB) can notice.
fn detector_table_freed_while_in_walk_cache() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let root = f.alloc_table();
    let l1 = f.alloc_table();
    f.write(root, 0, make_table_entry(l1), 0);
    f.clean(root);
    f.enable_context(root);
    detector_check!(f.expect_no_hazard("empty table linked"));

    f.write(root, 0, 0, 0);
    f.clean(root);
    f.free(l1);
    detector_check!(f.expect_hazard("table freed without TLBI", "Premature page-table free"));

    // The correct sequence is accepted.
    let l1b = f.alloc_table();
    f.write(root, 1, make_table_entry(l1b), 0);
    f.clean(root);
    f.write(root, 1, 0, 0);
    f.clean(root);
    f.tlbi_asid();
    f.sync();
    f.free(l1b);
    detector_check!(f.expect_no_hazard("table freed after TLBI + sync"));
    true
}

/// Table pages retired to a page cache must not be trimmed, reused, or left un-invalidated at
/// quiescence before their covering TLBI + sync completes.
fn detector_table_cache_ordering() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let root = f.alloc_table();
    let l1 = f.alloc_table();
    let other = f.alloc_table();
    f.write(root, 0, make_table_entry(l1), 0);
    f.clean(root);
    f.enable_context(root);
    detector_check!(f.expect_no_hazard("table linked"));

    // Valid order: retire, invalidate + sync, then trim and reuse.
    f.write(root, 0, 0, 0);
    f.clean(root);
    SmmuEnv::observe_table_cache(TableCacheEvent::Retired, SmmuEnv::paddr_to_page(l1), 1);
    f.tlbi_asid();
    f.sync();
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 1);
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, SmmuEnv::paddr_to_page(l1), 1);
    detector_check!(f.expect_no_hazard("retire, TLBI + sync, trim, reuse"));

    // Re-link and retire without invalidating.
    f.write(root, 0, make_table_entry(l1), 0);
    f.clean(root);
    f.write(root, 0, 0, 0);
    f.clean(root);
    SmmuEnv::observe_table_cache(TableCacheEvent::Retired, SmmuEnv::paddr_to_page(l1), 1);

    // Another cache's trim or reuse of an unrelated page is independent and must not report a
    // hazard while `l1` is retired to cache 1.
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 2);
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, SmmuEnv::paddr_to_page(other), 2);
    detector_check!(!f.hw.has_hazard());

    // Trim before invalidation.
    SmmuEnv::observe_table_cache(TableCacheEvent::Trim, None, 1);
    detector_check!(f.expect_hazard("trim before TLBI", "Page cache trimmed while 1 retired"));

    // Reuse of the still-referenced retired table before invalidation.
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, SmmuEnv::paddr_to_page(l1), 1);
    detector_check!(
        f.expect_hazard("reuse retired table before TLBI", "taken out of the page cache for reuse")
    );

    // Reuse of an unrelated cached page while a retired table still awaits invalidation.
    SmmuEnv::observe_table_cache(TableCacheEvent::Reused, SmmuEnv::paddr_to_page(other), 1);
    detector_check!(f.expect_hazard(
        "reuse other cached page before TLBI",
        "while 1 retired table page(s) still await"
    ));

    // Retired table left un-invalidated at quiescence.
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard(
        "retired table left un-invalidated at quiescence",
        "were never invalidated by the end of the operation"
    ));

    // Completing invalidation clears the retired table cleanly.
    f.tlbi_asid();
    f.sync();
    detector_check!(f.hw.verify_quiescent());
    detector_check!(f.expect_no_hazard("retired table invalidated"));
    true
}

/// A table descriptor that is valid in PoC DRAM points at memory which is not an allocated page.
fn detector_walk_reaches_unallocated_table() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let root = f.alloc_table();
    f.enable_context(root);
    f.write(root, 0, make_table_entry(0x0000_7000_dead_0000), 0);
    f.clean(root);
    detector_check!(f.expect_hazard("dangling table descriptor", "unallocated table page"));
    true
}

/// A table descriptor is replaced through an invalid state, but with no TLB invalidation in
/// between, so the old table is still in the walk cache when the new one becomes loadable.
fn detector_table_replaced_without_tlbi() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let root = f.alloc_table();
    let l1a = f.alloc_table();
    let l1b = f.alloc_table();
    f.write(root, 0, make_table_entry(l1a), 0);
    f.clean(root);
    f.enable_context(root);
    f.write(root, 0, 0, 0);
    f.clean(root);
    detector_check!(f.expect_no_hazard("table descriptor broken"));
    f.write(root, 0, make_table_entry(l1b), 0);
    detector_check!(f.expect_hazard("table remade without TLBI", "un-invalidated version"));
    true
}

/// A leaf is unmapped and cleaned but never invalidated; a DMA access still hits the cached leaf.
fn detector_stale_leaf_hit() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.expect_no_hazard("one mapping"));
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("unmapped without TLBI", "Stale PWC/IOTLB hit"));

    // After invalidate + sync the same access is an ordinary translation fault.
    f.tlbi_va(0);
    f.sync();
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!(f.expect_no_hazard("unmapped with TLBI + sync"));
    true
}

/// A pinned page is released while a leaf descriptor (in memory or cached) still translates
/// to it. Releasing one of two pins is fine; releasing the last pin before unmap + TLBI +
/// sync is reported as a hazard; releasing it after unmap + TLBI + sync is accepted.
fn detector_pinned_page_released_while_mapped() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    const PAGE_PA: u64 = 0x8000_0000;
    detector_check!(f.expect_no_hazard("one mapping"));

    // Two pins on the same page: releasing the first leaves the page pinned.
    let vmo_a = SmmuPinnedVmo::new_contiguous_with_offset(PAGE_PA, 1, 0, PAGE_SIZE);
    let vmo_b = SmmuPinnedVmo::new_contiguous_with_offset(PAGE_PA, 1, 0, PAGE_SIZE);
    drop(vmo_a);
    detector_check!(f.expect_no_hazard("first of two pins released"));

    // Releasing the last pin while still mapped in memory is a hazard.
    drop(vmo_b);
    detector_check!(f.expect_hazard("pinned page released while mapped", "Pinned page"));

    // Unmapping without TLBI + sync still leaves the leaf cached, so releasing is a hazard.
    let vmo_c = SmmuPinnedVmo::new_contiguous_with_offset(PAGE_PA, 1, 0, PAGE_SIZE);
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    drop(vmo_c);
    detector_check!(f.expect_hazard("pinned page released before TLBI + sync", "Pinned page"));

    // After TLBI + sync the page is no longer reachable and releasing the pin is accepted.
    let vmo_d = SmmuPinnedVmo::new_contiguous_with_offset(PAGE_PA, 1, 0, PAGE_SIZE);
    f.tlbi_va(0);
    f.sync();
    drop(vmo_d);
    detector_check!(f.expect_no_hazard("pinned page released after unmap + TLBI + sync"));
    true
}

/// A leaf is cleared in the CPU view and invalidated, but the clear is never cleaned to the PoC,
/// so the sync reloads the old descriptor and remapping the slot triggers a Break-Before-Make
/// hazard.
fn detector_missing_clean_before_sync() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 0, 0, 3);
    // No clean of t[3] here.
    f.tlbi_va(0);
    f.sync();
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.is_ok());
    // The driver believes the page is unmapped; hardware still translates it. Remapping the slot
    // exposes the conflict.
    f.write(t[3], 0, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 3);
    detector_check!(f.expect_hazard("missing clean before sync", "Break-Before-Make"));
    true
}

/// A store into an allocated page which nothing points at is caught by the end-of-operation sweep,
/// unless the page is the named device-written page; freeing that page clears the exemption so a
/// subsequent reuse of the same physical address is checked again.
fn detector_uncleaned_store_sweep() -> bool {
    {
        let Some(mut f) = DetectorFixture::new() else {
            return false;
        };
        let page = f.alloc_table();
        f.write(page, 5, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 3);
        detector_check!(f.expect_no_hazard("valid store into unlinked page"));
        detector_check!(!f.hw.verify_quiescent());
        detector_check!(
            f.expect_hazard("store never cleaned", "holds a store which was not cleaned")
        );
        f.clean(page);
        detector_check!(f.hw.verify_quiescent());
        detector_check!(f.expect_no_hazard("store cleaned"));
    }

    let Ok(mut uninit) = kalloc::Box::<SimPhysMem>::try_new_uninit() else {
        return false;
    };
    // SAFETY: `init_in_place` initializes every field of `SimPhysMem`.
    let mut phys_mem = unsafe {
        SimPhysMem::init_in_place(uninit.as_mut_ptr());
        uninit.assume_init()
    };
    let Ok(page) = SmmuEnv::alloc_page(0) else {
        return false;
    };
    let pa = page.paddr();
    let vaddr = SmmuEnv::paddr_to_physmap(pa);
    // SAFETY: `vaddr` is the physmap address of `page`, exclusively owned here.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
            0,
            PAGE_SIZE_USIZE,
        );
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
    phys_mem.on_page_alloc(pa);
    detector_check!(phys_mem.first_uncleaned_store().is_none());

    // Dirty word 3 without cleaning: caught when ordinary, skipped while named as device-written.
    // SAFETY: `vaddr` is the physmap address of `page`.
    unsafe {
        table_slice(vaddr)[3].store(0x1234, core::sync::atomic::Ordering::Relaxed);
    }
    detector_check!(phys_mem.first_uncleaned_store() == Some((pa, 24, 0x1234, 0)));
    phys_mem.set_device_written_page(pa);
    detector_check!(phys_mem.first_uncleaned_store().is_none());

    // Freeing `pa` in `SimPhysMem` must clear `device_written_page` so that if a later allocation
    // reuses the same physical address, an uncleaned store to it is caught again.
    // SAFETY: `vaddr` is the physmap address of `page`.
    unsafe {
        table_slice(vaddr)[3].store(0, core::sync::atomic::Ordering::Relaxed);
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
    detector_check!(phys_mem.on_page_free(pa));
    phys_mem.on_page_alloc(pa);
    // SAFETY: `vaddr` is the physmap address of `page`.
    unsafe {
        table_slice(vaddr)[3].store(0x5678, core::sync::atomic::Ordering::Relaxed);
    }
    detector_check!(phys_mem.first_uncleaned_store() == Some((pa, 24, 0x5678, 0)));

    // SAFETY: `vaddr` is the physmap address of `page`; `page` is zero in both views and no
    // longer referenced after `free_page`.
    unsafe {
        table_slice(vaddr)[3].store(0, core::sync::atomic::Ordering::Relaxed);
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
        SmmuEnv::free_page(page);
    }
    true
}

/// A leaf is written and then cleared again before it was ever cleaned to the PoC, and the clear
/// is not invalidated. The CPU cache may have written the valid value back in between, so
/// hardware may have cached it.
fn detector_written_then_cleared_without_tlbi() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 1, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.write(t[3], 1, 0, 3);
    f.clean(t[3]);
    detector_check!(f.expect_no_hazard("transient leaf"));
    let res = f.translate(0x1040, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("transient leaf not invalidated", "Stale PWC/IOTLB hit"));

    f.tlbi_va(0x1000);
    f.sync();
    let res = f.translate(0x1040, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!(f.expect_no_hazard("transient leaf invalidated"));
    true
}

/// A leaf is unmapped and cleaned, and the operation "returns" with the invalidation missing, or
/// posted but not synced. Nothing ever touches that address again.
fn detector_stale_entry_at_quiescence() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.hw.verify_quiescent());
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("no TLBI at quiescence", "Stale cached descriptor"));

    f.tlbi_va(0);
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("TLBI without sync at quiescence", "not synced to completion"));

    f.sync();
    detector_check!(f.hw.verify_quiescent());
    true
}

/// An invalidation is posted in one context bank and synced in a different one. A context bank
/// sync covers only its own bank (IHI 0062D.c section 5.4.2), so the entry must survive. A global
/// sync covers every bank.
fn detector_sync_on_wrong_context_bank() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.tlbi_va(0);
    f.sync_on(FIXTURE_CB + 1);
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("sync on the wrong context bank", "Stale PWC/IOTLB hit"));

    f.global_sync();
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!(f.hw.verify_quiescent());
    true
}

/// A sync is requested but its completion is never awaited before the operation continues.
fn detector_sync_not_awaited() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    let spare = f.alloc_table();
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.tlbi_va(0);
    f.sync_without_waiting();

    // The entry is still cached, a free is reported, and the operation is not quiescent.
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("sync not awaited: translate", "Stale PWC/IOTLB hit"));
    f.free(spare);
    detector_check!(f.expect_hazard("sync not awaited: free", "sync is still in progress"));
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("sync not awaited: quiescence", "not synced to completion"));

    // Polling the status register to idle completes it.
    while f.hw.read_cb_32(FIXTURE_CB, 0x7f4) != 0 {}
    detector_check!(f.hw.verify_quiescent());
    true
}

/// The driver passes the wrong level for the table it is writing. The model derives the level
/// from how the table is linked and reports the disagreement.
fn detector_wrong_level_claimed() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 5, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 2);
    detector_check!(f.expect_hazard("wrong level", "claims level 2"));
    f.write(t[3], 5, 0, 3);
    f.clean(t[3]);
    f.tlbi_va(0x5000);
    f.sync();
    detector_check!(f.hw.verify_quiescent());
    true
}

/// The stream's privilege override decides which permission rules apply. An execute-only mapping
/// (`AP[2:1] = 0b10`) is unreadable by an unprivileged access but readable by a privileged one.
fn detector_privilege_override_is_modelled() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let t = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];
    f.write(t[3], 0, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_EXECUTE), 3);
    f.clean(t[3]);
    for level in (0..3usize).rev() {
        f.write(t[level], 0, make_table_entry(t[level + 1]), level as u32);
        f.clean(t[level]);
    }
    f.enable_context(t[0]);

    // Forced unprivileged (what the driver programs): read is denied, execute is allowed.
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::PermissionFault);
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_EXECUTE).is_ok());
    // Left "as presented": the device may be privileged, so the read is not reliably denied.
    f.route_stream(0);
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    // Forced privileged: read is allowed.
    f.route_stream(3);
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    detector_check!(f.expect_no_hazard("privilege override"));
    true
}

/// A stream is routed to a context bank whose `CBAR.TYPE` is not a stage 1 type.
fn detector_context_not_stage1() -> bool {
    let Some((mut f, _t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    f.hw.write_gr1_32(4 * (FIXTURE_CB as u64), 0); // CBAR.TYPE = stage 2 context
    detector_check!(!f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    detector_check!(f.expect_hazard("stage 2 context", "not a stage 1 context"));
    true
}

/// A context is translating with `EPD1 == 0`, with hardware table updates enabled, or with table
/// descriptors that carry hierarchical attributes.
fn detector_unsupported_context_config() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.hw.verify_quiescent());

    f.hw.write_cb_32(FIXTURE_CB, 0x030, 16); // TCR: T0SZ = 16, EPD1 = 0
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("EPD1 clear", "EPD1 == 0"));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16);

    f.hw.write_cb_32(FIXTURE_CB, 0x010, (1 << 10) | FIXTURE_TCR2); // TCR2.HA
    f.hw.clear_hazard();
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("HA set", "hardware translation table updates enabled"));
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2);
    f.hw.clear_hazard();

    // A sign extension position other than "as the upstream bus has it": bit 31, then bit 47.
    for sep in [0b000u32, 0b101] {
        f.hw.write_cb_32(FIXTURE_CB, 0x010, (FIXTURE_TCR2 & !(0b111 << 15)) | (sep << 15));
        detector_check!(f.expect_hazard("SEP names a bit", "TCR2.SEP is not 0b111"));
        f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2);
        f.hw.clear_hazard();
    }

    // A `CBAR` whose stage 2 attributes are not the weakest: the memory type (zero, as an
    // unwritten field is, makes everything Device memory), then the shareability.
    for (what, cbar) in [
        ("CBAR.MemAttr left at zero", FIXTURE_CBAR & !(0b1111 << 12)),
        ("CBAR.MemAttr write-through", (FIXTURE_CBAR & !(0b1111 << 12)) | (0b1010 << 12)),
        ("CBAR.BPSHCFG outer shareable", (FIXTURE_CBAR & !(0b11 << 8)) | (0b01 << 8)),
    ] {
        f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | (1 << 7) | 16);
        f.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), cbar);
        detector_check!(f.expect_hazard(what, "strengthens the memory type or shareability"));
        f.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), FIXTURE_CBAR);
        f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16);
        f.hw.clear_hazard();
    }
    // What leaves the SMMU, by section 2.4: through a translating bank the table's type, here
    // write-back, whatever the device presented; made Device by a `CBAR.MemAttr` of zero.
    detector_check!(f.hw.downstream_memattr(FIXTURE_SID, 0b0001) == Some(0b1111));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | (1 << 7) | 16);
    f.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), FIXTURE_CBAR & !(0b1111 << 12));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16);
    detector_check!(f.hw.downstream_memattr(FIXTURE_SID, 0b1111) == Some(0b0000));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | (1 << 7) | 16);
    f.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), FIXTURE_CBAR);
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16);
    f.hw.clear_hazard();

    // A bank which a stream is being translated through has its configuration rewritten: the
    // registers which say what kind of bank it is, and its table base. Once its walk has been
    // stopped by one write to `TCR`, the same writes are in order.
    for (what, in_gr1, offset) in
        [("CBA2R", true, 0x800u64), ("CBAR", true, 0x000), ("TTBR0", false, 0x020)]
    {
        for stopped in [false, true] {
            if stopped {
                f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | (1 << 7) | 16);
                if !in_gr1 {
                    // Writing TTBR0 after `TCR.EPD0` 0->1 without an intervening `TLBSYNC` must
                    // trip the section 5.1 `epd_sync_pending` hazard.
                    let val = f.hw.read_cb_ttbr0(FIXTURE_CB);
                    f.hw.write_cb_64(FIXTURE_CB, offset, val);
                    detector_check!(f.expect_hazard(
                        "TTBR0 after EPD0=1 without TLBSYNC",
                        "without an intervening TLBSYNC",
                    ));
                    f.hw.clear_hazard();
                    f.tlbi_asid();
                    f.sync();
                }
            }
            f.hw.clear_hazard();
            if in_gr1 {
                let at = offset + 4 * u64::from(FIXTURE_CB);
                let val = f.hw.read_gr1_32(at);
                f.hw.write_gr1_32(at, val);
            } else {
                let val = f.hw.read_cb_ttbr0(FIXTURE_CB);
                f.hw.write_cb_64(FIXTURE_CB, offset, val);
            }
            if stopped {
                detector_check!(f.expect_no_hazard(what));
                f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | 16);
            } else {
                detector_check!(f.expect_hazard(what, "written while the bank is translating"));
            }
            f.hw.clear_hazard();
        }
    }

    let l1 = f.alloc_table();
    f.write(t[0], 1, make_table_entry(l1) | (1 << 61), 0);
    detector_check!(f.expect_hazard("APTable set", "hierarchical attribute"));
    f.write(t[0], 1, 0, 0);
    f.clean(t[0]);
    f.tlbi_asid();
    f.sync();
    f.hw.clear_hazard();
    true
}

/// With output address size enforcement switched on, a page whose output address does not fit
/// the configured size is an address size fault.
fn detector_output_address_size() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    f.hw.reset_with_config(SimHardwareConfig {
        enforce_tcr2_fields: true,
        ..SimHardwareConfig::default()
    });
    let t = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];
    f.write(t[3], 0, make_page_entry(0x1_0000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.clean(t[3]);
    for level in (0..3usize).rev() {
        f.write(t[level], 0, make_table_entry(t[level + 1]), level as u32);
        f.clean(t[level]);
    }
    f.enable_context(t[0]);
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2 & !0x7); // TCR2.PASize = 32 bits
    detector_check!(
        f.translate(0x40, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::AddressSizeFault
    );
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2); // TCR2.PASize = 48 bits
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    true
}

/// `TCR.A1` selects the ASID from `TTBR1`. A driver which leaves it set while giving every
/// context the same `TTBR1` ASID makes all contexts share one ASID, and its invalidations (which
/// name the `TTBR0` ASID) remove nothing.
fn detector_asid_selected_from_ttbr1() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    // Move the context onto the TTBR1 ASID. Nothing was invalidated, so the entries loaded
    // under the old ASID are now stale.
    f.hw.write_cb_64(FIXTURE_CB, 0x028, 0xffffu64 << 48); // TTBR1: ASID 0xffff
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (1 << 23) | (1 << 22) | 16); // TCR: EPD1, A1, T0SZ
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("ASID changed under live entries", "Stale cached descriptor"));

    // An unmap which invalidates by the TTBR0 ASID does not reach the entry tagged 0xffff.
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.tlbi_va(0);
    f.sync();
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("TLBI names the wrong ASID", "Stale PWC/IOTLB hit"));
    true
}

/// With `TCR2` enforcement on and `TCR2.AS == 0`, ASIDs are 8 bits wide: an invalidation which
/// names a 16-bit ASID is malformed.
fn detector_asid_width() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    f.hw.reset_with_config(SimHardwareConfig {
        enforce_tcr2_fields: true,
        ..SimHardwareConfig::default()
    });
    let root = f.alloc_table();
    f.enable_context(root);
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2 & !(1 << 4)); // TCR2.AS = 0
    f.tlbi_asid();
    f.sync();
    detector_check!(
        f.expect_hazard("16-bit ASID with AS == 0", "upper 8 bits must be written as 0")
    );
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2); // TCR2.AS = 1
    // (This fixture pokes `TCR2` of a bank which is in use, which is reported in its own
    // right. That is not what is being looked at here.)
    f.hw.clear_hazard();
    f.tlbi_asid();
    f.sync();
    detector_check!(f.expect_no_hazard("16-bit ASID with AS == 1"));
    true
}

/// Routing states which exist only between two register writes, or which let a stream bypass
/// translation in enforced mode.
fn detector_transient_misrouting() -> bool {
    let Some((mut f, _t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.expect_no_hazard("correct routing"));

    // A second match register is made valid while its S2CR still holds a bypass type.
    f.hw.write_gr0_32(0xc04, 1 << 16); // S2CR1: TYPE = bypass (stale)
    f.hw.write_gr0_32(0x804, (1 << 31) | 0x20); // SMR1: valid, stream 0x20
    detector_check!(f.expect_hazard("SMR valid before S2CR", "bypass-type S2CR"));
    f.hw.write_gr0_32(0x804, 0);
    f.hw.clear_hazard();

    // Two valid match registers match the same stream.
    f.hw.write_gr0_32(0xc04, (2 << 24) | FIXTURE_CB);
    f.hw.write_gr0_32(0x804, (1 << 31) | (FIXTURE_SID as u32));
    detector_check!(f.expect_hazard("overlapping SMRs", "match a common stream ID"));
    f.hw.write_gr0_32(0x804, 0);
    f.hw.clear_hazard();

    // The context's MMU is switched off while a stream is still routed to it.
    f.hw.write_cb_32(FIXTURE_CB, 0x000, 0);
    detector_check!(f.expect_hazard("SCTLR.M cleared under a live stream", "SCTLR.M is 0"));
    f.hw.write_cb_32(FIXTURE_CB, 0x000, 1);
    f.hw.clear_hazard();

    // Unmatched streams are allowed to bypass.
    f.hw.write_gr0_32(0x000, 0);
    detector_check!(f.expect_hazard("USFCFG clear", "USFCFG == 0"));
    f.hw.write_gr0_32(0x000, 1 << 10);
    f.hw.clear_hazard();
    true
}

/// The driver writes a register the model does not implement, or writes half of a 64-bit
/// register.
fn detector_unmodelled_register_access() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.hw.write_cb_32(FIXTURE_CB, 0x008, 1); // RESUME: not modelled
    detector_check!(
        f.expect_hazard("unmodelled context bank write", "unmodelled context bank register")
    );
    f.hw.write_cb_32(FIXTURE_CB, 0x020, t[0] as u32); // low half of TTBR0
    detector_check!(f.expect_hazard("half of TTBR0", "32-bit write to 64-bit"));
    let _ = f.hw.read_cb_32(FIXTURE_CB, 0x020); // 32-bit read of 64-bit VA64 TTBR0
    detector_check!(f.expect_hazard("32-bit read of 64-bit TTBR0", "unmodelled context bank"));
    // Short-descriptor bank (`CBA2R.VA64 == 0 && TCR.EAE == 0`): 32-bit TTBR0 read is valid,
    // 64-bit TTBR0 read is unmodelled.
    f.hw.write_gr1_32(0x000 + 4 * 3, 1 << 16); // CBAR3: S1TS2Bypass
    f.hw.write_gr1_32(0x800 + 4 * 3, 0); // CBA2R3: VA64 == 0
    f.hw.write_cb_32(3, 0x030, 0); // TCR3: EAE == 0
    let _ = f.hw.read_cb_32(3, 0x020);
    detector_check!(f.expect_no_hazard("32-bit read of short-descriptor TTBR0"));
    let _ = f.hw.read_cb_64(3, 0x020);
    detector_check!(f.expect_hazard("64-bit read of 32-bit TTBR0", "unmodelled context bank"));
    f.hw.write_gr0_32(0x064, 0); // TLBIVMID: not modelled
    detector_check!(f.expect_hazard("unmodelled GR0 write", "unmodelled GR0 register"));
    f.hw.write_gr0_32(0x800 + 4 * 100, 1 << 31); // SMR100, beyond NUMSMRG
    detector_check!(f.expect_hazard("SMR beyond NUMSMRG", "beyond NUMSMRG"));
    let _ = f.hw.read_gr0_32(0x800 + 4 * 100); // SMR100 read beyond NUMSMRG
    detector_check!(f.expect_hazard("SMR read beyond NUMSMRG", "beyond NUMSMRG"));
    let _ = f.hw.read_gr0_32(0xc00 + 4 * 100); // S2CR100 read beyond NUMSMRG
    detector_check!(f.expect_hazard("S2CR read beyond NUMSMRG", "beyond NUMSMRG"));
    let _ = f.hw.read_gr1_32(0x200); // CBAR128, beyond NUMCB and MAX_SIM_CONTEXT_BANKS
    detector_check!(f.expect_hazard("GR1 read beyond NUMCB", "unmodelled GR1 register"));
    f.hw.write_gr1_32(0x200, 0);
    detector_check!(f.expect_hazard("GR1 write beyond NUMCB", "unmodelled GR1 register"));
    // CBAR.TYPE == 2 (Stage 1 with Stage 2 fault) must not latch CB_FSR on a translation fault.
    f.hw.write_gr1_32(4 * u64::from(FIXTURE_CB), (FIXTURE_CBAR & !(0x3 << 16)) | (2 << 16));
    f.hw.clear_hazard();
    let _ = f
        .hw
        .with_state_mut(|s| s.device_access_latch_only(FIXTURE_SID, 0x2000, IOMMU_FLAG_PERM_READ));
    detector_check!(f.hw.with_state(|s| s.cbs[FIXTURE_CB as usize].fsr) == 0);
    true
}

/// A table is unlinked after a "last level only" invalidation. That discards the leaf entry but
/// not the walk-cache entry which points at the table, so freeing the table is premature.
fn detector_leaf_only_invalidation_keeps_walk_cache() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.write(t[2], 0, 0, 2);
    f.clean(t[2]);
    f.tlbi_va_leaf(0);
    f.sync();
    // The walk still goes through the cached level 2 descriptor.
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("leaf-only invalidation: translate", "Stale PWC/IOTLB hit"));
    f.free(t[3]);
    detector_check!(
        f.expect_hazard("leaf-only invalidation then table free", "Premature page-table free")
    );
    true
}

/// The root table of a translating context is returned to the PMM.
fn detector_free_of_active_root() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let root = f.alloc_table();
    f.enable_context(root);
    f.free(root);
    detector_check!(f.expect_hazard("active root freed", "installed as TTBR0"));
    true
}

/// A stream is routed to a context bank which still has a posted, unsynced invalidation.
fn detector_stream_enabled_with_unsynced_tlbi() -> bool {
    let Some((mut f, _t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.tlbi_asid();
    f.hw.write_gr0_32(0xc04, (2 << 24) | FIXTURE_CB); // S2CR1: translation, same context
    f.hw.write_gr0_32(0x804, (1 << 31) | 0x20); // SMR1: valid, stream 0x20
    detector_check!(f.expect_hazard("SMR valid with unsynced TLBI", "unsynchronized TLBI"));
    f.hw.write_gr0_32(0x804, 0);
    f.sync();
    true
}

/// Descriptors the driver must never write: a hardware-writable leaf (`DBM`), a global leaf
/// (`nG == 0`), a non-Inner-Shareable leaf (`SH != 0b11`), a non-zero invalid descriptor, a block
/// at an intermediate level, and a level 3 descriptor without the page bit.
fn detector_malformed_descriptors() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 1, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ) | (1 << 51), 3);
    detector_check!(f.expect_hazard("DBM set", "DBM=1"));
    f.write(t[3], 1, 0, 3);
    f.hw.clear_hazard();

    f.write(t[3], 1, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ) & !(1 << 11), 3);
    detector_check!(f.expect_hazard("global leaf", "nG=0"));
    f.write(t[3], 1, 0, 3);
    f.hw.clear_hazard();

    f.write(t[3], 1, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ) & !(0b11 << 8), 3);
    detector_check!(f.expect_hazard("non-shareable leaf", "SH != 0b11"));
    f.write(t[3], 1, 0, 3);
    f.hw.clear_hazard();

    f.write(t[3], 1, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ) & !(1 << 8), 3);
    detector_check!(f.expect_hazard("outer-shareable leaf", "SH != 0b11"));
    f.write(t[3], 1, 0, 3);
    f.hw.clear_hazard();

    f.write(t[3], 2, 0x9000_0000, 3);
    detector_check!(f.expect_hazard("non-zero invalid", "non-zero invalid descriptor"));
    f.write(t[3], 2, 0, 3);

    f.write(t[1], 1, 0x4000_0000 | (1 << 10) | 1, 1); // valid, bit 1 clear: a block
    detector_check!(f.expect_hazard("block descriptor", "non-table descriptor"));
    f.write(t[1], 1, 0, 1);
    f.hw.clear_hazard();

    f.write(t[3], 3, 0x9000_0000 | (1 << 10) | 1, 3); // valid, bit 1 clear at level 3
    detector_check!(f.expect_hazard("level 3 without page bit", "missing PAGE_ENTRY_BIT"));
    f.write(t[3], 3, 0, 3);
    f.clean(t[1]);
    f.clean(t[3]);
    f.tlbi_asid();
    f.sync();
    f.hw.clear_hazard();

    // MMU-500 Stage-1 translating bank with `ACTLR.CPRE != 0` reports a hazard.
    f.hw.with_state_mut(|s| {
        s.cfg.mmu500 = true;
        s.cbs[FIXTURE_CB as usize].actlr = 0x3;
    });
    let _ = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(f.expect_hazard("MMU-500 CPRE left set", "ACTLR.CPRE != 0"));
    f.hw.with_state_mut(|s| {
        s.cbs[FIXTURE_CB as usize].actlr = 0x1;
    });
    let _ = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(f.expect_no_hazard("MMU-500 CPRE cleared"));
    f.hw.with_state_mut(|s| {
        s.cfg.mmu500 = false;
        s.cbs[FIXTURE_CB as usize].actlr = 0;
    });
    true
}

/// A register access to the first unimplemented context bank inside the aperture and past
/// `mmio_size()`.
fn detector_out_of_range_mmio() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let unimpl_cb = 4096 * (16 + u64::from(DEFAULT_SIM_NUM_CB));
    f.hw.write32(unimpl_cb, 1);
    detector_check!(
        f.expect_hazard("write to first unimplemented context bank", "out-of-range MMIO")
    );
    let _ = f.hw.read32(unimpl_cb);
    detector_check!(
        f.expect_hazard("read from first unimplemented context bank", "out-of-range MMIO")
    );

    let past_aperture = f.hw.mmio_size();
    f.hw.write32(past_aperture, 1);
    detector_check!(f.expect_hazard("write past mmio_size()", "out-of-range MMIO"));
    let _ = f.hw.read32(past_aperture);
    detector_check!(f.expect_hazard("read past mmio_size()", "out-of-range MMIO"));
    true
}

/// A register access while the model has no power, and the two things which must be done
/// before client transactions are enabled after a reset: every stream match register written,
/// and every TLB entry invalidated.
fn detector_power_and_reset_state() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    detector_check!(f.expect_no_hazard("powered"));
    f.hw.power_off();
    detector_check!(!f.hw.note_access(0x0, false));
    detector_check!(f.expect_hazard("read without power", "was read while the SMMU had no power"));
    detector_check!(!f.hw.note_access(0x0, true));
    detector_check!(
        f.expect_hazard("write without power", "was written while the SMMU had no power")
    );
    detector_check!(f.hw.off_access_count() == 2);

    // Reset state: everything bypasses, and what is not reset is not zero.
    f.hw.power_on();
    detector_check!(f.hw.note_access(0x0, false));
    detector_check!((f.hw.read_gr0_32(0x000) & 0x1) != 0);
    detector_check!(f.hw.translate_dma(FIXTURE_SID, 0x1000, IOMMU_FLAG_PERM_READ).is_ok());
    detector_check!((f.hw.read_gr0_32(0x800) & (1 << 31)) != 0);
    detector_check!(f.hw.read_cb_32(FIXTURE_CB, 0x000) != 0);
    detector_check!(f.expect_no_hazard("reset state, before anything is done to it"));

    // Client transactions enabled straight away.
    f.hw.write_gr0_32(0x000, 1 << 10);
    detector_check!(f.hw.hazards_contain("before every TLB entry was invalidated"));
    detector_check!(
        f.expect_hazard("CLIENTPD cleared first", "still holds its UNKNOWN reset value")
    );

    // The stream match registers made harmless, but not the TLB.
    f.hw.power_off();
    f.hw.power_on();
    for i in 0..DEFAULT_SIM_NUM_SMRG as u64 {
        f.hw.write_gr0_32(0x800 + 4 * i, 0);
        f.hw.write_gr0_32(0xc00 + 4 * i, 2 << 16);
    }
    f.hw.write_gr0_32(0x000, 1 << 10);
    detector_check!(!f.hw.hazards_contain("UNKNOWN reset value"));
    detector_check!(
        f.expect_hazard("TLB not invalidated", "before every TLB entry was invalidated")
    );

    // Both, in the right order: clean, and nothing gets through.
    f.hw.power_off();
    f.hw.power_on();
    for i in 0..DEFAULT_SIM_NUM_SMRG as u64 {
        f.hw.write_gr0_32(0x800 + 4 * i, 0);
        f.hw.write_gr0_32(0xc00 + 4 * i, 2 << 16);
    }
    // The context banks came up enabled, with translation table bases which point nowhere.
    for cb in 0..DEFAULT_SIM_NUM_CB {
        f.hw.write_cb_32(cb, 0x000, 0);
    }
    f.hw.write_gr0_32(0x068, 0);
    f.global_sync();
    f.hw.write_gr0_32(0x000, 1 << 10);
    detector_check!(f.expect_no_hazard("made safe in the right order"));
    detector_check!(!f.hw.translate_dma(FIXTURE_SID, 0x1000, IOMMU_FLAG_PERM_READ).is_ok());

    // A stream matched again after translation stopped, with the TLB left as it was.
    f.hw.stop_translating();
    f.hw.write_gr0_32(0x800, (1 << 31) | u32::from(FIXTURE_SID));
    detector_check!(
        f.expect_hazard("SMR valid with a stale TLB", "while the TLB holds unknown contents")
    );
    f.hw.write_gr0_32(0x800, 0);

    // `TLBGSYNC` before `TLBIALLNSNH`: polling that sync to completion must NOT satisfy the
    // required flush for `TLBIALLNSNH` posted after `TLBGSYNC`.
    f.hw.write_gr0_32(0x070, 0); // TLBGSYNC (no TLBIALLNSNH posted yet)
    f.hw.write_gr0_32(0x068, 0); // TLBIALLNSNH posted after TLBGSYNC
    while f.hw.read_gr0_32(0x074) != 0 {} // poll first TLBGSYNC to completion
    f.hw.write_gr0_32(0x800, (1 << 31) | u32::from(FIXTURE_SID));
    detector_check!(f.expect_hazard(
        "TLBGSYNC before TLBIALLNSNH does not clear tlb_unknown",
        "while the TLB holds unknown contents"
    ));
    f.hw.write_gr0_32(0x800, 0);

    // Now sync the posted `TLBIALLNSNH`: clears `tlb_unknown`.
    f.global_sync();
    f.hw.clear_hazard();
    true
}

/// A fault handler which increments the `AtomicU32` pointed to by `cookie` and does nothing about
/// the fault.
extern "C" fn counting_irq_handler(cookie: *mut c_void) {
    // SAFETY: `detector_interrupt_delivery` registers a live local `AtomicU32` and unregisters
    // the handler via an RAII guard before returning.
    unsafe { &*cookie.cast::<core::sync::atomic::AtomicU32>() }
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// A context fault is delivered only when `SCTLR.CFIE` is set and the vector is unmasked, it is
/// delivered later if it was recorded while disabled, and a handler which leaves it asserted is
/// reported.
fn detector_interrupt_delivery() -> bool {
    use core::sync::atomic::{AtomicU32, Ordering};
    struct IrqGuard(u32);
    impl Drop for IrqGuard {
        fn drop(&mut self) {
            let _ = SmmuEnv::mask_interrupt(self.0);
            let _ = SmmuEnv::unregister_int_handler(self.0);
        }
    }

    let Some((mut f, _t)) = fixture_with_one_mapping() else {
        return false;
    };
    let vector = f.hw.base_context_irq_num() + FIXTURE_CB;
    let irq_count = AtomicU32::new(0);
    f.hw.activate();
    // SAFETY: `irq_count` outlives `_irq_guard`, which masks and unregisters `vector` on drop.
    detector_check!(
        unsafe {
            SmmuEnv::register_int_handler(
                vector,
                (&raw const irq_count).cast_mut().cast::<c_void>(),
                counting_irq_handler,
            )
        }
        .is_ok()
    );
    let _irq_guard = IrqGuard(vector);

    // A translation fault with the interrupt disabled and masked: recorded, not delivered.
    let (res, serviced) = f.hw.device_access(FIXTURE_SID, 0x10_0000, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!(serviced.contexts == 0);
    detector_check!(f.hw.read_cb_fsr(FIXTURE_CB) == (1 << 1));
    detector_check!(irq_count.load(Ordering::Relaxed) == 0);

    // Enabled but still masked: not delivered.
    f.hw.write_cb_32(FIXTURE_CB, 0x000, (1 << 6) | 1);
    detector_check!(f.hw.service_pending_interrupts().contexts == 0);

    // Unmasked: the fault recorded earlier is delivered now. The handler does not clear it, so
    // it would fire again at once.
    detector_check!(SmmuEnv::unmask_interrupt(vector).is_ok());
    detector_check!(f.hw.service_pending_interrupts().contexts == (1 << FIXTURE_CB));
    detector_check!(irq_count.load(Ordering::Relaxed) == 1);
    detector_check!(f.expect_hazard("handler left the fault asserted", "still asserted"));

    // A second fault while one is recorded sets MULTI and keeps the first syndrome.
    let _ = f.hw.device_access(FIXTURE_SID, 0x20_0000, IOMMU_FLAG_PERM_READ);
    detector_check!(f.hw.read_cb_fsr(FIXTURE_CB) == ((1 << 31) | (1 << 1)));
    f.hw.clear_hazard();

    // Clearing the status (write one to clear) deasserts it.
    f.hw.write_cb_32(FIXTURE_CB, 0x058, u32::MAX);
    detector_check!(f.hw.service_pending_interrupts().contexts == 0);
    detector_check!(SmmuEnv::mask_interrupt(vector).is_ok());
    detector_check!(f.expect_no_hazard("status cleared"));
    true
}

/// The abstract specification and the hardware model disagree about a mapping, and the
/// specification is told about a mapping which overlaps a live one.
fn harness_detects_spec_mismatch() -> bool {
    let mut h = match RustSmmuV2Harness::new_default() {
        Ok(h) => h,
        Err(status) => {
            debug::dprintf!(INFO, "DETECTOR SELF-TEST FAILURE: new_default failed: {:?}\n", status);
            return false;
        }
    };
    h.reset_default("enforced");
    detector_check!(h.create_smmu().is_ok());
    let bti = match h.create_bti(0x0031) {
        Ok(bti) => bti,
        Err(status) => {
            debug::dprintf!(INFO, "DETECTOR SELF-TEST FAILURE: create_bti failed: {:?}\n", status);
            return false;
        }
    };
    let pmt = match h.bti_map_contiguous(
        bti,
        0xa000_0000,
        4,
        0,
        4 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        true,
    ) {
        Ok(pmt) => pmt,
        Err(status) => {
            debug::dprintf!(
                INFO,
                "DETECTOR SELF-TEST FAILURE: bti_map_contiguous failed: {:?}\n",
                status
            );
            return false;
        }
    };
    detector_check!(h.verify_invariants());
    let iova = h.spec().pmt(pmt.0).iova_base;

    // Tell the specification the mapping targets different memory than the driver mapped.
    h.spec_mut().on_pmt_mapped_contiguous(
        pmt.0,
        bti.0,
        iova,
        0xb000_0000,
        4 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
    );
    detector_check!(!h.verify_invariants());
    h.spec_mut().on_pmt_mapped_contiguous(
        pmt.0,
        bti.0,
        iova,
        0xa000_0000,
        4 * PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
    );
    detector_check!(h.verify_invariants());

    // Tell the specification the driver handed out a range overlapping the live mapping.
    h.spec_mut().on_pmt_mapped_contiguous(
        pmt.0 + 1,
        bti.0,
        iova + PAGE_SIZE,
        0xc000_0000,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
    );
    detector_check!(h.spec().violated());
    detector_check!(!h.verify_invariants());

    h.pmt_unpin_and_drop(pmt);
    h.drop_bti(bti);
    h.destroy_smmu();
    true
}

/// A table is zero-filled in bulk rather than descriptor by descriptor. The model sees one clear
/// for each descriptor which was not already zero.
fn detector_bulk_zero_is_observed() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    f.write(t[3], 7, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.write(t[3], 9, make_page_entry(0xa000_0000, IOMMU_FLAG_PERM_READ), 3);
    let before = f.hw.descriptor_write_count();
    // SAFETY: `t[3]` is a table page owned by the fixture.
    unsafe {
        zero_table_page(SmmuEnv::paddr_to_physmap(t[3]));
    }
    // Three descriptors were valid: index 0 (from the fixture), 7 and 9.
    detector_check!(f.hw.descriptor_write_count() == before + 3);
    detector_check!(f.expect_no_hazard("bulk zero"));
    f.clean(t[3]);
    f.tlbi_asid();
    f.sync();
    detector_check!(f.hw.verify_quiescent());
    true
}

/// `TLBIALLH` (`0x06c`) flushes Hyp entries only and leaves Non-secure non-Hyp stage-1 entries
/// cached, `STLBIALL` (`0x060`) is rejected as Secure-only, and `TLBIALLNSNH` (`0x068`) flushes
/// the Non-secure non-Hyp TLB cleanly.
fn detector_tlbiallh_and_stlbiall_do_not_flush_nsnh() -> bool {
    let Some((mut f, t)) = fixture_with_one_mapping() else {
        return false;
    };
    detector_check!(f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());

    // Clear the leaf in PoC DRAM, then write `TLBIALLH` + `sTLBGSYNC`: the NSNH leaf stays cached.
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.hw.write_gr0_32(0x06c, 0);
    f.global_sync();
    let res = f.translate(0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(f.expect_hazard("TLBIALLH leaves NSNH leaf cached", "Stale PWC/IOTLB hit"));

    // Writing `STLBIALL` from Non-secure software is unmodelled/Secure-only.
    f.hw.write_gr0_32(0x060, 0);
    detector_check!(f.expect_hazard("STLBIALL is Secure-only", "STLBIALL"));

    // `TLBIALLNSNH` + `sTLBGSYNC` flushes the stale NSNH leaf cleanly.
    f.hw.write_gr0_32(0x068, 0);
    f.global_sync();
    detector_check!(!f.translate(0x40, IOMMU_FLAG_PERM_READ).is_ok());
    detector_check!(f.hw.verify_quiescent());
    detector_check!(f.expect_no_hazard("TLBIALLNSNH flushed NSNH leaf"));
    true
}

/// Early stage-1 faults (`T0SZ` range or `EPD0 == 1`) latch `CBn_FSYNR0.PLVL == 0` even after a
/// prior level-3 walk populated `last_walk_level`.
fn detector_early_fault_plvl_is_zero() -> bool {
    let Some((mut f, _t)) = fixture_with_one_mapping() else {
        return false;
    };
    // First fault at level 3 (L0..L2 valid, L3[1] invalid) so `last_walk_level` reaches 3.
    let (res, _) = f.hw.device_access(FIXTURE_SID, 0x1040, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!((f.hw.read_cb_32(FIXTURE_CB, 0x068) & 0x3) == 3);
    f.hw.write_cb_32(FIXTURE_CB, 0x058, u32::MAX);

    // Out-of-range IOVA faults at level 0 before walking any table.
    let (res, _) = f.hw.device_access(FIXTURE_SID, 1u64 << 48, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!((f.hw.read_cb_32(FIXTURE_CB, 0x068) & 0x3) == 0);
    f.hw.write_cb_32(FIXTURE_CB, 0x058, u32::MAX);

    // Re-seed `last_walk_level = 3`, then set `TCR.EPD0 = 1`. Before a TLB invalidation, the
    // previously cached leaf at `0x40` still hits as `StaleTlbHit`; after `TLBIASID` + `TLBSYNC`,
    // `EPD0 = 1` faults with `TranslationFault` and `PLVL == 0`.
    let _ = f.hw.device_access(FIXTURE_SID, 0x1040, IOMMU_FLAG_PERM_READ);
    detector_check!((f.hw.read_cb_32(FIXTURE_CB, 0x068) & 0x3) == 3);
    f.hw.write_cb_32(FIXTURE_CB, 0x058, u32::MAX);
    f.hw.write_cb_32(FIXTURE_CB, 0x030, FIXTURE_TCR | (1 << 7));
    f.hw.clear_hazard();
    let (res, _) = f.hw.device_access(FIXTURE_SID, 0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::StaleTlbHit);
    detector_check!(
        f.expect_hazard("EPD0=1 with stale cached leaf", "Stale IOTLB hit with EPD0=1")
    );
    f.tlbi_asid();
    f.sync();
    let (res, _) = f.hw.device_access(FIXTURE_SID, 0x40, IOMMU_FLAG_PERM_READ);
    detector_check!(res.fault == DmaFaultType::TranslationFault);
    detector_check!((f.hw.read_cb_32(FIXTURE_CB, 0x068) & 0x3) == 0);
    f.hw.write_cb_32(FIXTURE_CB, 0x058, u32::MAX);
    f.hw.write_cb_32(FIXTURE_CB, 0x030, FIXTURE_TCR);
    f.hw.clear_hazard();
    detector_check!(f.expect_no_hazard("early fault PLVL restored"));
    true
}

/// Valid 48-bit input range (`TCR.T0SZ == 16`) translates `(1 << 48) - 1`, unsupported `T0SZ`
/// values outside `16..=24` (`T0SZ == 0` and `T0SZ == 40`) report hazards, roots installed before
/// `SCTLR.M = 1` are tracked for descriptor writes, and an enabled AArch32 context bank
/// (`CBA2R.VA64 == 0`) is rejected at quiescence.
fn detector_t0sz_zero_max_iova_and_va32_quiescence() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let t = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];
    f.write(t[3], 511, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.clean(t[3]);
    for level in (0..3usize).rev() {
        f.write(t[level], 511, make_table_entry(t[level + 1]), level as u32);
        f.clean(t[level]);
    }
    f.hw.write_gr1_32(4 * FIXTURE_CB as u64, FIXTURE_CBAR);
    f.hw.write_gr1_32(0x800 + 4 * FIXTURE_CB as u64, 1);
    f.hw.write_cb_32(FIXTURE_CB, 0x010, FIXTURE_TCR2);
    f.hw.write_cb_32(FIXTURE_CB, 0x030, FIXTURE_TCR); // T0SZ = 16
    f.hw.write_cb_32(FIXTURE_CB, 0x038, 0xff);
    f.hw.write_cb_64(FIXTURE_CB, 0x020, ((FIXTURE_ASID as u64) << 48) | t[0]);
    f.hw.write_cb_32(FIXTURE_CB, 0x000, 1);
    f.hw.write_gr0_32(0x068, 0);
    f.global_sync();
    f.hw.write_gr0_32(0xc00, (2 << 24) | FIXTURE_CB);
    f.hw.write_gr0_32(0x800, (1 << 31) | (FIXTURE_SID as u32));
    f.hw.write_gr0_32(0x000, 1 << 10);

    let res = f.translate((1u64 << 48) - 1, IOMMU_FLAG_PERM_READ);
    detector_check!(res == DmaTranslationResult::ok(0x8000_0fff));
    detector_check!(
        f.translate(1u64 << 48, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::TranslationFault
    );
    detector_check!(f.expect_no_hazard("T0SZ == 16 max IOVA"));

    // Unsupported `T0SZ == 0` and `T0SZ == 40` outside `16..=24` are flagged by the walker and at
    // quiescence.
    f.hw.write_cb_32(FIXTURE_CB, 0x030, FIXTURE_TCR & !0x3f); // T0SZ = 0
    detector_check!(f.expect_hazard("T0SZ == 0 speculative walk", "unsupported T0SZ 0"));
    detector_check!(
        f.translate(0xfff, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::TranslationFault
    );
    detector_check!(f.expect_hazard("T0SZ == 0 translate", "unsupported T0SZ 0"));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, (FIXTURE_TCR & !0x3f) | 40); // T0SZ = 40
    f.hw.clear_hazard();
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("T0SZ == 40 quiescence", "unsupported T0SZ=40"));
    f.hw.write_cb_32(FIXTURE_CB, 0x030, FIXTURE_TCR);
    f.hw.clear_hazard();
    detector_check!(f.expect_no_hazard("T0SZ == 16 restored"));

    // Root table installed on a disabled context bank (`SCTLR.M == 0`) is already tracked for
    // descriptor hygiene checks before `SCTLR.M` is set.
    let disabled_cb = FIXTURE_CB + 1;
    let pre_root = f.alloc_table();
    f.hw.write_gr1_32(4 * disabled_cb as u64, FIXTURE_CBAR);
    f.hw.write_gr1_32(0x800 + 4 * disabled_cb as u64, 1);
    f.hw.write_cb_32(disabled_cb, 0x010, FIXTURE_TCR2);
    f.hw.write_cb_32(disabled_cb, 0x030, FIXTURE_TCR);
    f.hw.write_cb_64(disabled_cb, 0x020, (((FIXTURE_ASID + 1) as u64) << 48) | pre_root);
    f.write(pre_root, 0, 0x9000_0000, 0);
    detector_check!(f.expect_hazard("pre-enable root write tracked", "non-zero invalid"));
    f.write(pre_root, 0, 0, 0);
    f.clean(pre_root);
    // Enable `disabled_cb`, then stop it (`SCTLR.M = 0`) without zeroing `TTBR0` (as
    // `power_stop_bank` does), free `pre_root`, and reuse a newly allocated page as an L3 table:
    // re-syncing all banks via `sCR0` must not claim that stale disabled `TTBR0` as level 0.
    f.hw.write_cb_32(disabled_cb, 0x038, 0xff);
    f.hw.write_cb_32(disabled_cb, 0x000, 1);
    f.hw.write_cb_32(disabled_cb, 0x000, 0);
    f.hw.write_cb_32(disabled_cb, 0x610, (FIXTURE_ASID + 1) as u32);
    f.hw.write_cb_32(disabled_cb, 0x7f0, 0);
    while (f.hw.read_cb_32(disabled_cb, 0x7f4) & 1) != 0 {}
    f.free(pre_root);
    let reused_as_l3 = f.alloc_table();
    f.hw.write_gr0_32(0x000, 1 << 10);
    f.write(reused_as_l3, 0, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ), 3);
    detector_check!(f.expect_no_hazard("stopped bank stale TTBR0 not re-tracked"));
    f.write(reused_as_l3, 0, 0, 3);
    f.clean(reused_as_l3);
    f.free(reused_as_l3);
    f.hw.write_cb_64(disabled_cb, 0x020, 0);
    detector_check!(f.expect_no_hazard("pre-enable root cleaned up"));

    // Enabled bank with `CBA2R.VA64 == 0` and `EPD0 == 0` fails `verify_quiescent`.
    f.hw.write_gr1_32(0x800 + 4 * FIXTURE_CB as u64, 0);
    f.hw.clear_hazard();
    detector_check!(!f.hw.verify_quiescent());
    detector_check!(f.expect_hazard("VA32 enabled at quiescence", "VA64 == false"));
    f.hw.write_gr1_32(0x800 + 4 * FIXTURE_CB as u64, 1);
    f.hw.clear_hazard();
    true
}

/// Hardware without stage-1 translation (`IDR0.S1TS == 0`) is refused with `NOT_SUPPORTED` in
/// `enforced` and `passthru` modes (both powered at boot and off at boot) without writing to
/// hardware, and accepted in `disabled` mode; `num_cb = 32` expands the SMMUv2 aperture to
/// `NUMPAGENDXB == 4` (32 pages per half).
fn harness_s1p_disabled_refused_and_large_num_cb() -> bool {
    let Ok(mut h) = RustSmmuV2Harness::new_default() else {
        return false;
    };
    for powered_at_boot in [true, false] {
        let no_s1 =
            SimHardwareConfig { s1p: false, powered_at_boot, ..SimHardwareConfig::default() };
        for mode in ["enforced", "passthru"] {
            h.reset_with_config(mode, no_s1);
            let cr0_before = if powered_at_boot { Some(h.read_gr0_cr0()) } else { None };
            detector_check!(h.create_smmu() == Err(Status::NOT_SUPPORTED));
            if let Some(cr0) = cr0_before {
                detector_check!(h.read_gr0_cr0() == cr0);
            }
            detector_check!(!h.has_hazard());
            detector_check!(h.pmm_allocated_page_count() == 0);
        }
        h.reset_with_config("disabled", no_s1);
        detector_check!(h.create_smmu().is_ok());
        detector_check!(!h.has_hazard());
        h.destroy_smmu();
    }

    // `num_cb = 32` requires 32 pages (`NUMPAGENDXB = 4`), placing context banks 16..31 in the
    // expanded second half of the MMIO frame.
    h.reset_with_config(
        "enforced",
        SimHardwareConfig { num_cb: 32, num_smrg: 32, ..SimHardwareConfig::default() },
    );
    detector_check!(((h.hw().read_gr0_32(0x024) >> 28) & 0x7) == 4);
    detector_check!(h.hw().mmio_size() == 32 * 2 * 4096);
    detector_check!(h.create_smmu().is_ok());
    let Some(smmu) = h.smmu.clone() else {
        return false;
    };
    h.hw().activate();
    let mut raw_btis: [Option<RefPtr<SmmuV2Bti>>; 20] = [const { None }; 20];
    let mut create_ok = true;
    for (i, slot) in raw_btis.iter_mut().enumerate() {
        let Ok(bti) = smmu.create_bti(0x0010 + i as u64) else {
            create_ok = false;
            break;
        };
        *slot = Some(bti);
    }
    let used_upper_bank = create_ok
        && (0..20u16)
            .any(|i| h.hw().find_context_bank_for_stream_id(0x0010 + i).is_some_and(|cb| cb >= 16));
    for slot in &mut raw_btis {
        if let Some(bti) = slot.take() {
            bti.on_dispatcher_zero_handles();
            drop(bti);
        }
    }
    h.hw().deactivate();
    if !create_ok {
        drop(smmu);
        h.destroy_smmu();
        return false;
    }
    detector_check!(used_upper_bank);
    detector_check!(!h.has_hazard());
    detector_check!(h.verify_invariants());
    drop(smmu);
    h.destroy_smmu();
    true
}

fn check_orphaned_passthru_quarantine_and_slot_reuse<S: SmmuUnderTest>(sut: &mut S) -> bool {
    let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    sut.reset_default("passthru");
    detector_check!(sut.create_smmu().is_ok());

    // Leak a PMT, then close the BTI so it remains permanently orphaned and faulted in Passthru
    // mode. Its specification slot must stay reserved, and DMA on its stream must report
    // `TranslationFault` rather than `UnmappedStream`.
    let Ok(bti0) = sut.create_bti(0x0041) else {
        return false;
    };
    let Ok(pmt0) = sut.bti_map_contiguous(bti0, 0x6000_0000, 2, 0, 2 * PAGE_SIZE, perms, true)
    else {
        return false;
    };
    sut.pmt_leak_and_drop(pmt0);
    sut.drop_bti(bti0);
    detector_check!(
        sut.spec_translate_dma(0x0041, 0x6000_0000, IOMMU_FLAG_PERM_READ).fault
            == DmaFaultType::TranslationFault
    );
    detector_check!(
        sut.translate_dma(0x0041, 0x6000_0000, IOMMU_FLAG_PERM_READ).fault
            == DmaFaultType::TranslationFault
    );

    // Creating a second BTI must not overwrite `bti0`'s orphaned slot in `AbstractIommuSpec`.
    let Ok(bti1) = sut.create_bti(0x0042) else {
        return false;
    };
    detector_check!(bti1.0 != bti0.0);
    let Ok(pmt1) = sut.bti_map_contiguous(bti1, 0x6100_0000, 1, 0, PAGE_SIZE, perms, true) else {
        return false;
    };
    detector_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt1);
    sut.drop_bti(bti1);

    // Reverse order: close the BTI first while its PMT is still pinned, then close the pinned
    // PMT handle so quarantine happens after the harness BTI handle is already gone.
    let Ok(bti2) = sut.create_bti(0x0043) else {
        return false;
    };
    let Ok(pmt2) = sut.bti_map_contiguous(bti2, 0x6200_0000, 1, 0, PAGE_SIZE, perms, true) else {
        return false;
    };
    sut.drop_bti(bti2);
    sut.pmt_close(pmt2);
    detector_check!(!sut.has_hazard());
    detector_check!(
        sut.translate_dma(0x0043, 0x6200_0000, IOMMU_FLAG_PERM_READ).fault
            == DmaFaultType::TranslationFault
    );
    detector_check!(sut.verify_invariants());

    sut.destroy_smmu();
    let _ = crate::arm_smmu::common::host_env::take_quarantine_warnings();
    true
}

/// Orphaned quarantined BTIs in `Passthru` mode keep their `AbstractIommuSpec` slots and fault
/// predictions across subsequent BTI creations on both SMMUv2 and SMMUv3 harnesses.
fn harness_orphaned_passthru_quarantine_and_slot_reuse() -> bool {
    let Ok(mut v2) = RustSmmuV2Harness::new_default() else {
        return false;
    };
    detector_check!(check_orphaned_passthru_quarantine_and_slot_reuse(&mut v2));
    drop(v2);

    let Ok(mut v3) = crate::arm_smmu::v3::test_model::RustSmmuV3Harness::new_default() else {
        return false;
    };
    detector_check!(check_orphaned_passthru_quarantine_and_slot_reuse(&mut v3));
    true
}

/// `CBn_TLBIALL` (`0x618`) invalidates all cached entries under the context bank's VMID
/// (including retired ASIDs) while preserving cached entries belonging to other VMIDs.
fn detector_cb_tlbiall_vmid_scope() -> bool {
    let Some(mut f) = DetectorFixture::new() else {
        return false;
    };
    let t = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];
    let u = [f.alloc_table(), f.alloc_table(), f.alloc_table(), f.alloc_table()];

    f.write(t[3], 0, make_page_entry(0x8000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.clean(t[3]);
    f.write(u[3], 0, make_page_entry(0x9000_0000, IOMMU_FLAG_PERM_READ), 3);
    f.clean(u[3]);
    for level in (0..3usize).rev() {
        f.write(t[level], 0, make_table_entry(t[level + 1]), level as u32);
        f.clean(t[level]);
        f.write(u[level], 0, make_table_entry(u[level + 1]), level as u32);
        f.clean(u[level]);
    }

    // CB0 uses VMID 5, ASID 0x1001; CB1 uses VMID 9, ASID 0x2002.
    f.hw.write_gr1_32(0, FIXTURE_CBAR | 5);
    f.hw.write_gr1_32(0x800, 1);
    f.hw.write_cb_32(0, 0x010, FIXTURE_TCR2);
    f.hw.write_cb_32(0, 0x038, 0xff);
    f.hw.write_cb_64(0, 0x020, (0x1001u64 << 48) | t[0]);
    f.hw.write_cb_32(0, 0x030, FIXTURE_TCR);
    f.hw.write_cb_32(0, 0x000, 1);

    f.hw.write_gr1_32(4, FIXTURE_CBAR | 9);
    f.hw.write_gr1_32(0x804, 1);
    f.hw.write_cb_32(1, 0x010, FIXTURE_TCR2);
    f.hw.write_cb_32(1, 0x038, 0xff);
    f.hw.write_cb_64(1, 0x020, (0x2002u64 << 48) | u[0]);
    f.hw.write_cb_32(1, 0x030, FIXTURE_TCR);
    f.hw.write_cb_32(1, 0x000, 1);

    f.hw.write_gr0_32(0x000, 1 << 10);
    f.hw.write_gr0_32(0xc00, 2 << 24);
    f.hw.write_gr0_32(0x800, (1 << 31) | 0x0010);
    f.hw.write_gr0_32(0xc04, (2 << 24) | 1);
    f.hw.write_gr0_32(0x804, (1 << 31) | 0x0011);

    detector_check!(f.hw.translate_dma(0x0010, 0, IOMMU_FLAG_PERM_READ).paddr == 0x8000_0000);
    detector_check!(f.hw.translate_dma(0x0011, 0, IOMMU_FLAG_PERM_READ).paddr == 0x9000_0000);
    detector_check!(f.expect_no_hazard("both VMIDs warmed"));

    // Retire ASID 0x1001 on CB0 (VMID 5), switch CB0 to ASID 0x1002, and unmap both leaf PTEs.
    f.hw.write_gr0_32(0x800, 0);
    f.hw.write_cb_32(0, 0x000, 0);
    f.write(t[3], 0, 0, 3);
    f.clean(t[3]);
    f.hw.write_cb_64(0, 0x020, (0x1002u64 << 48) | t[0]);
    f.hw.write_cb_32(0, 0x000, 1);
    f.hw.write_gr0_32(0x800, (1 << 31) | 0x0010);

    f.write(u[3], 0, 0, 3);
    f.clean(u[3]);

    // `CB0_TLBIALL` (0x618) + sync must flush retired ASID 0x1001 under VMID 5, while leaving
    // CB1's stale entry under VMID 9 intact.
    f.hw.write_cb_32(0, 0x618, 0);
    f.sync();
    detector_check!(
        f.hw.translate_dma(0x0011, 0, IOMMU_FLAG_PERM_READ).fault == DmaFaultType::StaleTlbHit
    );
    detector_check!(f.expect_hazard("other VMID kept", "Stale PWC/IOTLB hit"));

    // Flush CB1's ASID 0x2002; quiescence now passes only if retired ASID 0x1001 was already
    // evicted by `CB0_TLBIALL`.
    f.hw.write_cb_32(1, 0x610, 0x2002);
    f.hw.write_cb_32(1, 0x7f0, 0);
    while f.hw.read_cb_32(1, 0x7f4) != 0 {}
    detector_check!(f.hw.verify_quiescent());
    true
}

/// The hardware model's detector and harness self-tests, as `(name, test)` pairs. Detector
/// entries drive the model directly (no driver), make one deliberate mistake, and check that it
/// is reported; `harness_*` entries also instantiate a driver and touch process-wide driver
/// state.
pub const MODEL_DETECTOR_SELF_TESTS: &[(&str, fn() -> bool)] = &[
    ("CbTlbiallVmidScope", detector_cb_tlbiall_vmid_scope),
    ("EarlyFaultPlvlIsZero", detector_early_fault_plvl_is_zero),
    ("T0szZeroMaxIovaAndVa32Quiescence", detector_t0sz_zero_max_iova_and_va32_quiescence),
    ("S1pDisabledRefusedAndLargeNumCb", harness_s1p_disabled_refused_and_large_num_cb),
    ("OrphanedPassthruQuarantineAndSlotReuse", harness_orphaned_passthru_quarantine_and_slot_reuse),
    ("BulkZeroIsObserved", detector_bulk_zero_is_observed),
    ("TlbiallhAndStlbiallDoNotFlushNsnh", detector_tlbiallh_and_stlbiall_do_not_flush_nsnh),
    ("FreeOfActiveRoot", detector_free_of_active_root),
    ("StreamEnabledWithUnsyncedTlbi", detector_stream_enabled_with_unsynced_tlbi),
    ("MalformedDescriptors", detector_malformed_descriptors),
    ("OutOfRangeMmio", detector_out_of_range_mmio),
    ("PowerAndResetState", detector_power_and_reset_state),
    ("InterruptDelivery", detector_interrupt_delivery),
    ("HarnessDetectsSpecMismatch", harness_detects_spec_mismatch),
    ("UnmodelledRegisterAccess", detector_unmodelled_register_access),
    ("LeafOnlyInvalidationKeepsWalkCache", detector_leaf_only_invalidation_keeps_walk_cache),
    ("TransientMisrouting", detector_transient_misrouting),
    ("AsidSelectedFromTtbr1", detector_asid_selected_from_ttbr1),
    ("AsidWidth", detector_asid_width),
    ("PrivilegeOverrideIsModelled", detector_privilege_override_is_modelled),
    ("ContextNotStage1", detector_context_not_stage1),
    ("UnsupportedContextConfig", detector_unsupported_context_config),
    ("OutputAddressSize", detector_output_address_size),
    ("WrongLevelClaimed", detector_wrong_level_claimed),
    ("SyncOnWrongContextBank", detector_sync_on_wrong_context_bank),
    ("SyncNotAwaited", detector_sync_not_awaited),
    ("StaleEntryAtQuiescence", detector_stale_entry_at_quiescence),
    ("WrittenThenClearedWithoutTlbi", detector_written_then_cleared_without_tlbi),
    ("TableFreedWhileInWalkCache", detector_table_freed_while_in_walk_cache),
    ("TableCacheOrdering", detector_table_cache_ordering),
    ("PinnedPageReleasedWhileMapped", detector_pinned_page_released_while_mapped),
    ("WalkReachesUnallocatedTable", detector_walk_reaches_unallocated_table),
    ("TableReplacedWithoutTlbi", detector_table_replaced_without_tlbi),
    ("StaleLeafHit", detector_stale_leaf_hit),
    ("MissingCleanBeforeSync", detector_missing_clean_before_sync),
    ("UncleanedStoreSweep", detector_uncleaned_store_sweep),
];
