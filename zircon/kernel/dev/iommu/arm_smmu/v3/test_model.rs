// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! SMMUv3 hardware simulation model ([`SimSmmuV3`]) for host tests.
//!
//! Pairs an SMMUv3 register file, command queue consumer, event queue producer and configuration
//! cache with the architecture-version-agnostic [`SimPhysMem`] and [`SimStage1TlbAndPwc`] from
//! `common::test_model`.
//!
//! The model is written from Arm IHI 0070H.a and deliberately does not use the driver's
//! structure definitions in `v3::structures`: it is the oracle for that code, and a mistake in a
//! shared definition would be invisible. Field positions are spelled out here a second time.
//!
//! # What the model assumes about the hardware
//!
//! The specification lets an SMMU read and cache any reachable configuration structure at any
//! time, and keep it until told to invalidate it. The model takes the least convenient reading
//! for a driver:
//!
//! - **It caches eagerly.** Whenever a structure becomes reachable, or the copy of it at the
//!   point of coherency changes while nothing is cached, the model caches what is in memory at
//!   that moment, valid or not.
//! - **It holds on to what it cached.** A cached structure is used until a `CMD_CFGI_*` covering
//!   it has been followed by a `CMD_SYNC` which the model has consumed.
//! - **It reads memory, not the CPU cache.** What it caches and translates with comes from the
//!   point of coherency view: a store which was not cleaned is not acted on.
//! - **But it may have read the CPU's store.** A coherent SMMU reads what the CPU wrote, and a
//!   dirty line can be written back at any moment, so each store into a reachable structure is
//!   also checked as if it had been read at once: a transient value, a second doubleword, or a
//!   pointer to something not yet complete is reported even if it is put right before the clean.
//! - **It is lazy about commands.** Commands are only consumed when the driver reads
//!   `SMMU_CMDQ_CONS`, a few at a time, so a driver which does not wait for completion is acting
//!   on a configuration the model has not yet adopted. Hardware may equally run a command the
//!   moment it is published, which is the least convenient reading for a driver that publishes
//!   an invalidation before the store it covers; `SimV3Config::eager_cmds` selects that.
//! - **It knows what is intended**, once a harness has told it (`SimV3Policy`): in enforced
//!   mode a stream table entry which bypasses, loaded or merely stored, is reported unless it is
//!   a handoff stream; in either mode so is the SMMU being disabled, or left enabled, with
//!   `SMMU_GBPA.ABORT == 0` (other than while a handoff device is kept running during bring-up).
//! - **It is told when pinned memory is released** (by the host VMO mock), and reports a page
//!   released while a leaf descriptor still translates to it, or, for a leaked pin on a passthru
//!   SMMU, while a stream of its BTI still bypasses.
//! - **It requires an explicit barrier** between the last store or clean of hardware-visible
//!   memory and a register write which lets the hardware read it: `SMMU_CMDQ_PROD`, and an
//!   enable in `SMMU_CR0`. The barrier which ends a clean on arm64 does not count. Barriers
//!   between one store and the next (a new structure cleaned before the store which points at
//!   it) are not modelled: there the driver relies on the clean's own, and says so where it does.
//! - **Its caches start out unknown.** Enabling the SMMU before a completed `CMD_CFGI_ALL` and
//!   all-entries TLB invalidation is reported.
//! - **And become unknown again whenever translation stops.** With `SMMU_CR0.SMMUEN` clear the
//!   hardware reads no structure and uses no cache entry for a new transaction, and the driver
//!   may stop invalidating; what the caches held is still there, stale, when translation is
//!   enabled again. The model requires the same two invalidations before the next enable. It
//!   forgets its configuration caches at once, but **keeps what its TLB held until those
//!   invalidations and a `CMD_SYNC` have completed**: a transaction which was under way may
//!   still be using an entry, so a pinned page such an entry translates to must not be
//!   released before its invalidation has completed, as at any other time.
//! - **It can lose power** (`power_off`, `power_on`). Any register access while it has none is
//!   reported. It comes back in reset state: the registers whose reset value is UNKNOWN hold
//!   values chosen to hurt, `SMMU_GBPA.ABORT` is whatever `SimV3Config::reset_gbpa_abort` says,
//!   and the caches are unknown. From then on the SMMU being disabled with
//!   `SMMU_GBPA.ABORT == 0` after a register write of the driver's is reported whether or not
//!   there are handoff streams: nothing is running which has to be kept running.
//!
//! # What the model does not check
//!
//! A driver mistake of one of these kinds passes every host test:
//!
//! - **Global TLB entries are not modelled**, only forbidden: the TLB model is tagged by
//!   context, so it reports any valid leaf descriptor with `nG == 0` rather than showing what
//!   such an entry would do.
//! - **One cached copy per context descriptor**, however many StreamIDs reach it. Real hardware
//!   may cache one per StreamID, so invalidating through only some of a BTI's StreamIDs is not
//!   noticed, and `CMD_CFGI_CD` is treated like `CMD_CFGI_STE`.
//! - **Stores which do not go through `structures::store_dw` are not seen when they are made.**
//!   A store made through it into a reachable structure is checked at once, as a value the
//!   hardware could load before it is ever cleaned (`check_struct_store`). Any other is only
//!   noticed if it is still uncleaned at the end of the operation, when the CPU's view of every
//!   page the driver allocated is compared with memory.
//! - **Guards use the written value of `SMMU_CR0`**, not the acknowledged one, except for the
//!   uses `check_cr0_acked` covers. `SMMU_IRQ_CTRLACK` is modelled but waiting for it is not
//!   enforced.
//! - **Only part of what makes an STE or CD illegal is checked**: not `MAIR`, `T0SZ` range,
//!   `TTB0` bits above the output size, or `CD.A` against `TERM_MODEL`.
//! - **CPU-side `core::sync::atomic::fence` calls around `EVENTQ_PROD`/`EVENTQ_CONS` are not
//!   intercepted by `SmmuEnv`**, so omitting them is not caught by the barrier checker.
//! - **Reserved command fields are not checked** beyond those of `CMD_TLBI_NH_VA`.
//! - **No stalls, substreams, ATS traffic, or PRI.** The driver uses none of them; the model
//!   reports their being switched on, apart from ATS, where it only checks `ATSCHK`. For MSIs,
//!   `SMMU_{GERROR,EVENTQ}_IRQ_CFG0..2` are modelled for `GICD_SETSPI_NSR`-style doorbell writes
//!   (reporting unprogrammed/misconfigured addresses or non-Device attributes, routing MSIs to
//!   the vector in `CFG1`, and raising `GERROR.MSI_*_ABT_ERR` on an invalid target address).

use core::ffi::{c_char, c_void};

use fbl::RefPtr;
use kalloc::prelude::*;
use zbi::{
    ArmSmmuIrqFlags, ArmSmmuV3Flags, DcfgArmSmmuIrq, DcfgArmSmmuV3Driver,
    KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS,
};
use zx_status::Status;

use crate::arm_smmu::common::constants::{
    IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE,
};
use crate::arm_smmu::common::env::{HwStructKind, TableCacheEvent};
pub use crate::arm_smmu::common::host_env::TestPoint;
use crate::arm_smmu::common::test_model::concurrent::{
    MtHarness, MtOutcome, MtPowerStep, MtRound, is_reported_fault, run_round,
};
use crate::arm_smmu::common::test_model::{
    AbstractIommuSpec, AccessPrivilege, BtiHandle, DmaFaultType, DmaTranslationResult, HwUse,
    MAX_MODEL_BTIS, MAX_MODEL_PMTS, MAX_SIM_CONTEXT_BANKS, PmtHandle, SimPhysMem,
    SimStage1TlbAndPwc, SmmuUnderTest, Stage1CbConfig, Stage1Root, SyncScope,
};
use crate::arm_smmu::common::{
    ArmSmmuMode, QueryAddressResult, RequireContiguousMapping, SmmuEnv, SmmuPinnedVmo,
    ZX_MAX_NAME_LEN, get_smmu_mode_cstr, validate_smmu_mode_cstr,
};
use crate::arm_smmu::v3::smmu::{SmmuV3, zx_iommu_desc_arm_smmu_t};
use crate::arm_smmu::v3::smmu_bti::SmmuV3Bti;
use crate::arm_smmu::v3::smmu_pmt::SmmuV3Pmt;

/// Default MMIO physical base address of the simulated SMMUv3.
pub const DEFAULT_V3_MODEL_MMIO_PHYS: u64 = 0x0b00_0000;
/// Default event queue interrupt vector of the simulated SMMUv3.
pub const DEFAULT_V3_MODEL_EVENTQ_IRQ: u32 = 140;
/// Default global error interrupt vector of the simulated SMMUv3.
pub const DEFAULT_V3_MODEL_GERROR_IRQ: u32 = 141;
/// Default interrupt mock slot of the simulated SMMUv3.
pub const DEFAULT_V3_MODEL_IRQ_SLOT: u32 = 0;

/// Size of the register frame: Page 0 and Page 1, 64 KiB each.
const REG_FRAME_SIZE: u64 = 0x2_0000;
const PAGE1_OFFSET: u64 = 0x1_0000;
const PAGE_SIZE: u64 = 4096;
const DWORDS_PER_PAGE: usize = 512;
const STRUCT_DWORDS: usize = 8;
const STRUCTS_PER_PAGE: usize = 64;

/// The only invalidation scope the SMMUv3 adapter uses with [`SimStage1TlbAndPwc`]: there is one
/// command queue, and a `CMD_SYNC` covers everything before it.
const INVAL_SCOPE: u32 = 0;

/// Number of level 1 stream table descriptors the model can cache (one page of them).
const MAX_SIM_L1_DESCS: usize = 512;
/// Number of stream table entries the model can cache (16 second-level tables).
const MAX_SIM_STES: usize = 1024;
/// Number of pages of configuration structures the model follows.
const MAX_SIM_TRACKED_PAGES: usize = 24;
/// Number of configuration invalidations which can be outstanding between two `CMD_SYNC`s.
const MAX_SIM_PENDING_CFGI: usize = 512;
/// Number of distinct by-ASID invalidations which can be outstanding between two `CMD_SYNC`s.
const MAX_SIM_FLUSHED_ASIDS: usize = 64;
/// How many event records the model can hold back at once ([`SimSmmuV3::hold_event`]).
const MAX_HELD_EVENTS: usize = 4;

// Register offsets (IHI 0070H.a section 6.3).
const REG_IDR0: u64 = 0x00;
const REG_IDR1: u64 = 0x04;
const REG_IDR2: u64 = 0x08;
const REG_IDR3: u64 = 0x0c;
const REG_IDR4: u64 = 0x10;
const REG_IDR5: u64 = 0x14;
const REG_IIDR: u64 = 0x18;
const REG_AIDR: u64 = 0x1c;
const REG_CR0: u64 = 0x20;
const REG_CR0ACK: u64 = 0x24;
const REG_CR1: u64 = 0x28;
const REG_CR2: u64 = 0x2c;
const REG_GBPA: u64 = 0x44;
const REG_IRQ_CTRL: u64 = 0x50;
const REG_IRQ_CTRLACK: u64 = 0x54;
const REG_GERROR: u64 = 0x60;
const REG_GERRORN: u64 = 0x64;
const REG_GERROR_IRQ_CFG0: u64 = 0x68;
const REG_GERROR_IRQ_CFG1: u64 = 0x70;
const REG_GERROR_IRQ_CFG2: u64 = 0x74;
const REG_STRTAB_BASE: u64 = 0x80;
const REG_STRTAB_BASE_CFG: u64 = 0x88;
const REG_CMDQ_BASE: u64 = 0x90;
const REG_CMDQ_PROD: u64 = 0x98;
const REG_CMDQ_CONS: u64 = 0x9c;
const REG_EVENTQ_BASE: u64 = 0xa0;
const REG_EVENTQ_IRQ_CFG0: u64 = 0xb0;
const REG_EVENTQ_IRQ_CFG1: u64 = 0xb8;
const REG_EVENTQ_IRQ_CFG2: u64 = 0xbc;
// In Page 1.
const REG_EVENTQ_PROD: u64 = 0xa8;
const REG_EVENTQ_CONS: u64 = 0xac;

const CR0_SMMUEN: u32 = 1 << 0;
const CR0_EVENTQEN: u32 = 1 << 2;
const CR0_CMDQEN: u32 = 1 << 3;
const CR0_ATSCHK: u32 = 1 << 4;
const CR2_RECINVSID: u32 = 1 << 1;
const GBPA_UPDATE: u32 = 1 << 31;
const GBPA_ABORT: u32 = 1 << 20;
/// What the other fields of `SMMU_GBPA` read as under [`SimV3Config::gbpa_attrs_unknown`].
const GBPA_UNKNOWN_ATTRS: u32 = 0x0001_251a;
const GBPA_ATTR_MASK: u32 = !(GBPA_UPDATE | GBPA_ABORT);
const IRQ_CTRL_GERROR: u32 = 1 << 0;
const IRQ_CTRL_EVENTQ: u32 = 1 << 2;
const GERROR_CMDQ_ERR: u32 = 1 << 0;
const GERROR_MSI_EVENTQ_ABT_ERR: u32 = 1 << 5;
const GERROR_MSI_GERROR_ABT_ERR: u32 = 1 << 7;
/// `ADDR` field of an MSI configuration register 0, bits `[55:2]`.
const MSI_ADDR_MASK: u64 = ((1u64 << 56) - 1) & !0x3;
/// Implemented bits of an MSI configuration register 2: `SH[5:4]` and `MemAttr[3:0]`.
const MSI_CFG2_MASK: u32 = 0x3f;
/// `MemAttr` field of an MSI configuration register 2, bits `[3:0]`. Values `0..=3` are Device.
const MSI_CFG2_MEMATTR_MASK: u32 = 0xf;

/// Which MSI interrupt source (`GERROR` or `EVENTQ`) a `*_IRQ_CFG0..2` register belongs to.
#[derive(Clone, Copy)]
enum MsiSource {
    Gerror,
    Eventq,
}

impl MsiSource {
    const fn irq_ctrl_bit(self) -> u32 {
        match self {
            Self::Gerror => IRQ_CTRL_GERROR,
            Self::Eventq => IRQ_CTRL_EVENTQ,
        }
    }

    const fn reg_prefix(self) -> &'static str {
        match self {
            Self::Gerror => "SMMU_GERROR_IRQ",
            Self::Eventq => "SMMU_EVENTQ_IRQ",
        }
    }

    const fn interrupt_name(self) -> &'static str {
        match self {
            Self::Gerror => "global error",
            Self::Eventq => "event queue",
        }
    }
}

/// Address field of the queue and stream table base registers, bits `[55:5]` (the stream table
/// base uses `[55:6]`; bit 5 is zero in every base this model accepts).
const BASE_ADDR_MASK: u64 = ((1u64 << 56) - 1) & !0x1f;
/// A 64-byte aligned structure pointer, bits `[55:6]`.
const STRUCT_PTR_MASK: u64 = ((1u64 << 56) - 1) & !0x3f;
/// A 4 KiB aligned table pointer, bits `[55:12]`.
const TABLE_PTR_MASK: u64 = ((1u64 << 56) - 1) & !0xfff;

// Command opcodes (chapter 4).
const OP_CFGI_STE: u64 = 0x03;
const OP_CFGI_STE_RANGE: u64 = 0x04;
const OP_CFGI_CD: u64 = 0x05;
const OP_CFGI_CD_ALL: u64 = 0x06;
const OP_TLBI_NH_ALL: u64 = 0x10;
const OP_TLBI_NH_ASID: u64 = 0x11;
const OP_TLBI_NH_VA: u64 = 0x12;
const OP_TLBI_NSNH_ALL: u64 = 0x30;
const OP_SYNC: u64 = 0x46;

// Event numbers (section 7.3).
const EVT_C_BAD_STREAMID: u64 = 0x02;
const EVT_C_BAD_STE: u64 = 0x04;
const EVT_C_BAD_CD: u64 = 0x0a;
const EVT_F_TRANSLATION: u64 = 0x10;
const EVT_F_ADDR_SIZE: u64 = 0x11;
const EVT_F_ACCESS: u64 = 0x12;
const EVT_F_PERMISSION: u64 = 0x13;

/// Hardware configuration of a [`SimSmmuV3`], fixed between resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimV3Config {
    /// `SMMU_AIDR.ArchMajorRev` (`0` for SMMUv3).
    pub arch_major: u32,
    /// `SMMU_IDR1.SIDSIZE`.
    pub sid_bits: u32,
    /// Whether two-level stream tables are supported (`SMMU_IDR0.ST_LEVEL == 1`).
    pub two_level: bool,
    /// `SMMU_IDR0.S1P`.
    pub s1p: bool,
    /// Whether the AArch64 translation table format is supported (`SMMU_IDR0.TTF[1]`).
    pub aa64: bool,
    /// `SMMU_IDR5.GRAN4K`.
    pub gran4k: bool,
    /// `SMMU_IDR0.ASID16`.
    pub asid16: bool,
    /// `SMMU_IDR0.COHACC`. When clear, event records are written to memory only, and the CPU
    /// sees them only after invalidating its cache.
    pub coherent: bool,
    /// `SMMU_IDR3.RIL`.
    pub range_inval: bool,
    /// `SMMU_IDR0.STALL_MODEL`.
    pub stall_model: u32,
    /// `SMMU_IDR0.TTENDIAN`.
    pub ttendian: u32,
    /// `SMMU_IDR5.OAS`.
    pub oas: u32,
    /// `SMMU_IDR1.CMDQS`.
    pub cmdqs: u32,
    /// `SMMU_IDR1.EVENTQS`.
    pub eventqs: u32,
    /// `SMMU_IDR1.TABLES_PRESET`.
    pub tables_preset: bool,
    /// `SMMU_IDR1.QUEUES_PRESET`.
    pub queues_preset: bool,
    /// How many commands are consumed each time the driver reads `SMMU_CMDQ_CONS`.
    pub cons_step: u32,
    /// How many reads of an acknowledgment register (or of `SMMU_GBPA`) it takes for an update
    /// to be reflected.
    pub ack_polls: u32,
    /// Whether the "bootloader" left the SMMU enabled (`SMMU_CR0.SMMUEN == 1`).
    pub boot_smmuen: bool,
    /// What the "bootloader" left in `SMMU_GBPA`.
    pub boot_gbpa: u32,
    /// The fields of `SMMU_GBPA` other than `ABORT` and `Update` read as something which was
    /// never written to them, as they may on hardware which cannot override the attribute a
    /// field is about (section 6.3.15).
    pub gbpa_attrs_unknown: bool,
    /// Whether the event queue and global error interrupts share one vector.
    pub combined_irq: bool,
    /// `SMMU_IDR0.ATS`.
    pub ats: bool,
    /// Whether the "bootloader" left a command queue error active (`SMMU_GERROR.CMDQ_ERR`
    /// differing from `SMMU_GERRORN`). The command queue does not move until it is acknowledged.
    pub boot_cmdq_err: bool,
    /// Whether commands are consumed as soon as `SMMU_CMDQ_PROD` is written, rather than only
    /// when the driver reads `SMMU_CMDQ_CONS`. Hardware may do either.
    pub eager_cmds: bool,
    /// How many reads of `SMMU_CMDQ_CONS` find nothing consumed after each write of
    /// `SMMU_CMDQ_PROD`: hardware which takes its time.
    pub cons_idle_polls: u32,
    /// `SMMU_IDR1.ATTR_PERMS_OVR`. When clear, `STE.PRIVCFG` and `STE.INSTCFG` are reserved and
    /// a transaction keeps the privilege its device presents.
    pub attr_perms_ovr: bool,
    /// `SMMU_IDR1.ATTR_TYPES_OVR`. When clear, `STE.MemAttr`, `STE.MTCFG`, `STE.ALLOCCFG`, and
    /// `STE.SHCFG` are `RES0` and incoming memory type/shareability attributes are used
    /// automatically.
    pub attr_types_ovr: bool,
    /// `SMMU_IDR0.BTM`. When clear, `SMMU_CR2.PTM` is `RES0`.
    pub btm: bool,
    /// `SMMU_IDR0.MSI`. When set, the MSI configuration registers (`CFG0..2`) exist and hold
    /// unknown non-zero values at reset, as hardware or a bootloader may leave them.
    pub msi: bool,
    /// Whether wired interrupt outputs are connected to the interrupt controller. When `false`,
    /// interrupts only reach the interrupt controller via MSIs (`CFG0 != 0`).
    pub wired_irqs: bool,
    /// The reset value of `SMMU_GBPA.ABORT`, which is IMPLEMENTATION DEFINED: what the hardware
    /// does with transactions from the moment it is powered until software says otherwise.
    /// Applies to [`SimSmmuV3::power_on`]; the state the "bootloader" leaves is `boot_gbpa`.
    pub reset_gbpa_abort: bool,
    /// Whether the model has power when it is reset. If not, it is as the kernel finds an SMMU
    /// which is off at boot.
    pub powered_at_boot: bool,
    /// Override for the peripheral-map size registered with `host_env` (`None` uses the full
    /// 128 KiB `REG_FRAME_SIZE`).
    pub mapped_mmio_size_override: Option<u64>,
}

impl Default for SimV3Config {
    fn default() -> Self {
        Self {
            arch_major: 0,
            sid_bits: 12,
            two_level: true,
            s1p: true,
            aa64: true,
            gran4k: true,
            asid16: true,
            coherent: true,
            range_inval: true,
            stall_model: 0b01,
            ttendian: 0b10,
            oas: 5,
            cmdqs: 8,
            eventqs: 7,
            tables_preset: false,
            queues_preset: false,
            cons_step: 3,
            ack_polls: 2,
            boot_smmuen: false,
            boot_gbpa: 0,
            gbpa_attrs_unknown: false,
            combined_irq: false,
            ats: false,
            boot_cmdq_err: false,
            eager_cmds: false,
            cons_idle_polls: 0,
            attr_perms_ovr: true,
            attr_types_ovr: true,
            btm: true,
            msi: false,
            wired_irqs: true,
            reset_gbpa_abort: false,
            powered_at_boot: true,
            mapped_mmio_size_override: None,
        }
    }
}

/// What the driver under test has been asked to do with the hardware, which the model needs in
/// order to tell an intended bypass from a hole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimV3Policy {
    /// The SMMU is in enforced mode: no stream may bypass translation, other than a handoff
    /// stream. (In passthru mode the streams of a BTI bypass, and the model cannot tell which
    /// streams those are; the comparison with the reference specification covers that.)
    pub enforced: bool,
    /// StreamID sets (`(mask << 32) | id`) the bootloader handed off, which bypass for good.
    pub handoff: [u64; KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS as usize],
    /// Number of valid entries in `handoff`.
    pub handoff_count: usize,
}

impl SimV3Policy {
    /// Returns `true` if `stream_id` is in a handoff set.
    pub fn is_handoff(&self, stream_id: u32) -> bool {
        self.handoff[..self.handoff_count].iter().any(|&set| {
            let (id, mask) = (set as u32, (set >> 32) as u32);
            (stream_id & !mask) == (id & !mask)
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Regs {
    idr0: u32,
    idr1: u32,
    idr3: u32,
    idr5: u32,
    aidr: u32,
    cr0: u32,
    cr0ack: u32,
    cr1: u32,
    cr2: u32,
    gbpa: u32,
    irq_ctrl: u32,
    irq_ctrlack: u32,
    gerror: u32,
    gerrorn: u32,
    strtab_base: u64,
    strtab_base_cfg: u32,
    cmdq_base: u64,
    cmdq_prod: u32,
    cmdq_cons: u32,
    eventq_base: u64,
    eventq_prod: u32,
    eventq_cons: u32,
    gerror_irq_cfg0: u64,
    gerror_irq_cfg1: u32,
    gerror_irq_cfg2: u32,
    eventq_irq_cfg0: u64,
    eventq_irq_cfg1: u32,
    eventq_irq_cfg2: u32,
}

/// How an interrupt pending in the simulated SMMUv3 is being delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingIrq {
    /// Delivered on the model's wired `eventq_irq` / `gerror_irq` line.
    Wired,
    /// Delivered via MSI (`GICD_SETSPI_NSR`) targeting the SPI vector in `CFG1`.
    Msi(u32),
}

#[derive(Clone, Copy, Default)]
struct L1Cache {
    cached: bool,
    val: u64,
}

#[derive(Clone, Copy, Default)]
struct SteCache {
    cached: bool,
    sid: u32,
    dw: [u64; STRUCT_DWORDS],
}

#[derive(Clone, Copy, Default)]
struct CdCache {
    // Physical address of the context descriptor this model context stands for, or zero if the
    // slot has never been used. Assigned on first sight and never changed, so that a context
    // keeps its index in `SimStage1TlbAndPwc`.
    pa: u64,
    cached: bool,
    dw: [u64; STRUCT_DWORDS],
    // Whether `SimStage1TlbAndPwc` currently has this context enabled.
    live: bool,
    // The doublewords last pushed to `SimStage1TlbAndPwc`.
    pushed: [u64; 2],
    // Set when the context stopped being reachable, until the TLB entries tagged with its ASID
    // have been invalidated by a command issued after that point.
    awaiting_asid_flush: bool,
    // The ASID the context had when it was last live.
    flush_asid: u16,
}

#[derive(Clone, Copy, Default)]
struct PendingCfgi {
    all: bool,
    sid: u32,
    // Number of low StreamID bits which are ignored (0 for a single StreamID).
    range_bits: u32,
    // Whether cached level 1 descriptors are left alone.
    leaf: bool,
}

const TRACK_NONE: u8 = 0;
const TRACK_L1: u8 = 1;
const TRACK_LEAF: u8 = 2;
const TRACK_CD: u8 = 3;

/// A page of configuration structures the model follows: what the hardware could last have read
/// from it, and which doublewords of each structure have changed since the structure was last
/// invalidated.
#[derive(Clone, Copy)]
struct TrackedPage {
    kind: u8,
    pa: u64,
    shadow: [u64; DWORDS_PER_PAGE],
    // One bit per doubleword of each of the page's (up to) 64 structures.
    dirty: [u8; STRUCTS_PER_PAGE],
}

/// How the cached configuration disposes of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// Terminated with an abort. Carries the event number to record, if any.
    Abort(Option<u64>),
    /// Passes untranslated.
    Bypass,
    /// Translated by stage 1 in model context `ctx`.
    Stage1 { ctx: u32, privilege: AccessPrivilege, record: bool },
}

/// Interrupts whose driver handlers ran during an operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServicedV3Interrupts {
    /// The event queue handler ran.
    pub eventq: bool,
    /// The global error handler ran.
    pub gerror: bool,
}

struct SimSmmuV3State {
    cfg: SimV3Config,
    regs: Regs,
    cr0_ack_polls: u32,
    irq_ack_polls: u32,
    gbpa_polls: u32,
    // The last value written to `SMMU_GBPA` with `ABORT` clear.
    last_bypass_gbpa: Option<u32>,
    cons_idle_left: u32,
    // Whether the driver has observed the last `CR0` write take effect.
    cr0_ack_seen: bool,
    eventq_irq_pending: Option<PendingIrq>,
    gerror_irq_pending: Option<PendingIrq>,
    // Whether `CFG0`, `CFG1`, `CFG2` have been written since the last reset or power-on.
    gerror_cfg_written: [bool; 3],
    eventq_cfg_written: [bool; 3],
    l1_cache: [L1Cache; MAX_SIM_L1_DESCS],
    ste_cache: [SteCache; MAX_SIM_STES],
    cd_cache: [CdCache; MAX_SIM_CONTEXT_BANKS],
    pending_cfgi: [PendingCfgi; MAX_SIM_PENDING_CFGI],
    pending_cfgi_count: usize,
    // Number of configuration invalidation commands consumed since the last `CMD_SYNC` (cleared
    // only by `CMD_SYNC`, even when `eager_cmds` applies the cache flush on consumption).
    unsynced_cfgi_count: usize,
    // Whether a `CMD_CFGI_ALL` was applied eagerly and still awaits a `CMD_SYNC` before
    // `cfg_cache_unknown` is cleared.
    cfgi_all_unsynced: bool,
    // ASIDs named by `CMD_TLBI_NH_ASID` commands consumed since the last `CMD_SYNC`.
    flushed_asids: [u16; MAX_SIM_FLUSHED_ASIDS],
    flushed_asid_count: usize,
    // Whether a command invalidating every ASID was consumed since the last `CMD_SYNC`.
    flushed_all_asids: bool,
    // The configuration caches and the TLB hold unknown contents from reset until software
    // empties them (`CMD_CFGI_ALL`, an all-entries `CMD_TLBI_*`) and a `CMD_SYNC` completes.
    cfg_cache_unknown: bool,
    tlb_unknown: bool,
    tracked: [TrackedPage; MAX_SIM_TRACKED_PAGES],
    // `None` until a harness says what the driver is meant to do; the routing invariants are
    // only checked once it has.
    policy: Option<SimV3Policy>,
    // See `set_leaked_pin_streams`.
    leaked_pin_streams: Option<u64>,
    // Whether the driver has written `SMMU_CR0`, and whether it has set `SMMUEN`, since reset.
    driver_wrote_cr0: bool,
    driver_enabled: bool,
    // Whether the model has power. Without it there are no registers to access.
    powered: bool,
    // Whether the model has lost and regained power since it was reset.
    power_cycled: bool,
    // Since the last `power_on`: the offset of the first register written, and the number of
    // accesses to any register other than `SMMU_GBPA` made before that register was first
    // written with `ABORT` set.
    first_write_since_power_on: Option<u64>,
    accesses_before_safe: usize,
    safed_since_power_on: bool,
    off_access_count: usize,
    // `CMD_SYNC`s consumed since translation last stopped.
    syncs_since_stopped: usize,
    /// `SMMU_CR0.SMMUEN` has been cleared, and the caches have not been emptied and
    /// synchronized since: transactions which were under way may still be using what the
    /// caches held.
    draining: bool,
    /// Event records the hardware has yet to write out: of transactions which were under way.
    /// They appear in the queue when a `CMD_SYNC` completes, or just before the event queue
    /// is disabled.
    held_events: [[u64; 4]; MAX_HELD_EVENTS],
    held_event_count: usize,
    /// A device which never stops: whenever the hardware has the chance (as for
    /// `held_events`, and each time the queue's producer index is read while the queue is
    /// enabled), it records events for this StreamID.
    flood_stream: Option<u32>,
    flood_count: usize,
    /// An event record which the hardware writes the moment its event queue is enabled, which
    /// is before the driver can have enabled the queue's interrupt.
    event_at_enable: Option<[u64; 4]>,
    cmd_count: usize,
    cfgi_count: usize,
    sync_count: usize,
    events_recorded: usize,
    events_dropped: usize,
    phys_mem: SimPhysMem,
    stage1_tlb: SimStage1TlbAndPwc,
}

/// SMMUv3 hardware simulation model.
///
/// # Safety invariant
///
/// `SimSmmuV3` is only constructed via [`SimSmmuV3::new_boxed`] as a heap-pinned
/// `Pin<kalloc::Box<Self>>` (`PhantomPinned`), so its address remains stable for `host_env`
/// MMIO and PMM observer callbacks until [`Drop`], which unregisters them for `self`.
pub struct SimSmmuV3 {
    mmio_phys_base: u64,
    eventq_irq: u32,
    gerror_irq: u32,
    irq_slot: u32,
    state: std::sync::Mutex<std::boxed::Box<SimSmmuV3State>>,
    _pin: core::marker::PhantomPinned,
}

impl core::fmt::Debug for SimSmmuV3 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimSmmuV3")
            .field("mmio_phys_base", &self.mmio_phys_base)
            .field("eventq_irq", &self.eventq_irq)
            .field("gerror_irq", &self.gerror_irq)
            .field("irq_slot", &self.irq_slot)
            .finish_non_exhaustive()
    }
}

impl SimSmmuV3 {
    #[inline]
    fn with_state<R>(&self, f: impl FnOnce(&SimSmmuV3State) -> R) -> R {
        let state = self.state.try_lock().expect("SimSmmuV3 state reentrantly borrowed");
        f(&state)
    }

    #[inline]
    fn with_state_mut<R>(&self, f: impl FnOnce(&mut SimSmmuV3State) -> R) -> R {
        let mut state = self.state.try_lock().expect("SimSmmuV3 state reentrantly borrowed");
        f(&mut state)
    }

    /// Allocates and initializes a new pinned [`SimSmmuV3`] on the heap with the default
    /// configuration, without activating global MMIO or PMM callbacks yet.
    pub fn new_boxed(
        mmio_phys_base: u64,
        eventq_irq: u32,
        gerror_irq: u32,
        irq_slot: u32,
    ) -> Result<core::pin::Pin<kalloc::Box<Self>>, Status> {
        let mut uninit = std::boxed::Box::<SimSmmuV3State>::new_uninit();
        let state_ptr = uninit.as_mut_ptr();
        // SAFETY: `state_ptr` points to a freshly allocated `SimSmmuV3State`. All integer,
        // boolean, and plain-struct array fields are valid when zero-filled, and every `Option`
        // field and shared sub-model is explicitly initialized via raw pointers before
        // `assume_init`.
        let state = unsafe {
            core::ptr::write_bytes(
                state_ptr.cast::<u8>(),
                0,
                core::mem::size_of::<SimSmmuV3State>(),
            );
            (&raw mut (*state_ptr).cfg).write(SimV3Config::default());
            (&raw mut (*state_ptr).last_bypass_gbpa).write(None);
            (&raw mut (*state_ptr).eventq_irq_pending).write(None);
            (&raw mut (*state_ptr).gerror_irq_pending).write(None);
            (&raw mut (*state_ptr).policy).write(None);
            (&raw mut (*state_ptr).leaked_pin_streams).write(None);
            (&raw mut (*state_ptr).first_write_since_power_on).write(None);
            (&raw mut (*state_ptr).flood_stream).write(None);
            (&raw mut (*state_ptr).event_at_enable).write(None);
            SimPhysMem::init_in_place(&raw mut (*state_ptr).phys_mem);
            SimStage1TlbAndPwc::init_in_place(&raw mut (*state_ptr).stage1_tlb);
            uninit.assume_init()
        };
        let boxed = kalloc::Box::try_new(Self {
            mmio_phys_base,
            eventq_irq,
            gerror_irq,
            irq_slot,
            state: std::sync::Mutex::new(state),
            _pin: core::marker::PhantomPinned,
        })
        .map_err(|_| Status::NO_MEMORY)?;
        // SAFETY: `boxed` owns a dedicated heap allocation whose pointee is `!Unpin` and is
        // never moved out of the box.
        let pinned = unsafe { core::pin::Pin::new_unchecked(boxed) };
        pinned.with_state_mut(|s| s.reset_state_with_config(SimV3Config::default()));
        SmmuEnv::host_interrupt_mock_select_slot(irq_slot);
        SmmuEnv::host_interrupt_mock_reset();
        Ok(pinned)
    }

    /// Returns the hardware configuration this model was last reset with.
    #[inline]
    pub fn hardware_config(&self) -> SimV3Config {
        self.with_state(|s| s.cfg)
    }

    /// Returns the MMIO physical base address of this model.
    #[inline]
    pub const fn mmio_phys_base(&self) -> u64 {
        self.mmio_phys_base
    }

    /// Returns the event queue interrupt vector.
    #[inline]
    pub const fn eventq_irq(&self) -> u32 {
        self.eventq_irq
    }

    /// Returns the global error interrupt vector (the event queue vector if they are combined).
    #[inline]
    pub fn gerror_irq(&self) -> u32 {
        if self.with_state(|s| s.cfg.combined_irq) { self.eventq_irq } else { self.gerror_irq }
    }

    /// Resets the model to its power-on state with hardware configuration `cfg`.
    pub fn reset_with_config(&self, cfg: SimV3Config) {
        SmmuEnv::host_clear_test_hooks();
        self.with_state_mut(|s| s.reset_state_with_config(cfg));
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        SmmuEnv::host_interrupt_mock_reset();
        self.activate();
    }

    /// Activates this model's MMIO region, PMM observer callbacks, interrupt table slot, and
    /// PMM allocation limit.
    pub fn activate(&self) {
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        let mmio_size = self.with_state_mut(|s| {
            s.phys_mem.activate_allocation_limit();
            s.cfg.mapped_mmio_size_override.unwrap_or(REG_FRAME_SIZE)
        });
        let ctx = core::ptr::from_ref(self).cast_mut().cast::<c_void>();
        // SAFETY: `self` is heap-pinned inside `Pin<kalloc::Box<SimSmmuV3>>`, mutates interior
        // state strictly through `UnsafeCell<SimSmmuV3State>`, and unregisters its MMIO and PMM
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
                Self::pmm_on_write_cb,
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

    /// Tells the model what the driver is meant to do with the hardware, which switches on the
    /// routing invariants: in enforced mode no stream other than a handoff stream may bypass,
    /// and in either mode the SMMU may not be left where disabling it lets every stream bypass.
    pub fn set_policy(&self, policy: Option<SimV3Policy>) {
        self.with_state_mut(|s| s.policy = policy);
    }

    /// Has the hardware hold back an event numbered `code` for `stream_id`.
    pub fn hold_event(&self, stream_id: u32, code: u64) {
        self.with_state_mut(|s| s.hold_event(stream_id, code));
    }

    /// Has the hardware record an event numbered `code` for `stream_id` the moment its event
    /// queue is next enabled.
    pub fn record_event_at_enable(&self, stream_id: u32, code: u64) {
        self.with_state_mut(|s| s.record_event_at_enable(stream_id, code));
    }

    /// Puts a device behind the SMMU which causes events for `stream_id` without end
    /// (`C_BAD_SUBSTREAMID`), or takes it away.
    pub fn set_event_flood(&self, stream_id: Option<u32>) {
        self.with_state_mut(|s| s.set_event_flood(stream_id));
    }

    /// Returns the number of records the flooding device has caused.
    pub fn flood_count(&self) -> usize {
        self.with_state(|s| s.flood_count)
    }

    /// Returns whether, since `SMMU_CR0.SMMUEN` was last cleared, every cache has been emptied
    /// and a `CMD_SYNC` has completed after that.
    #[inline]
    pub fn drained_since_translation_stopped(&self) -> bool {
        self.with_state(|s| !s.draining)
    }

    /// Returns the first of the driver's interrupt lines which is not masked, if any.
    pub fn first_unmasked_line(&self) -> Option<u32> {
        SmmuEnv::host_interrupt_mock_select_slot(self.irq_slot);
        let gerror_irq = self.gerror_irq();
        [self.eventq_irq, gerror_irq]
            .into_iter()
            .find(|line| !SmmuEnv::host_interrupt_mock_is_masked(*line))
    }

    /// Returns the number of `CMD_SYNC`s consumed since translation last stopped.
    #[inline]
    pub fn syncs_since_translation_stopped(&self) -> usize {
        self.with_state(|s| s.syncs_since_stopped)
    }

    /// Removes the model's power.
    pub fn power_off(&self) {
        self.with_state_mut(|s| s.power_off());
    }

    /// Gives the model power again in its architectural reset state.
    pub fn power_on(&self) {
        self.with_state_mut(|s| s.power_on());
    }

    /// Returns `true` if the model has power.
    #[inline]
    pub fn is_powered(&self) -> bool {
        self.with_state(|s| s.powered)
    }

    /// Changes one of the model's ID registers, as hardware would appear to have done if it
    /// were read before it was ready, or if it were not the instance which was powered.
    pub fn corrupt_id_registers(&self) {
        self.with_state_mut(|s| s.regs.idr1 ^= 0x3);
    }

    /// Returns the offset of the first register written since the last [`SimSmmuV3::power_on`].
    #[inline]
    pub fn first_write_since_power_on(&self) -> Option<u64> {
        self.with_state(|s| s.first_write_since_power_on)
    }

    /// Returns the number of accesses made, since the last [`SimSmmuV3::power_on`], to any
    /// register other than `SMMU_GBPA` before `SMMU_GBPA` was first written with `ABORT` set.
    #[inline]
    pub fn accesses_before_safe(&self) -> usize {
        self.with_state(|s| s.accesses_before_safe)
    }

    /// Returns the number of register accesses made while the model had no power.
    #[inline]
    pub fn off_access_count(&self) -> usize {
        self.with_state(|s| s.off_access_count)
    }

    /// Puts the configuration caches and the TLB back in their unknown reset state.
    pub fn forget_cache_initialization(&self) {
        self.with_state_mut(|s| {
            s.cfg_cache_unknown = true;
            s.tlb_unknown = true;
        });
    }

    /// Returns `true` if a hazard has been recorded.
    #[inline]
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

    /// Has the hardware record an event numbered `code` for `stream_id`.
    pub fn inject_event(&self, stream_id: u32, code: u64) {
        self.with_state_mut(|s| s.inject_event(stream_id, code));
    }

    /// Returns `true` if the event queue holds no record the driver has yet to take.
    pub fn event_queue_empty(&self) -> bool {
        self.with_state(|s| s.eventq_empty())
    }

    /// Runs the driver's handler for every interrupt which is pending and unmasked, and reports
    /// which ones ran.
    ///
    /// Harnesses call this after every driver operation. It cannot be called from inside a
    /// register access: the driver may hold the locks its handler takes.
    pub fn service_pending_interrupts(&self) -> ServicedV3Interrupts {
        let mut serviced = ServicedV3Interrupts::default();
        self.activate();
        let (fire_eventq, coalesced_gerror) = self.with_state_mut(|s| {
            let vec = match s.eventq_irq_pending {
                Some(PendingIrq::Wired) => Some(self.eventq_irq),
                Some(PendingIrq::Msi(v)) => Some(v),
                None => None,
            };
            let fire = vec.filter(|&v| !SmmuEnv::host_interrupt_mock_is_masked(v));
            let mut coalesced_gerror = false;
            if let Some(v) = fire {
                s.eventq_irq_pending = None;
                if s.cfg.combined_irq {
                    // One vector serves both sources, so the same call handles any global error
                    // already pending on `v`. Clear it pre-trigger so a global error injected
                    // mid-handler is not swallowed after the handler returns.
                    let gerror_vec = match s.gerror_irq_pending {
                        Some(PendingIrq::Wired) => Some(self.eventq_irq),
                        Some(PendingIrq::Msi(gv)) => Some(gv),
                        None => None,
                    };
                    if gerror_vec == Some(v) {
                        s.gerror_irq_pending = None;
                        coalesced_gerror = true;
                    }
                }
            }
            (fire, coalesced_gerror)
        });
        if let Some(vec) = fire_eventq {
            serviced.eventq = SmmuEnv::host_interrupt_mock_trigger(vec);
            if serviced.eventq {
                if coalesced_gerror {
                    serviced.gerror = true;
                }
                self.with_state_mut(|s| {
                    if s.powered
                        && s.eventqen()
                        && !SmmuEnv::host_interrupt_mock_is_masked(vec)
                        && !s.eventq_empty()
                    {
                        // The interrupt is only raised again when the queue next goes from empty
                        // to non-empty, so a handler must not leave records behind.
                        let (prod, cons) = (s.regs.eventq_prod, s.regs.eventq_cons);
                        s.hazard(format_args!(
                            "Event queue handler returned with the queue not empty \
                             (PROD {prod:#x}, CONS {cons:#x}): no further interrupt would be \
                             raised for the remaining records"
                        ));
                    }
                });
            }
        }
        let fire_gerror = self.with_state_mut(|s| {
            if !s.powered {
                return None;
            }
            let gerror_wired = if s.cfg.combined_irq { self.eventq_irq } else { self.gerror_irq };
            let vec = match s.gerror_irq_pending {
                Some(PendingIrq::Wired) => Some(gerror_wired),
                Some(PendingIrq::Msi(v)) => Some(v),
                None => None,
            };
            let fire = vec.filter(|&v| !SmmuEnv::host_interrupt_mock_is_masked(v));
            if fire.is_some() {
                s.gerror_irq_pending = None;
            }
            fire
        });
        if let Some(vec) = fire_gerror {
            serviced.gerror |= SmmuEnv::host_interrupt_mock_trigger(vec);
        }
        // The driver's worker thread gets to run, whether or not an interrupt asked it to.
        SmmuEnv::host_run_deferred_work();
        self.deactivate();
        serviced
    }

    /// Runs the driver's handler for each of its interrupts whether or not it is pending or
    /// masked: an interrupt line of hardware without power is not a signal of anything.
    pub fn fire_spurious_interrupts(&self) {
        self.activate();
        let combined_irq = self.with_state(|s| s.cfg.combined_irq);
        let _ = SmmuEnv::host_interrupt_mock_force_trigger_handler(self.eventq_irq);
        if !combined_irq {
            let _ = SmmuEnv::host_interrupt_mock_force_trigger_handler(self.gerror_irq);
        }
        SmmuEnv::host_run_deferred_work();
        self.deactivate();
    }

    /// Makes a global error other than a command queue error active, raising the global error
    /// interrupt if it is enabled. `bit` is the error's bit number in `SMMU_GERROR`.
    pub fn inject_global_error(&self, bit: u32) {
        self.with_state_mut(|s| s.inject_global_error(bit));
    }

    /// Returns `true` if no global error is active (every one raised has been acknowledged).
    #[inline]
    pub fn global_errors_acknowledged(&self) -> bool {
        self.with_state(|s| s.regs.gerror == s.regs.gerrorn)
    }

    fn route(&self, stream_id: u32) -> Route {
        self.with_state(|s| s.route(stream_id))
    }

    /// Simulates the translation of a transaction, without recording any event.
    pub fn translate_dma(
        &self,
        stream_id: u32,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        self.with_state_mut(|s| s.translate_dma(stream_id, iova, access_perms))
    }

    /// Simulates a transaction from a device: translates it and, if it faults, records the
    /// event the hardware would. Delivers any interrupt that raises.
    pub fn device_access(
        &self,
        stream_id: u32,
        iova: u64,
        access_perms: u32,
    ) -> (DmaTranslationResult, ServicedV3Interrupts) {
        let res =
            self.with_state_mut(|s| s.device_access_latch_only(stream_id, iova, access_perms));
        let serviced = self.service_pending_interrupts();
        (res, serviced)
    }

    /// Returns the model context (context descriptor) the hardware routes `stream_id` to.
    pub fn context_for_stream(&self, stream_id: u32) -> Option<u32> {
        self.with_state(|s| s.context_for_stream(stream_id))
    }

    /// Lists the stage 1 roots of every live context.
    pub fn stage1_roots(&self, out: &mut [Stage1Root; MAX_SIM_CONTEXT_BANKS]) -> usize {
        self.with_state(|s| s.stage1_roots(out))
    }

    /// Checks the invariants that must hold whenever no driver operation is in progress.
    pub fn verify_quiescent(&self) -> bool {
        self.with_state_mut(|s| s.verify_quiescent())
    }

    /// Returns the number of commands consumed.
    #[inline]
    pub fn cmd_count(&self) -> usize {
        self.with_state(|s| s.cmd_count)
    }

    /// Returns the number of configuration invalidation commands consumed.
    #[inline]
    pub fn cfgi_count(&self) -> usize {
        self.with_state(|s| s.cfgi_count)
    }

    /// Returns the number of `CMD_SYNC`s consumed.
    #[inline]
    pub fn sync_count(&self) -> usize {
        self.with_state(|s| s.sync_count)
    }

    /// Returns the number of event records written to the event queue.
    #[inline]
    pub fn events_recorded(&self) -> usize {
        self.with_state(|s| s.events_recorded)
    }

    /// Returns the number of event records lost because the queue was disabled or full.
    #[inline]
    pub fn events_dropped(&self) -> usize {
        self.with_state(|s| s.events_dropped)
    }

    /// Returns `SMMU_CR0`.
    #[inline]
    pub fn read_cr0(&self) -> u32 {
        self.with_state(|s| s.regs.cr0)
    }

    /// Returns `SMMU_CR1`.
    #[inline]
    pub fn read_cr1(&self) -> u32 {
        self.with_state(|s| s.regs.cr1)
    }

    /// Returns `SMMU_CR2`.
    #[inline]
    pub fn read_cr2(&self) -> u32 {
        self.with_state(|s| s.regs.cr2)
    }

    /// Returns the last value written to `SMMU_GBPA` which let transactions bypass, if any.
    #[must_use]
    pub fn last_bypass_gbpa(&self) -> Option<u32> {
        self.with_state(|s| s.last_bypass_gbpa)
    }

    /// Returns `SMMU_GBPA`.
    #[inline]
    pub fn read_gbpa(&self) -> u32 {
        self.with_state(|s| s.regs.gbpa)
    }

    /// Returns `SMMU_IRQ_CTRL`.
    #[inline]
    pub fn read_irq_ctrl(&self) -> u32 {
        self.with_state(|s| s.regs.irq_ctrl)
    }

    /// Returns `(SMMU_GERROR_IRQ_CFG0, SMMU_GERROR_IRQ_CFG1, SMMU_GERROR_IRQ_CFG2)`.
    #[inline]
    pub fn read_gerror_irq_cfg(&self) -> (u64, u32, u32) {
        self.with_state(|s| {
            (s.regs.gerror_irq_cfg0, s.regs.gerror_irq_cfg1, s.regs.gerror_irq_cfg2)
        })
    }

    /// Returns `(SMMU_EVENTQ_IRQ_CFG0, SMMU_EVENTQ_IRQ_CFG1, SMMU_EVENTQ_IRQ_CFG2)`.
    #[inline]
    pub fn read_eventq_irq_cfg(&self) -> (u64, u32, u32) {
        self.with_state(|s| {
            (s.regs.eventq_irq_cfg0, s.regs.eventq_irq_cfg1, s.regs.eventq_irq_cfg2)
        })
    }

    /// Returns `SMMU_GERROR ^ SMMU_GERRORN` (currently active unacknowledged global error bits).
    #[inline]
    pub fn active_gerrors(&self) -> u32 {
        self.with_state(|s| s.regs.gerror ^ s.regs.gerrorn)
    }

    /// Returns `SMMU_STRTAB_BASE_CFG`.
    #[inline]
    pub fn read_strtab_base_cfg(&self) -> u32 {
        self.with_state(|s| s.regs.strtab_base_cfg)
    }

    /// Returns the cached stream table entry doubleword `dw` of `stream_id`, if one is cached.
    pub fn cached_ste_dw(&self, stream_id: u32, dw: usize) -> Option<u64> {
        self.with_state(|s| s.cached_ste_dw(stream_id, dw))
    }

    /// Returns doubleword `dw` of the context descriptor the hardware has cached for model
    /// context `ctx`, if one is cached.
    pub fn cached_cd_dw(&self, ctx: u32, dw: usize) -> Option<u64> {
        self.with_state(|s| s.cached_cd_dw(ctx, dw))
    }

    /// Says that the pinned memory released until the next call belongs to a pin which was
    /// leaked by the BTI owning `streams` (`(mask << 32) | id`), or `None` to end that.
    pub fn set_leaked_pin_streams(&self, streams: Option<u64>) {
        self.with_state_mut(|s| s.leaked_pin_streams = streams);
    }
}

impl SimSmmuV3State {
    fn reset_state_with_config(&mut self, cfg: SimV3Config) {
        self.cfg = cfg;
        self.regs = Regs::default();
        self.cr0_ack_polls = 0;
        self.irq_ack_polls = 0;
        self.gbpa_polls = 0;
        self.last_bypass_gbpa = None;
        self.cons_idle_left = 0;
        self.cr0_ack_seen = true;
        self.eventq_irq_pending = None;
        self.gerror_irq_pending = None;
        self.gerror_cfg_written = [false; 3];
        self.eventq_cfg_written = [false; 3];
        self.l1_cache.fill(L1Cache::default());
        self.ste_cache.fill(SteCache::default());
        self.cd_cache.fill(CdCache::default());
        self.pending_cfgi_count = 0;
        self.unsynced_cfgi_count = 0;
        self.cfgi_all_unsynced = false;
        self.flushed_asid_count = 0;
        self.flushed_all_asids = false;
        self.cfg_cache_unknown = true;
        self.tlb_unknown = true;
        self.policy = None;
        self.leaked_pin_streams = None;
        self.driver_wrote_cr0 = false;
        self.driver_enabled = false;
        self.powered = cfg.powered_at_boot;
        self.power_cycled = false;
        self.first_write_since_power_on = None;
        self.accesses_before_safe = 0;
        self.safed_since_power_on = true;
        self.off_access_count = 0;
        self.syncs_since_stopped = 0;
        for page in self.tracked.iter_mut() {
            page.kind = TRACK_NONE;
        }
        self.cmd_count = 0;
        self.cfgi_count = 0;
        self.sync_count = 0;
        self.events_recorded = 0;
        self.events_dropped = 0;
        self.draining = false;
        self.held_event_count = 0;
        self.flood_stream = None;
        self.flood_count = 0;
        self.event_at_enable = None;
        self.phys_mem.reset();
        self.stage1_tlb.reset();

        // IDR0: ST_LEVEL[28:27], STALL_MODEL[25:24], TTENDIAN[22:21], MSI[13], ASID16[12], ATS[10],
        // BTM[5], COHACC[4], TTF[3:2], S1P[1].
        let mut idr0 = ((cfg.stall_model & 0x3) << 24) | ((cfg.ttendian & 0x3) << 21);
        if cfg.two_level {
            idr0 |= 1 << 27;
        }
        if cfg.msi {
            idr0 |= 1 << 13;
        }
        if cfg.asid16 {
            idr0 |= 1 << 12;
        }
        if cfg.ats {
            idr0 |= 1 << 10;
        }
        if cfg.btm {
            idr0 |= 1 << 5;
        }
        if cfg.coherent {
            idr0 |= 1 << 4;
        }
        if cfg.aa64 {
            idr0 |= 0b10 << 2;
        }
        if cfg.s1p {
            idr0 |= 1 << 1;
        }
        self.regs.idr0 = idr0;

        // IDR1: TABLES_PRESET[30], QUEUES_PRESET[29], ATTR_TYPES_OVR[27], ATTR_PERMS_OVR[26],
        // CMDQS[25:21], EVENTQS[20:16], SIDSIZE[5:0].
        let mut idr1 =
            ((cfg.cmdqs & 0x1f) << 21) | ((cfg.eventqs & 0x1f) << 16) | (cfg.sid_bits & 0x3f);
        if cfg.tables_preset {
            idr1 |= 1 << 30;
        }
        if cfg.queues_preset {
            idr1 |= 1 << 29;
        }
        if cfg.attr_types_ovr {
            idr1 |= 1 << 27;
        }
        if cfg.attr_perms_ovr {
            idr1 |= 1 << 26;
        }
        self.regs.idr1 = idr1;

        // IDR3: RIL[10]. IDR5: GRAN4K[4], OAS[2:0]. AIDR: ArchMajorRev[7:4], ArchMinorRev[3:0].
        self.regs.idr3 = if cfg.range_inval { 1 << 10 } else { 0 };
        self.regs.idr5 = (if cfg.gran4k { 1 << 4 } else { 0 }) | (cfg.oas & 0x7);
        self.regs.aidr = ((cfg.arch_major & 0xf) << 4) | 2;

        // What a bootloader left behind, which it can only have done to an SMMU with power.
        if cfg.powered_at_boot {
            self.regs.gbpa = cfg.boot_gbpa & !GBPA_UPDATE;
            if cfg.boot_smmuen {
                self.regs.cr0 = CR0_SMMUEN;
                self.regs.cr0ack = CR0_SMMUEN;
            }
            if cfg.boot_cmdq_err {
                self.regs.gerror = GERROR_CMDQ_ERR;
            }
        }
        if cfg.msi {
            // The MSI configuration registers reset to unknown values.
            self.regs.gerror_irq_cfg0 = 0x0000_00de_ad00_0040;
            self.regs.gerror_irq_cfg1 = 0xdead_0001;
            self.regs.gerror_irq_cfg2 = 0x3f;
            self.regs.eventq_irq_cfg0 = 0x0000_00de_ad00_0080;
            self.regs.eventq_irq_cfg1 = 0xdead_0002;
            self.regs.eventq_irq_cfg2 = 0x3f;
        }
        // The queue indices reset to unknown values.
        self.regs.cmdq_prod = 0x5;
        self.regs.cmdq_cons = 0x3;
        self.regs.eventq_prod = 0x2;
        self.regs.eventq_cons = 0x6;
    }

    // ------------------------------------------------------------------
    // Hazards and small helpers
    // ------------------------------------------------------------------

    fn hazard(&mut self, args: core::fmt::Arguments<'_>) {
        self.stage1_tlb.record_hazard_fmt(args);
    }

    // Reports the SMMU being disabled, by the driver, with `SMMU_GBPA.ABORT == 0`: every stream
    // then bypasses. That is intended only while the driver brings up an SMMU whose bootloader
    // handed off streams which must keep running.
    fn check_disabled_bypass(&mut self, cause: &str) {
        let Some(policy) = self.policy else {
            return;
        };
        if self.smmuen() || !self.driver_wrote_cr0 || (self.regs.gbpa & GBPA_ABORT) != 0 {
            return;
        }
        if policy.handoff_count == 0 || self.driver_enabled || self.power_cycled {
            self.hazard(format_args!(
                "After {cause}: the SMMU is disabled with SMMU_GBPA.ABORT == 0, so every stream \
                 bypasses translation"
            ));
        }
    }

    // Translation has stopped: `SMMU_CR0.SMMUEN` was cleared, or the power went. The hardware
    // reads no structure and uses no cache entry from here on, so the model stops following
    // both. Whatever the caches held is not gone, though (a change to `SMMUEN` invalidates
    // nothing, and what a reset leaves is IMPLEMENTATION SPECIFIC), and nobody keeps it up to
    // date any more: they are unknown again, and must be emptied before the next enable.
    // With `transactions_under_way` (translation was switched off, and the hardware still has
    // power), what the TLB and walk caches held is kept, though nothing new is translated:
    // transactions which had begun may still be using it. A page one of those entries
    // translates to may only be released once the entry has been invalidated and a
    // `CMD_SYNC` has completed, like any other; and the driver, which is about to stop
    // issuing commands, must empty every cache and synchronize first (`draining`).
    fn stop_translating(&mut self, transactions_under_way: bool) {
        for slot in 0..MAX_SIM_CONTEXT_BANKS {
            if self.cd_cache[slot].live {
                self.stage1_tlb.update_cb_config(
                    &self.phys_mem,
                    slot as u32,
                    Stage1CbConfig::default(),
                );
            }
            self.cd_cache[slot].live = false;
            self.cd_cache[slot].cached = false;
            self.cd_cache[slot].pushed = [0, 0];
            self.cd_cache[slot].awaiting_asid_flush = false;
        }
        for e in self.ste_cache.iter_mut() {
            e.cached = false;
        }
        for e in self.l1_cache.iter_mut() {
            e.cached = false;
        }
        for page in self.tracked.iter_mut() {
            page.kind = TRACK_NONE;
        }
        if !transactions_under_way {
            self.stage1_tlb.discard_all_cached();
        }
        self.cfg_cache_unknown = true;
        self.tlb_unknown = true;
        self.syncs_since_stopped = 0;
    }

    fn hold_event(&mut self, stream_id: u32, code: u64) {
        assert!(self.held_event_count < MAX_HELD_EVENTS);
        self.held_events[self.held_event_count] =
            [((stream_id as u64) << 32) | (code & 0xff), 0, 0, 0];
        self.held_event_count += 1;
    }

    fn record_event_at_enable(&mut self, stream_id: u32, code: u64) {
        self.event_at_enable = Some([((stream_id as u64) << 32) | (code & 0xff), 0, 0, 0]);
    }

    fn set_event_flood(&mut self, stream_id: Option<u32>) {
        self.flood_stream = stream_id;
        self.flood_count = 0;
    }

    // The hardware writes out what it was holding, and the flooding device fills what is left
    // of the queue.
    fn release_events(&mut self) {
        for i in 0..self.held_event_count {
            let dw = self.held_events[i];
            self.record_event(dw);
        }
        self.held_event_count = 0;
        let entries = 1usize << (self.regs.eventq_base & 0x1f);
        for _ in 0..=entries {
            self.flood_one();
        }
    }

    fn flood_one(&mut self) {
        let Some(sid) = self.flood_stream else {
            return;
        };
        if !self.powered || !self.eventqen() {
            return;
        }
        let entries = 1usize << (self.regs.eventq_base & 0x1f);
        if self.flood_count > 16 * entries {
            self.flood_stream = None;
            let count = self.flood_count;
            self.hazard(format_args!(
                "The driver went on taking event records from a device which never stops ({count} \
                 so far) with the event queue still enabled: that does not end"
            ));
            return;
        }
        self.flood_count += 1;
        self.record_event([((sid as u64) << 32) | 0x08, 0, 0, 0]);
    }

    fn power_off(&mut self) {
        if !self.powered {
            return;
        }
        self.powered = false;
        self.stop_translating(false);
        self.draining = false;
        self.held_event_count = 0;
        self.eventq_irq_pending = None;
        self.gerror_irq_pending = None;
    }

    fn power_on(&mut self) {
        if self.powered {
            return;
        }
        let cfg = self.cfg;
        let ids = self.regs;
        self.regs = Regs {
            idr0: ids.idr0,
            idr1: ids.idr1,
            idr3: ids.idr3,
            idr5: ids.idr5,
            aidr: ids.aidr,
            // Reset to zero: both control registers and their acknowledgments, and the global
            // error registers.
            cr0: 0,
            cr0ack: 0,
            irq_ctrl: 0,
            irq_ctrlack: 0,
            gerror: 0,
            gerrorn: 0,
            // IMPLEMENTATION DEFINED, with `Update` clear.
            gbpa: if cfg.reset_gbpa_abort { GBPA_ABORT } else { 0 },
            // UNKNOWN, all of these. `SMMU_CR2.RECINVSID` set, bases which point at nothing of
            // the driver's, queue indices which say there is work waiting.
            cr1: 0x0000_0aaa,
            cr2: CR2_RECINVSID | 0x1,
            strtab_base: 0x0000_00de_ad10_0000,
            strtab_base_cfg: (1 << 16) | (6 << 6) | 9,
            cmdq_base: 0x0000_00de_ad20_0005,
            cmdq_prod: 0x1b,
            cmdq_cons: 0x07,
            eventq_base: 0x0000_00de_ad30_0005,
            eventq_prod: 0x09,
            eventq_cons: 0x13,
            gerror_irq_cfg0: if cfg.msi { 0x0000_00de_ad00_0040 } else { 0 },
            gerror_irq_cfg1: if cfg.msi { 0xdead_0001 } else { 0 },
            gerror_irq_cfg2: if cfg.msi { 0x3f } else { 0 },
            eventq_irq_cfg0: if cfg.msi { 0x0000_00de_ad00_0080 } else { 0 },
            eventq_irq_cfg1: if cfg.msi { 0xdead_0002 } else { 0 },
            eventq_irq_cfg2: if cfg.msi { 0x3f } else { 0 },
        };
        self.gerror_cfg_written = [false; 3];
        self.eventq_cfg_written = [false; 3];
        self.cr0_ack_polls = 0;
        self.irq_ack_polls = 0;
        self.gbpa_polls = 0;
        self.cons_idle_left = 0;
        self.cr0_ack_seen = true;
        self.pending_cfgi_count = 0;
        self.unsynced_cfgi_count = 0;
        self.cfgi_all_unsynced = false;
        self.flushed_asid_count = 0;
        self.flushed_all_asids = false;
        self.driver_wrote_cr0 = false;
        self.driver_enabled = false;
        self.powered = true;
        self.power_cycled = true;
        self.first_write_since_power_on = None;
        self.accesses_before_safe = 0;
        self.safed_since_power_on = false;
        self.stop_translating(false);
    }

    // Notes a register access for the bookkeeping above. Returns `false` if there is no
    // register to access.
    fn note_access(&mut self, offset: u64, write: Option<u64>) -> bool {
        if !self.powered {
            self.off_access_count += 1;
            self.hazard(format_args!(
                "Register {offset:#x} was {} while the SMMU had no power",
                if write.is_some() { "written" } else { "read" }
            ));
            return false;
        }
        if !self.safed_since_power_on {
            if offset != REG_GBPA {
                self.accesses_before_safe += 1;
            } else if let Some(val) = write
                && (val & u64::from(GBPA_ABORT)) != 0
            {
                self.safed_since_power_on = true;
            }
        }
        if write.is_some() && self.first_write_since_power_on.is_none() {
            self.first_write_since_power_on = Some(offset);
        }
        true
    }

    #[inline]
    fn has_hazard(&self) -> bool {
        self.stage1_tlb.has_hazard()
    }

    #[inline]
    fn smmuen(&self) -> bool {
        (self.regs.cr0 & CR0_SMMUEN) != 0
    }

    #[inline]
    fn cmdqen(&self) -> bool {
        (self.regs.cr0 & CR0_CMDQEN) != 0
    }

    #[inline]
    fn eventqen(&self) -> bool {
        (self.regs.cr0 & CR0_EVENTQEN) != 0
    }

    #[inline]
    fn cmdq_err_active(&self) -> bool {
        ((self.regs.gerror ^ self.regs.gerrorn) & GERROR_CMDQ_ERR) != 0
    }

    #[inline]
    fn poc(&self, pa: u64) -> Option<u64> {
        if self.phys_mem.is_page_allocated(pa & !(PAGE_SIZE - 1)) {
            SmmuEnv::host_pmm_read_poc_dram64(pa)
        } else {
            None
        }
    }

    fn poc_struct(&self, pa: u64) -> Option<[u64; STRUCT_DWORDS]> {
        let mut dw = [0u64; STRUCT_DWORDS];
        for (i, slot) in dw.iter_mut().enumerate() {
            *slot = self.poc(pa + (i as u64) * 8)?;
        }
        Some(dw)
    }

    #[inline]
    fn strtab_log2size(&self) -> u32 {
        self.regs.strtab_base_cfg & 0x3f
    }

    #[inline]
    fn strtab_two_level(&self) -> bool {
        ((self.regs.strtab_base_cfg >> 16) & 0x3) == 1
    }

    #[inline]
    fn strtab_base(&self) -> u64 {
        self.regs.strtab_base & STRUCT_PTR_MASK
    }

    #[inline]
    fn ste_v(dw: &[u64; STRUCT_DWORDS]) -> bool {
        (dw[0] & 1) != 0
    }

    #[inline]
    fn ste_config(dw: &[u64; STRUCT_DWORDS]) -> u64 {
        (dw[0] >> 1) & 0x7
    }

    #[inline]
    fn ste_is_stage1(dw: &[u64; STRUCT_DWORDS]) -> bool {
        Self::ste_v(dw) && Self::ste_config(dw) == 0b101
    }

    #[inline]
    fn ste_cd_pa(dw: &[u64; STRUCT_DWORDS]) -> u64 {
        dw[0] & STRUCT_PTR_MASK
    }

    // ------------------------------------------------------------------
    // Tracked pages
    // ------------------------------------------------------------------

    fn tracked_index(&self, pa: u64) -> Option<usize> {
        self.tracked.iter().position(|p| p.kind != TRACK_NONE && p.pa == pa)
    }

    // Starts following page `pa` as a page of `kind` structures, with the current point of
    // coherency contents as the baseline.
    fn track(&mut self, pa: u64, kind: u8) {
        if let Some(i) = self.tracked_index(pa) {
            if self.tracked[i].kind != kind {
                let old = self.tracked[i].kind;
                self.hazard(format_args!(
                    "Page {pa:#x} is used for two kinds of configuration structure at once \
                     (kinds {old} and {kind})"
                ));
            }
            return;
        }
        if !self.phys_mem.is_page_allocated(pa) {
            self.hazard(format_args!(
                "Configuration structure page {pa:#x} (kind {kind}) is reachable but is not \
                 allocated memory"
            ));
            return;
        }
        let Some(i) = self.tracked.iter().position(|p| p.kind == TRACK_NONE) else {
            self.hazard(format_args!(
                "Hardware model capacity exceeded: more than {MAX_SIM_TRACKED_PAGES} pages of \
                 configuration structures"
            ));
            return;
        };
        self.tracked[i].kind = kind;
        self.tracked[i].pa = pa;
        self.tracked[i].dirty.fill(0);
        for d in 0..DWORDS_PER_PAGE {
            self.tracked[i].shadow[d] =
                SmmuEnv::host_pmm_read_poc_dram64(pa + (d as u64) * 8).unwrap_or(0);
        }
    }

    // Returns the number of level 1 descriptors in the configured two-level stream table.
    fn l1_count(&self) -> usize {
        let log2size = self.strtab_log2size();
        if log2size <= 6 { 1 } else { 1usize << (log2size - 6) }
    }

    // Returns `true` if a second-level table at `leaf_pa` is reachable: the level 1 table, in
    // memory or as cached, points at it (or it is the linear table).
    fn leaf_reachable(&self, leaf_pa: u64) -> bool {
        if !self.smmuen() {
            return false;
        }
        if !self.strtab_two_level() {
            return leaf_pa == (self.strtab_base() & TABLE_PTR_MASK);
        }
        let count = self.l1_count().min(MAX_SIM_L1_DESCS);
        for i in 0..count {
            let cached = self.l1_cache[i];
            if cached.cached && (cached.val & 0x1f) != 0 && (cached.val & TABLE_PTR_MASK) == leaf_pa
            {
                return true;
            }
            if let Some(val) = self.poc(self.strtab_base() + (i as u64) * 8)
                && (val & 0x1f) != 0
                && (val & TABLE_PTR_MASK) == leaf_pa
            {
                return true;
            }
        }
        false
    }

    // Returns `true` if the context descriptor at `cd_pa` is reachable: a stream table entry,
    // as cached or as it stands in a reachable second-level table, translates through it.
    fn cd_reachable(&self, cd_pa: u64) -> bool {
        if !self.smmuen() {
            return false;
        }
        for ste in self.ste_cache.iter() {
            if ste.cached && Self::ste_is_stage1(&ste.dw) && Self::ste_cd_pa(&ste.dw) == cd_pa {
                return true;
            }
        }
        for page in self.tracked.iter() {
            if page.kind != TRACK_LEAF || !self.leaf_reachable(page.pa) {
                continue;
            }
            for s in 0..STRUCTS_PER_PAGE {
                let dw0 = page.shadow[s * STRUCT_DWORDS];
                if (dw0 & 1) != 0 && ((dw0 >> 1) & 0x7) == 0b101 && (dw0 & STRUCT_PTR_MASK) == cd_pa
                {
                    return true;
                }
            }
        }
        false
    }

    // Finds new pages of configuration structures reachable from the stream table as it stands
    // in memory, and starts following them.
    fn rescan_reachable(&mut self) {
        if !self.smmuen() || self.strtab_base() == 0 {
            return;
        }
        let base = self.strtab_base();
        if self.strtab_two_level() {
            let count = self.l1_count();
            if count > MAX_SIM_L1_DESCS {
                self.hazard(format_args!(
                    "Hardware model capacity exceeded: level 1 stream table of {count} descriptors"
                ));
                return;
            }
            self.track(base & TABLE_PTR_MASK, TRACK_L1);
            for i in 0..count {
                if let Some(val) = self.poc(base + (i as u64) * 8)
                    && (val & 0x1f) != 0
                {
                    self.track(val & TABLE_PTR_MASK, TRACK_LEAF);
                }
            }
        } else {
            self.track(base & TABLE_PTR_MASK, TRACK_LEAF);
        }
        for t in 0..MAX_SIM_TRACKED_PAGES {
            if self.tracked[t].kind != TRACK_LEAF {
                continue;
            }
            for s in 0..STRUCTS_PER_PAGE {
                let dw0 = self.tracked[t].shadow[s * STRUCT_DWORDS];
                if (dw0 & 1) != 0 && ((dw0 >> 1) & 0x7) == 0b101 {
                    self.track(dw0 & TABLE_PTR_MASK, TRACK_CD);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Configuration cache
    // ------------------------------------------------------------------

    fn ste_cache_index(&self, sid: u32) -> Option<usize> {
        self.ste_cache.iter().position(|e| e.cached && e.sid == sid)
    }

    fn cd_slot_for(&mut self, cd_pa: u64) -> Option<usize> {
        if let Some(i) = self.cd_cache.iter().position(|c| c.pa == cd_pa) {
            return Some(i);
        }
        let free = self.cd_cache.iter().position(|c| c.pa == 0);
        match free {
            Some(i) => {
                self.cd_cache[i].pa = cd_pa;
                Some(i)
            }
            None => {
                self.hazard(format_args!(
                    "Hardware model capacity exceeded: more than {MAX_SIM_CONTEXT_BANKS} distinct \
                     context descriptors"
                ));
                None
            }
        }
    }

    // Caches the stream table entry of `sid` from memory at `ste_pa`, unless one is cached.
    fn load_ste(&mut self, sid: u32, ste_pa: u64) {
        if self.ste_cache_index(sid).is_some() {
            return;
        }
        let Some(dw) = self.poc_struct(ste_pa) else {
            self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} at {ste_pa:#x} is reachable but is not \
                 allocated memory"
            ));
            return;
        };
        let Some(slot) = self.ste_cache.iter().position(|e| !e.cached) else {
            self.hazard(format_args!(
                "Hardware model capacity exceeded: more than {MAX_SIM_STES} reachable stream table \
                 entries"
            ));
            return;
        };
        self.ste_cache[slot] = SteCache { cached: true, sid, dw };
        self.validate_ste(sid, &dw);
    }

    // Reports what is wrong with stream table entry value `dw` of `sid`, which the hardware has
    // read or could read.
    fn validate_ste(&mut self, sid: u32, dw: &[u64; STRUCT_DWORDS]) {
        if !Self::ste_v(dw) {
            // The driver keeps every reachable entry valid (abort, bypass or stage 1). An
            // invalid one records C_BAD_STE for any transaction on the stream.
            self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} was reachable while invalid (V == 0, \
                 doubleword 0 {:#x}): a transaction would record C_BAD_STE",
                dw[0]
            ));
            return;
        }
        // INSTCFG[115:114] and PRIVCFG[113:112] are reserved without ATTR_PERMS_OVR.
        if !self.cfg.attr_perms_ovr && ((dw[1] >> 48) & 0xf) != 0 {
            self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} sets INSTCFG/PRIVCFG ({:#b}), which are \
                 reserved without SMMU_IDR1.ATTR_PERMS_OVR",
                (dw[1] >> 48) & 0xf
            ));
        }
        // MemAttr[99:96], MTCFG[100], ALLOCCFG[104:101], and SHCFG[109:108]
        // (dw[1] bits [35:32], [36], [40:37], [45:44]) are RES0 without
        // SMMU_IDR1.ATTR_TYPES_OVR (IHI 0070H.a section 5.2).
        const STE_DW1_ATTR_TYPES_MASK: u64 = (0x1ff << 32) | (0x3 << 44);
        if !self.cfg.attr_types_ovr && (dw[1] & STE_DW1_ATTR_TYPES_MASK) != 0 {
            self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} sets MemAttr/MTCFG/ALLOCCFG/SHCFG \
                 (doubleword 1 {:#x}), which are reserved without SMMU_IDR1.ATTR_TYPES_OVR",
                dw[1]
            ));
        }
        if Self::ste_config(dw) == 0b100
            && let Some(policy) = self.policy
            && policy.enforced
            && !policy.is_handoff(sid)
        {
            self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} bypasses translation (Config 0b100) in \
                 enforced mode, and is not a handoff stream"
            ));
        }
        match Self::ste_config(dw) {
            0b001..=0b011 => self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} was reachable with a reserved Config \
                 ({:#b}, doubleword 0 {:#x}): it was never initialized",
                Self::ste_config(dw),
                dw[0]
            )),
            0b110 | 0b111 => self.hazard(format_args!(
                "Stream table entry of StreamID {sid:#x} enables stage 2 (Config {:#b}), which \
                 this driver never uses",
                Self::ste_config(dw)
            )),
            0b101 => {
                // S1Fmt[5:4] and S1CDMax[63:59] must both be zero: one context descriptor.
                if ((dw[0] >> 4) & 0x3) != 0 || (dw[0] >> 59) != 0 {
                    self.hazard(format_args!(
                        "Stream table entry of StreamID {sid:#x} uses a context descriptor table \
                         (doubleword 0 {:#x}), which the model does not implement",
                        dw[0]
                    ));
                }
                // S1STALLD[91] may be set only where both fault models are implemented
                // (`SMMU_IDR0.STALL_MODEL == 0b00`); anywhere else the entry is ILLEGAL. Where
                // it may be set, the driver, which handles no stalled transaction, sets it.
                let s1stalld = ((dw[1] >> 27) & 0x1) != 0;
                let stall_model = self.cfg.stall_model & 0x3;
                if s1stalld && stall_model != 0b00 {
                    self.hazard(format_args!(
                        "Stream table entry of StreamID {sid:#x} sets S1STALLD with \
                         SMMU_IDR0.STALL_MODEL {stall_model:#b}: the entry is ILLEGAL, and every \
                         transaction records C_BAD_STE"
                    ));
                }
                if !s1stalld && stall_model == 0b00 {
                    self.hazard(format_args!(
                        "Stream table entry of StreamID {sid:#x} leaves S1STALLD clear on hardware \
                         which implements both fault models: the driver disables stalling wherever \
                         it can"
                    ));
                }
                // STRW[95:94] must select the Non-secure EL1 regime.
                if ((dw[1] >> 30) & 0x3) != 0 {
                    self.hazard(format_args!(
                        "Stream table entry of StreamID {sid:#x} has STRW {:#b} (not NS-EL1)",
                        (dw[1] >> 30) & 0x3
                    ));
                }
                // S2VMID[143:128] tags stage 1 TLB entries where stage 2 is implemented. The
                // driver invalidates with VMID 0.
                if (dw[2] & 0xffff) != 0 {
                    self.hazard(format_args!(
                        "Stream table entry of StreamID {sid:#x} has a non-zero S2VMID"
                    ));
                }
            }
            _ => {}
        }
    }

    // Caches the context descriptor in model context `slot` from memory, unless it is cached.
    fn load_cd(&mut self, slot: usize, sid: u32) {
        if self.cd_cache[slot].cached {
            return;
        }
        let cd_pa = self.cd_cache[slot].pa;
        let Some(dw) = self.poc_struct(cd_pa) else {
            self.hazard(format_args!(
                "Context descriptor at {cd_pa:#x} (StreamID {sid:#x}) is reachable but is not \
                 allocated memory"
            ));
            return;
        };
        self.cd_cache[slot].cached = true;
        self.cd_cache[slot].dw = dw;
        // V is bit 31.
        if (dw[0] & (1 << 31)) == 0 {
            self.hazard(format_args!(
                "Context descriptor at {cd_pa:#x} was reachable from StreamID {sid:#x} while \
                 invalid (doubleword 0 {:#x}): a transaction would record C_BAD_CD",
                dw[0]
            ));
        }
    }

    // Hands the cached context descriptor in `slot` to the stage 1 model, if it changed.
    fn push_cd(&mut self, slot: usize) {
        let cd = self.cd_cache[slot];
        if cd.live && cd.pushed == [cd.dw[0], cd.dw[1]] {
            return;
        }
        let dw0 = cd.dw[0];
        let asid = (dw0 >> 48) as u16;
        if !self.cfg.asid16 && asid > 0xff {
            self.hazard(format_args!(
                "Context descriptor at {:#x} uses ASID {asid:#x}, but only 8-bit ASIDs are \
                 implemented",
                cd.pa
            ));
        }
        // S (bit 44) must be clear: the driver never stalls, and the model has no stall model.
        if (dw0 & (1 << 44)) != 0 {
            self.hazard(format_args!(
                "Context descriptor at {:#x} enables stalling (CD.S), which the model does not \
                 implement",
                cd.pa
            ));
        }
        // ENDI (bit 15), AFFD (35), WXN (36), UWXN (37), TBI0/1 (38, 39), PAN (40) must be clear
        // for the permission model in `SimStage1TlbAndPwc` to hold.
        const UNMODELLED: u64 = (1 << 15) | (0x3f << 35);
        if (dw0 & UNMODELLED) != 0 {
            self.hazard(format_args!(
                "Context descriptor at {:#x} sets fields the model does not implement (doubleword \
                 0 {dw0:#x})",
                cd.pa
            ));
        }
        // IPS is CD[34:32], an output address size encoding.
        let out_bits = match (dw0 >> 32) & 0x7 {
            0 => 32,
            1 => 36,
            2 => 40,
            3 => 42,
            4 => 44,
            5 => 48,
            _ => 52,
        };
        let config = Stage1CbConfig {
            enabled: (dw0 & (1 << 31)) != 0,
            va64: (dw0 & (1 << 41)) != 0,
            epd0: (dw0 & (1 << 14)) != 0,
            // TTB0 is CD[119:68]: address bits [55:4] in doubleword 1.
            ttbr0_paddr: cd.dw[1] & TABLE_PTR_MASK & ((1 << 48) - 1),
            vmid: 0,
            asid,
            t0sz: (dw0 & 0x3f) as u32,
            tg0: ((dw0 >> 6) & 0x3) as u32,
            epd1: (dw0 & (1 << 30)) != 0,
            t1sz: ((dw0 >> 16) & 0x3f) as u32,
            ha: (dw0 & (1 << 43)) != 0,
            hd: (dw0 & (1 << 42)) != 0,
            output_addr_bits: Some(out_bits),
            track_disabled_root: false,
        };
        if !cd.live {
            // An ASID may only come back into use once every TLB entry from its previous use
            // is gone, whichever context descriptor slot it was used in.
            for other in 0..MAX_SIM_CONTEXT_BANKS {
                let prev = self.cd_cache[other];
                if prev.awaiting_asid_flush && prev.flush_asid == asid {
                    self.hazard(format_args!(
                        "ASID {asid:#x} brought back into use by the context descriptor at {:#x} \
                         before the TLB entries from its previous use (context descriptor \
                         at {:#x}) were invalidated",
                        cd.pa, prev.pa
                    ));
                }
            }
        }
        self.stage1_tlb.update_cb_config(&self.phys_mem, slot as u32, config);
        self.cd_cache[slot].flush_asid = asid;
        self.cd_cache[slot].live = true;
        self.cd_cache[slot].pushed = [cd.dw[0], cd.dw[1]];
    }

    // Caches everything reachable which is not cached, and retires contexts nothing refers to.
    fn refill_caches(&mut self) {
        if !self.smmuen() || self.strtab_base() == 0 {
            return;
        }
        let base = self.strtab_base();
        let log2size = self.strtab_log2size();
        if self.strtab_two_level() {
            let split = (self.regs.strtab_base_cfg >> 6) & 0x1f;
            if split != 6 {
                self.hazard(format_args!(
                    "Stream table SPLIT is {split}; the model only implements 6"
                ));
                return;
            }
            let count = self.l1_count().min(MAX_SIM_L1_DESCS);
            for i in 0..count {
                if !self.l1_cache[i].cached {
                    let Some(val) = self.poc(base + (i as u64) * 8) else {
                        self.hazard(format_args!(
                            "Level 1 stream table descriptor {i} at {:#x} is reachable but is not \
                             allocated memory",
                            base + (i as u64) * 8
                        ));
                        continue;
                    };
                    self.l1_cache[i] = L1Cache { cached: true, val };
                }
                let val = self.l1_cache[i].val;
                let span = val & 0x1f;
                if span == 0 {
                    continue;
                }
                if span != 7 {
                    self.hazard(format_args!(
                        "Level 1 stream table descriptor {i} has Span {span}; the model only \
                         implements full second-level tables (Span 7)"
                    ));
                    continue;
                }
                let leaf = val & TABLE_PTR_MASK;
                for j in 0..STRUCTS_PER_PAGE {
                    let sid = ((i * STRUCTS_PER_PAGE) + j) as u32;
                    if (sid >> log2size) == 0 {
                        self.load_ste(sid, leaf + (j as u64) * 64);
                    }
                }
            }
        } else {
            if log2size > 6 {
                self.hazard(format_args!(
                    "Linear stream table of 2^{log2size} entries; the model only implements up to \
                     64"
                ));
                return;
            }
            for sid in 0..(1u32 << log2size) {
                self.load_ste(sid, base + (sid as u64) * 64);
            }
        }

        // Context descriptors reachable from cached stream table entries.
        let mut referenced = [false; MAX_SIM_CONTEXT_BANKS];
        for i in 0..MAX_SIM_STES {
            let ste = self.ste_cache[i];
            if !ste.cached || !Self::ste_is_stage1(&ste.dw) {
                continue;
            }
            if let Some(slot) = self.cd_slot_for(Self::ste_cd_pa(&ste.dw)) {
                referenced[slot] = true;
                self.load_cd(slot, ste.sid);
                self.push_cd(slot);
            }
        }
        for (slot, &used) in referenced.iter().enumerate() {
            if !used && (self.cd_cache[slot].cached || self.cd_cache[slot].live) {
                self.cd_cache[slot].cached = false;
                if self.cd_cache[slot].live {
                    self.cd_cache[slot].live = false;
                    // Until now, transactions could have been translated through this context,
                    // adding TLB entries under its ASID. Those must be invalidated by a command
                    // issued from here on.
                    self.cd_cache[slot].awaiting_asid_flush = true;
                    self.stage1_tlb.update_cb_config(
                        &self.phys_mem,
                        slot as u32,
                        Stage1CbConfig::default(),
                    );
                }
            }
        }
    }

    fn clear_dirty_for_struct(&mut self, pa: u64) {
        if let Some(t) = self.tracked_index(pa & !(PAGE_SIZE - 1)) {
            let s = ((pa & (PAGE_SIZE - 1)) / 64) as usize;
            self.tracked[t].dirty[s] = 0;
        }
    }

    // Drops what is cached for `sid`: its stream table entry and the context descriptor that
    // entry reached.
    fn invalidate_sid(&mut self, sid: u32, leaf: bool) {
        if let Some(i) = self.ste_cache_index(sid) {
            let dw = self.ste_cache[i].dw;
            self.ste_cache[i].cached = false;
            if Self::ste_is_stage1(&dw)
                && let Some(slot) = self.cd_cache.iter().position(|c| c.pa == Self::ste_cd_pa(&dw))
            {
                self.cd_cache[slot].cached = false;
                self.clear_dirty_for_struct(Self::ste_cd_pa(&dw));
            }
        }
        // The entry's own dirty state, and that of the context descriptor memory now points at.
        if let Some(ste_pa) = self.ste_pa_in_memory(sid) {
            self.clear_dirty_for_struct(ste_pa);
            if let Some(dw) = self.poc_struct(ste_pa)
                && Self::ste_is_stage1(&dw)
            {
                let cd_pa = Self::ste_cd_pa(&dw);
                if let Some(slot) = self.cd_cache.iter().position(|c| c.pa == cd_pa) {
                    self.cd_cache[slot].cached = false;
                }
                self.clear_dirty_for_struct(cd_pa);
            }
        }
        if !leaf && self.strtab_two_level() {
            let i = (sid >> 6) as usize;
            if i < MAX_SIM_L1_DESCS {
                self.l1_cache[i].cached = false;
            }
        }
    }

    // Returns where the stream table, as it stands in memory, keeps the entry of `sid`.
    fn ste_pa_in_memory(&self, sid: u32) -> Option<u64> {
        if (sid >> self.strtab_log2size()) != 0 {
            return None;
        }
        if !self.strtab_two_level() {
            return Some(self.strtab_base() + (sid as u64) * 64);
        }
        let l1 = self.poc(self.strtab_base() + ((sid >> 6) as u64) * 8)?;
        if (l1 & 0x1f) == 0 {
            return None;
        }
        Some((l1 & TABLE_PTR_MASK) + ((sid & 0x3f) as u64) * 64)
    }

    fn apply_pending_cfgi(&mut self, synced: bool) {
        for p in 0..self.pending_cfgi_count {
            let pending = self.pending_cfgi[p];
            if pending.all {
                if synced {
                    self.cfg_cache_unknown = false;
                    self.cfgi_all_unsynced = false;
                } else {
                    self.cfgi_all_unsynced = true;
                }
                self.l1_cache.fill(L1Cache::default());
                for e in self.ste_cache.iter_mut() {
                    e.cached = false;
                }
                for c in self.cd_cache.iter_mut() {
                    c.cached = false;
                }
                for t in self.tracked.iter_mut() {
                    t.dirty.fill(0);
                }
                continue;
            }
            let first = pending.sid & !((1u32 << pending.range_bits).wrapping_sub(1));
            let count = 1u64 << pending.range_bits;
            for off in 0..count.min(MAX_SIM_STES as u64 * 4) {
                self.invalidate_sid(first.wrapping_add(off as u32), pending.leaf);
            }
        }
        self.pending_cfgi_count = 0;
    }

    fn queue_cfgi(&mut self, pending: PendingCfgi) {
        self.cfgi_count += 1;
        if self.unsynced_cfgi_count >= MAX_SIM_PENDING_CFGI
            || self.pending_cfgi_count >= MAX_SIM_PENDING_CFGI
        {
            self.hazard(format_args!(
                "Hardware model capacity exceeded: more than {MAX_SIM_PENDING_CFGI} configuration \
                 invalidations without a CMD_SYNC"
            ));
            return;
        }
        self.unsynced_cfgi_count += 1;
        self.pending_cfgi[self.pending_cfgi_count] = pending;
        self.pending_cfgi_count += 1;
        if self.cfg.eager_cmds {
            // This hardware also acts on a command as soon as it consumes it, and goes straight
            // back to caching whatever memory holds at that moment; completion is still only
            // architecturally guaranteed once a `CMD_SYNC` is consumed.
            self.apply_pending_cfgi(false);
            self.rescan_reachable();
            self.refill_caches();
        }
    }

    // ------------------------------------------------------------------
    // Command queue consumer
    // ------------------------------------------------------------------

    #[inline]
    fn cmdq_log2size(&self) -> u32 {
        (self.regs.cmdq_base & 0x1f) as u32
    }

    #[inline]
    fn cmdq_wrap_mask(&self) -> u32 {
        (2u32 << self.cmdq_log2size()) - 1
    }

    fn cmdq_entry_pa(&self, index: u32) -> u64 {
        let idx = index & ((1u32 << self.cmdq_log2size()) - 1);
        (self.regs.cmdq_base & BASE_ADDR_MASK) + (idx as u64) * 16
    }

    // Raises a command queue error, leaving the consumer index at the offending command.
    fn raise_cmdq_error(&mut self, code: u32) {
        self.regs.cmdq_cons = (self.regs.cmdq_cons & 0x000f_ffff) | (code << 24);
        self.regs.gerror ^= GERROR_CMDQ_ERR;
        if (self.regs.irq_ctrl & IRQ_CTRL_GERROR) != 0 {
            self.raise_gerror_irq();
        }
    }

    // Consumes up to `max` commands.
    fn consume_commands(&mut self, max: u32) {
        let mut done = 0;
        while done < max
            && self.cmdqen()
            && !self.cmdq_err_active()
            && (self.regs.cmdq_cons & 0x000f_ffff) != self.regs.cmdq_prod
        {
            let rd = self.regs.cmdq_cons & 0x000f_ffff;
            let pa = self.cmdq_entry_pa(rd);
            let (Some(dw0), Some(dw1)) = (self.poc(pa), self.poc(pa + 8)) else {
                // The queue is not in memory the SMMU can read: CERROR_ABT.
                self.raise_cmdq_error(2);
                return;
            };
            self.cmd_count += 1;
            let opcode = dw0 & 0xff;
            let sid = (dw0 >> 32) as u32;
            let asid = (dw0 >> 48) as u16;
            let vmid = ((dw0 >> 32) & 0xffff) as u16;
            match opcode {
                OP_CFGI_STE => {
                    if (u64::from(sid) >> self.cfg.sid_bits) != 0 {
                        let bits = self.cfg.sid_bits;
                        self.hazard(format_args!(
                            "CMD_CFGI_STE for StreamID {sid:#x}, which is out of range \
                             (SMMU_IDR1.SIDSIZE {bits}): what the command does is CONSTRAINED \
                             UNPREDICTABLE"
                        ));
                    }
                    self.queue_cfgi(PendingCfgi {
                        all: false,
                        sid,
                        range_bits: 0,
                        leaf: (dw1 & 1) != 0,
                    });
                }
                OP_CFGI_STE_RANGE => {
                    let range = (dw1 & 0x1f) as u32;
                    self.queue_cfgi(PendingCfgi {
                        all: range == 31,
                        sid,
                        range_bits: range + 1,
                        leaf: false,
                    });
                }
                OP_CFGI_CD | OP_CFGI_CD_ALL => {
                    // Invalidates only the context descriptors cached through the StreamID.
                    // The model keeps one cache per context descriptor, reached through the
                    // stream table entry, so treat it as the entry's invalidation would be.
                    self.queue_cfgi(PendingCfgi { all: false, sid, range_bits: 0, leaf: true });
                }
                OP_TLBI_NH_ALL | OP_TLBI_NSNH_ALL => {
                    self.stage1_tlb.queue_inval_all(INVAL_SCOPE);
                    self.flushed_all_asids = true;
                }
                OP_TLBI_NH_ASID => {
                    if vmid != 0 {
                        self.hazard(format_args!(
                            "CMD_TLBI_NH_ASID with VMID {vmid:#x}: every stream uses VMID 0"
                        ));
                    }
                    self.stage1_tlb.queue_inval_asid(INVAL_SCOPE, 0, asid);
                    if self.flushed_asid_count < MAX_SIM_FLUSHED_ASIDS {
                        self.flushed_asids[self.flushed_asid_count] = asid;
                        self.flushed_asid_count += 1;
                    } else {
                        self.hazard(format_args!(
                            "Hardware model capacity exceeded: more than {MAX_SIM_FLUSHED_ASIDS} \
                             by-ASID invalidations without a CMD_SYNC"
                        ));
                    }
                }
                OP_TLBI_NH_VA => {
                    if vmid != 0 {
                        self.hazard(format_args!(
                            "CMD_TLBI_NH_VA with VMID {vmid:#x}: every stream uses VMID 0"
                        ));
                    }
                    // Address[63:12] is at command bits [127:76], Leaf at bit 64, TTL at
                    // [73:72], TG at [75:74], NUM at [16:12] and SCALE at [24:20].
                    let addr = dw1 & !0xfff;
                    let leaf = (dw1 & 1) != 0;
                    let ttl = (dw1 >> 8) & 0x3;
                    let tg = (dw1 >> 10) & 0x3;
                    let num = (dw0 >> 12) & 0x1f;
                    let scale = (dw0 >> 20) & 0x1f;
                    let pages = if tg == 0 {
                        if num != 0 || scale != 0 || ttl != 0 {
                            self.hazard(format_args!(
                                "CMD_TLBI_NH_VA sets NUM/SCALE/TTL with TG == 0 \
                                 (doublewords {dw0:#x} {dw1:#x})"
                            ));
                        }
                        1
                    } else if !self.cfg.range_inval || tg != 1 {
                        // Range invalidation is not implemented (the fields are RES0), or the
                        // granule is not the 4 KiB one the tables use.
                        self.raise_cmdq_error(1);
                        return;
                    } else if num == 0 && scale == 0 && ttl == 0 {
                        // A reserved combination: a range of one granule with no level hint.
                        self.raise_cmdq_error(1);
                        return;
                    } else {
                        if ttl != 0 {
                            self.hazard(format_args!(
                                "CMD_TLBI_NH_VA with a TTL hint ({ttl}), which the model does not \
                                 implement"
                            ));
                        }
                        (num + 1) << scale
                    };
                    self.stage1_tlb.queue_inval_va_range(INVAL_SCOPE, 0, asid, addr, pages, leaf);
                }
                OP_SYNC => {
                    // CS[13:12] must be SIG_NONE: the model has no MSI or event signal.
                    if ((dw0 >> 12) & 0x3) != 0 {
                        self.hazard(format_args!(
                            "CMD_SYNC with a completion signal (CS {}), which the model does not \
                             implement",
                            (dw0 >> 12) & 0x3
                        ));
                    }
                    // The by-ASID invalidations completed by this CMD_SYNC cover contexts
                    // which had already been retired when they were issued. A context retired
                    // by this same CMD_SYNC (below, as its stream table entries are forgotten)
                    // is not covered: it could still be used after those commands ran.
                    for slot in 0..MAX_SIM_CONTEXT_BANKS {
                        let cd = self.cd_cache[slot];
                        if cd.awaiting_asid_flush
                            && (self.flushed_all_asids
                                || self.flushed_asids[..self.flushed_asid_count]
                                    .contains(&cd.flush_asid))
                        {
                            self.cd_cache[slot].awaiting_asid_flush = false;
                        }
                    }
                    if self.flushed_all_asids {
                        self.tlb_unknown = false;
                    }
                    self.flushed_asid_count = 0;
                    self.flushed_all_asids = false;
                    self.apply_pending_cfgi(true);
                    if self.cfgi_all_unsynced {
                        self.cfg_cache_unknown = false;
                        self.cfgi_all_unsynced = false;
                    }
                    self.unsynced_cfgi_count = 0;
                    self.stage1_tlb.begin_sync(SyncScope::All);
                    self.stage1_tlb.complete_sync(&self.phys_mem, SyncScope::All);
                    self.sync_count += 1;
                    self.syncs_since_stopped += 1;
                    self.rescan_reachable();
                    self.refill_caches();
                    if !self.cfg_cache_unknown && !self.tlb_unknown {
                        self.draining = false;
                    }
                    self.release_events();
                }
                _ => {
                    self.raise_cmdq_error(1);
                    return;
                }
            }
            self.regs.cmdq_cons = (rd + 1) & self.cmdq_wrap_mask();
            done += 1;
        }
    }

    // ------------------------------------------------------------------
    // Event queue producer and interrupts
    // ------------------------------------------------------------------

    fn record_event(&mut self, dw: [u64; 4]) {
        if !self.powered || !self.eventqen() {
            self.events_dropped += 1;
            return;
        }
        let log2size = (self.regs.eventq_base & 0x1f) as u32;
        let entries = 1u32 << log2size;
        let prod = self.regs.eventq_prod & 0x000f_ffff;
        let cons = self.regs.eventq_cons & 0x000f_ffff;
        if (prod ^ cons) == entries {
            // Full: the record is lost, and the overflow flag toggles unless an overflow is
            // already waiting to be acknowledged.
            let ovflg = self.regs.eventq_prod >> 31;
            let ovack = self.regs.eventq_cons >> 31;
            if ovflg == ovack {
                self.regs.eventq_prod ^= 1 << 31;
            }
            self.events_dropped += 1;
            return;
        }
        let base = self.regs.eventq_base & BASE_ADDR_MASK;
        let pa = base + ((prod & (entries - 1)) as u64) * 32;
        for (i, &val) in dw.iter().enumerate() {
            let slot = pa + (i as u64) * 8;
            if !self.phys_mem.is_page_allocated(slot & !(PAGE_SIZE - 1))
                || !SmmuEnv::host_pmm_write_poc_dram64(slot, val)
            {
                let eventq_base = self.regs.eventq_base;
                self.hazard(format_args!(
                    "Event queue slot {slot:#x} is not allocated memory \
                     (EVENTQ_BASE {eventq_base:#x})"
                ));
                return;
            }
            if self.cfg.coherent {
                // A coherent SMMU's write is seen by the CPU at once. On the host the physmap
                // address of a page is its physical address.
                // SAFETY: `slot` was just validated to lie in an allocated page of the host PMM
                // mock, whose CPU view lives at the page's "physical" address.
                unsafe {
                    core::ptr::with_exposed_provenance_mut::<u64>(slot as usize)
                        .write_volatile(val);
                }
            }
        }
        self.events_recorded += 1;
        self.regs.eventq_prod =
            (self.regs.eventq_prod & (1 << 31)) | ((prod + 1) & ((entries << 1) - 1));
        // The interrupt is raised when the queue goes from empty to non-empty.
        if prod == cons && (self.regs.irq_ctrl & IRQ_CTRL_EVENTQ) != 0 {
            self.raise_eventq_irq();
        }
    }

    fn raise_eventq_irq(&mut self) {
        if self.cfg.msi && (self.regs.eventq_irq_cfg0 & MSI_ADDR_MASK) != 0 {
            let addr = self.regs.eventq_irq_cfg0 & MSI_ADDR_MASK;
            if Some(addr) == SmmuEnv::msi_setspi_doorbell_paddr() {
                self.eventq_irq_pending = Some(PendingIrq::Msi(self.regs.eventq_irq_cfg1));
            } else if ((self.regs.gerror ^ self.regs.gerrorn) & GERROR_MSI_EVENTQ_ABT_ERR) == 0 {
                // IHI 0070H.a section 3.18.1: aborted MSI write toggles GERROR.MSI_EVENTQ_ABT_ERR.
                self.regs.gerror ^= GERROR_MSI_EVENTQ_ABT_ERR;
                if (self.regs.irq_ctrl & IRQ_CTRL_GERROR) != 0 {
                    self.raise_gerror_irq();
                }
            }
        } else if self.cfg.wired_irqs {
            self.eventq_irq_pending = Some(PendingIrq::Wired);
        }
    }

    fn raise_gerror_irq(&mut self) {
        if self.cfg.msi && (self.regs.gerror_irq_cfg0 & MSI_ADDR_MASK) != 0 {
            let addr = self.regs.gerror_irq_cfg0 & MSI_ADDR_MASK;
            if Some(addr) == SmmuEnv::msi_setspi_doorbell_paddr() {
                self.gerror_irq_pending = Some(PendingIrq::Msi(self.regs.gerror_irq_cfg1));
            } else if ((self.regs.gerror ^ self.regs.gerrorn) & GERROR_MSI_GERROR_ABT_ERR) == 0 {
                // IHI 0070H.a section 3.18.1: aborted GERROR MSI write toggles
                // GERROR.MSI_GERROR_ABT_ERR without recursing.
                self.regs.gerror ^= GERROR_MSI_GERROR_ABT_ERR;
            }
        } else if self.cfg.wired_irqs {
            self.gerror_irq_pending = Some(PendingIrq::Wired);
        }
    }

    fn inject_event(&mut self, stream_id: u32, code: u64) {
        self.record_event([((stream_id as u64) << 32) | (code & 0xff), 0, 0, 0]);
    }

    fn eventq_empty(&self) -> bool {
        (self.regs.eventq_prod & 0x000f_ffff) == (self.regs.eventq_cons & 0x000f_ffff)
    }

    fn inject_global_error(&mut self, bit: u32) {
        self.regs.gerror ^= 1 << bit;
        if (self.regs.irq_ctrl & IRQ_CTRL_GERROR) != 0 {
            self.raise_gerror_irq();
        }
    }

    // ------------------------------------------------------------------
    // Device transactions
    // ------------------------------------------------------------------

    // Decides what the configuration, as the hardware has it cached, does with a transaction
    // from `stream_id`.
    fn route(&self, stream_id: u32) -> Route {
        if !self.powered {
            // UNPREDICTABLE (section 3.19), and not the driver's to decide. Harnesses do not
            // compare what happens here with anything.
            return Route::Abort(None);
        }
        if !self.smmuen() {
            return if (self.regs.gbpa & GBPA_ABORT) != 0 {
                Route::Abort(None)
            } else {
                Route::Bypass
            };
        }
        let bad_sid_event =
            if (self.regs.cr2 & CR2_RECINVSID) != 0 { Some(EVT_C_BAD_STREAMID) } else { None };
        if (stream_id >> self.strtab_log2size()) != 0 {
            return Route::Abort(bad_sid_event);
        }
        if self.strtab_two_level() {
            let i = (stream_id >> 6) as usize;
            if i >= MAX_SIM_L1_DESCS
                || !self.l1_cache[i].cached
                || (self.l1_cache[i].val & 0x1f) == 0
            {
                return Route::Abort(bad_sid_event);
            }
        }
        let Some(i) = self.ste_cache_index(stream_id) else {
            // Reachable entries are always cached; one which could not be loaded was reported.
            return Route::Abort(Some(EVT_C_BAD_STE));
        };
        let dw = self.ste_cache[i].dw;
        if !Self::ste_v(&dw) {
            return Route::Abort(Some(EVT_C_BAD_STE));
        }
        match Self::ste_config(&dw) {
            0b100 => Route::Bypass,
            0b101 => {
                let cd_pa = Self::ste_cd_pa(&dw);
                let Some(slot) = self.cd_cache.iter().position(|c| c.pa == cd_pa && c.cached)
                else {
                    return Route::Abort(Some(EVT_C_BAD_CD));
                };
                let cd0 = self.cd_cache[slot].dw[0];
                if (cd0 & (1 << 31)) == 0 {
                    return Route::Abort(Some(EVT_C_BAD_CD));
                }
                // PRIVCFG is STE[113:112]: 0b0x uses the incoming attribute, 0b10 forces
                // unprivileged, 0b11 forces privileged. Without ATTR_PERMS_OVR the field is
                // reserved and the incoming attribute is always used.
                let privilege = match (dw[1] >> 48) & 0x3 {
                    0b10 if self.cfg.attr_perms_ovr => AccessPrivilege::Unprivileged,
                    0b11 if self.cfg.attr_perms_ovr => AccessPrivilege::Privileged,
                    _ => AccessPrivilege::AsPresented,
                };
                // R is CD[45].
                Route::Stage1 { ctx: slot as u32, privilege, record: (cd0 & (1 << 45)) != 0 }
            }
            0b110 | 0b111 => Route::Abort(Some(EVT_C_BAD_STE)),
            // 0b000 and the reserved 0b0xx values: abort, no event.
            _ => Route::Abort(None),
        }
    }

    fn translate_dma(
        &mut self,
        stream_id: u32,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        match self.route(stream_id) {
            Route::Abort(_) => DmaTranslationResult::fault(DmaFaultType::UnmappedStream),
            Route::Bypass => DmaTranslationResult::ok(iova),
            Route::Stage1 { ctx, privilege, .. } => {
                self.stage1_tlb.translate_stage1(&self.phys_mem, ctx, iova, access_perms, privilege)
            }
        }
    }

    fn device_access_latch_only(
        &mut self,
        stream_id: u32,
        iova: u64,
        access_perms: u32,
    ) -> DmaTranslationResult {
        let route = self.route(stream_id);
        let res = self.translate_dma(stream_id, iova, access_perms);
        // Event record layout (section 7.3): event number in bits [7:0], StreamID in [63:32];
        // for translation-related faults RnW at bit 99, InD at 98, PnU at 97, and the input
        // address in bits [191:128].
        let dw0 = |code: u64| ((stream_id as u64) << 32) | code;
        let is_write = (access_perms & IOMMU_FLAG_PERM_WRITE) != 0;
        let is_exec = (access_perms & IOMMU_FLAG_PERM_EXECUTE) != 0;
        let is_read = (access_perms & IOMMU_FLAG_PERM_READ) != 0 && !is_write;
        let syndrome = (u64::from(is_read || is_exec) << 35) | (u64::from(is_exec) << 34);
        match route {
            Route::Abort(Some(code)) => self.record_event([dw0(code), 0, iova, 0]),
            Route::Abort(None) | Route::Bypass => {}
            Route::Stage1 { record, .. } => {
                let code = match res.fault {
                    DmaFaultType::TranslationFault => Some(EVT_F_TRANSLATION),
                    DmaFaultType::PermissionFault => Some(EVT_F_PERMISSION),
                    DmaFaultType::AccessFlagFault => Some(EVT_F_ACCESS),
                    DmaFaultType::AddressSizeFault => Some(EVT_F_ADDR_SIZE),
                    _ => None,
                };
                if let Some(code) = code
                    && record
                {
                    self.record_event([dw0(code), syndrome, iova, 0]);
                }
            }
        }
        res
    }

    fn context_for_stream(&self, stream_id: u32) -> Option<u32> {
        match self.route(stream_id) {
            Route::Stage1 { ctx, .. } => Some(ctx),
            _ => None,
        }
    }

    fn stage1_roots(&self, out: &mut [Stage1Root; MAX_SIM_CONTEXT_BANKS]) -> usize {
        let mut n = 0;
        for (ctx, cd) in self.cd_cache.iter().enumerate() {
            if !cd.cached {
                continue;
            }
            // V is CD[31], EPD0 is CD[14].
            out[n] = Stage1Root {
                context: ctx as u32,
                enabled: (cd.dw[0] & (1 << 31)) != 0 && (cd.dw[0] & (1 << 14)) == 0,
                asid: (cd.dw[0] >> 48) as u16,
                root_pa: cd.dw[1] & TABLE_PTR_MASK & ((1 << 48) - 1),
            };
            n += 1;
        }
        n
    }

    fn verify_quiescent(&mut self) -> bool {
        if self.cmdqen() && (self.regs.cmdq_cons & 0x000f_ffff) != self.regs.cmdq_prod {
            let (prod, cons) = (self.regs.cmdq_prod, self.regs.cmdq_cons);
            self.hazard(format_args!(
                "Commands were issued but not consumed at the end of an operation (PROD {prod:#x}, \
                 CONS {cons:#x}): their completion was not awaited"
            ));
        }
        if self.unsynced_cfgi_count != 0 {
            let n = self.unsynced_cfgi_count;
            self.hazard(format_args!(
                "{n} configuration invalidation(s) issued without a following CMD_SYNC at the end \
                 of an operation"
            ));
        }
        for slot in 0..MAX_SIM_CONTEXT_BANKS {
            let cd = self.cd_cache[slot];
            if cd.awaiting_asid_flush && self.smmuen() {
                self.hazard(format_args!(
                    "The context descriptor at {:#x} stopped being used, but the TLB entries \
                     tagged with its ASID ({:#x}) were not invalidated afterwards",
                    cd.pa, cd.flush_asid
                ));
            }
        }
        if (self.regs.gbpa & GBPA_UPDATE) != 0 {
            self.hazard(format_args!(
                "SMMU_GBPA.Update is still 1 at the end of an operation: the update was not polled to completion"
            ));
        }
        if self.smmuen() && self.policy.is_some() && (self.regs.gbpa & GBPA_ABORT) == 0 {
            self.hazard(format_args!(
                "The SMMU is enabled with SMMU_GBPA.ABORT == 0: disabling it would let every \
                 stream bypass translation"
            ));
        }
        if self.smmuen() {
            // Nothing the hardware has cached may differ from memory: that is a configuration
            // change which was never invalidated.
            for i in 0..MAX_SIM_STES {
                let ste = self.ste_cache[i];
                if !ste.cached {
                    continue;
                }
                if let Some(pa) = self.ste_pa_in_memory(ste.sid)
                    && let Some(now) = self.poc_struct(pa)
                    && now != ste.dw
                {
                    self.hazard(format_args!(
                        "Stale stream table entry cached for StreamID {:#x} at the end of an \
                         operation (cached doubleword 0 {:#x}, memory {:#x})",
                        ste.sid, ste.dw[0], now[0]
                    ));
                }
            }
            for slot in 0..MAX_SIM_CONTEXT_BANKS {
                let cd = self.cd_cache[slot];
                if !cd.cached {
                    continue;
                }
                if let Some(now) = self.poc_struct(cd.pa)
                    && now != cd.dw
                {
                    self.hazard(format_args!(
                        "Stale context descriptor cached for {:#x} at the end of an operation \
                         (cached doubleword 0 {:#x}, memory {:#x})",
                        cd.pa, cd.dw[0], now[0]
                    ));
                }
            }
            if self.strtab_two_level() {
                for i in 0..self.l1_count().min(MAX_SIM_L1_DESCS) {
                    let cached = self.l1_cache[i];
                    if cached.cached
                        && let Some(now) = self.poc(self.strtab_base() + (i as u64) * 8)
                        && now != cached.val
                    {
                        self.hazard(format_args!(
                            "Stale level 1 stream table descriptor {i} cached at the end of an \
                             operation (cached {:#x}, memory {now:#x})",
                            cached.val
                        ));
                    }
                }
            }
        }
        self.stage1_tlb.verify_quiescent(&self.phys_mem) && !self.has_hazard()
    }

    fn cached_ste_dw(&self, stream_id: u32, dw: usize) -> Option<u64> {
        self.ste_cache_index(stream_id).map(|i| self.ste_cache[i].dw[dw])
    }

    fn cached_cd_dw(&self, ctx: u32, dw: usize) -> Option<u64> {
        let cd = self.cd_cache.get(ctx as usize)?;
        cd.cached.then(|| cd.dw[dw])
    }

    // ------------------------------------------------------------------
    // Register file
    // ------------------------------------------------------------------

    fn unmodelled(&mut self, access: &str, offset: u64, val: u64) {
        self.hazard(format_args!(
            "{access} register offset {offset:#x} (value {val:#x}), which the hardware model does \
             not implement"
        ));
    }

    // Any use of an enable which the driver has not seen acknowledged is a hazard: the
    // specification only guarantees the update has taken effect once the ACK register shows it.
    fn check_cr0_acked(&mut self, what: &str) {
        if !self.cr0_ack_seen {
            let cr0 = self.regs.cr0;
            self.hazard(format_args!(
                "{what} before the last SMMU_CR0 update ({cr0:#x}) was observed in SMMU_CR0ACK"
            ));
        }
    }

    fn read32(&mut self, offset: u64) -> u32 {
        if offset >= PAGE1_OFFSET {
            return match offset - PAGE1_OFFSET {
                REG_EVENTQ_PROD => {
                    self.flood_one();
                    self.regs.eventq_prod
                }
                REG_EVENTQ_CONS => self.regs.eventq_cons,
                other => {
                    self.unmodelled("32-bit read of Page 1", other, 0);
                    0
                }
            };
        }
        match offset {
            REG_IDR0 => self.regs.idr0,
            REG_IDR1 => self.regs.idr1,
            REG_IDR2 | REG_IDR4 | REG_IIDR => 0,
            REG_IDR3 => self.regs.idr3,
            REG_IDR5 => self.regs.idr5,
            REG_AIDR => self.regs.aidr,
            REG_CR0 => self.regs.cr0,
            REG_CR0ACK => {
                if self.cr0_ack_polls > 0 {
                    self.cr0_ack_polls -= 1;
                } else {
                    self.regs.cr0ack = self.regs.cr0;
                    self.cr0_ack_seen = true;
                }
                self.regs.cr0ack
            }
            REG_CR1 => self.regs.cr1,
            REG_CR2 => self.regs.cr2,
            REG_GBPA => {
                if (self.regs.gbpa & GBPA_UPDATE) != 0 {
                    if self.gbpa_polls > 0 {
                        self.gbpa_polls -= 1;
                    } else {
                        self.regs.gbpa &= !GBPA_UPDATE;
                    }
                }
                if self.cfg.gbpa_attrs_unknown {
                    (self.regs.gbpa & !GBPA_ATTR_MASK) | GBPA_UNKNOWN_ATTRS
                } else {
                    self.regs.gbpa
                }
            }
            REG_IRQ_CTRL => self.regs.irq_ctrl,
            REG_IRQ_CTRLACK => {
                if self.irq_ack_polls > 0 {
                    self.irq_ack_polls -= 1;
                } else {
                    self.regs.irq_ctrlack = self.regs.irq_ctrl;
                }
                self.regs.irq_ctrlack
            }
            REG_GERROR => self.regs.gerror,
            REG_GERRORN => self.regs.gerrorn,
            REG_GERROR_IRQ_CFG1 if self.cfg.msi => self.regs.gerror_irq_cfg1,
            REG_GERROR_IRQ_CFG2 if self.cfg.msi => self.regs.gerror_irq_cfg2,
            REG_EVENTQ_IRQ_CFG1 if self.cfg.msi => self.regs.eventq_irq_cfg1,
            REG_EVENTQ_IRQ_CFG2 if self.cfg.msi => self.regs.eventq_irq_cfg2,
            REG_STRTAB_BASE_CFG => self.regs.strtab_base_cfg,
            REG_CMDQ_PROD => self.regs.cmdq_prod,
            REG_CMDQ_CONS => {
                if self.cons_idle_left > 0 {
                    self.cons_idle_left -= 1;
                } else {
                    let step = self.cfg.cons_step.max(1);
                    self.consume_commands(step);
                }
                self.regs.cmdq_cons
            }
            other => {
                self.unmodelled("32-bit read of", other, 0);
                0
            }
        }
    }

    fn write32(&mut self, offset: u64, val: u32) {
        if offset >= PAGE1_OFFSET {
            match offset - PAGE1_OFFSET {
                REG_EVENTQ_PROD => {
                    if self.eventqen() {
                        self.hazard(format_args!(
                            "SMMU_EVENTQ_PROD written ({val:#x}) while the event queue is enabled"
                        ));
                    }
                    self.regs.eventq_prod = val;
                }
                REG_EVENTQ_CONS => {
                    self.regs.eventq_cons = val;
                }
                other => self.unmodelled("32-bit write to Page 1", other, val as u64),
            }
            return;
        }
        match offset {
            REG_CR0 => {
                let old = self.regs.cr0;
                self.check_cr0_acked("SMMU_CR0 written again");
                let implemented = CR0_SMMUEN
                    | CR0_EVENTQEN
                    | CR0_CMDQEN
                    | if self.cfg.ats { CR0_ATSCHK } else { 0 };
                if (val & !implemented) != 0 {
                    self.hazard(format_args!(
                        "SMMU_CR0 written with fields the model does not implement ({val:#x})"
                    ));
                }
                let rising = val & !old;
                if (rising & CR0_CMDQEN) != 0
                    && !self
                        .phys_mem
                        .is_page_allocated(self.regs.cmdq_base & BASE_ADDR_MASK & !(PAGE_SIZE - 1))
                {
                    let base = self.regs.cmdq_base;
                    self.hazard(format_args!(
                        "Command queue enabled with SMMU_CMDQ_BASE ({base:#x}) not pointing at \
                         allocated memory"
                    ));
                }
                if (rising & CR0_EVENTQEN) != 0 {
                    let eventq_pa = self.regs.eventq_base & BASE_ADDR_MASK & !(PAGE_SIZE - 1);
                    if !self.phys_mem.is_page_allocated(eventq_pa) {
                        let base = self.regs.eventq_base;
                        self.hazard(format_args!(
                            "Event queue enabled with SMMU_EVENTQ_BASE ({base:#x}) not pointing at \
                             allocated memory"
                        ));
                    } else if !self.cfg.coherent {
                        if let Some((off, cpu, poc)) =
                            SmmuEnv::host_pmm_first_view_mismatch(eventq_pa)
                        {
                            self.hazard(format_args!(
                                "Event queue enabled with uncleaned CPU stores in its page ({eventq_pa:#x} +{off:#x}, CPU {cpu:#x}, memory {poc:#x}): dirty cache lines could later write back over hardware event records"
                            ));
                        }
                        // The hardware writes this page, and a non-coherent one writes only memory.
                        self.phys_mem.set_device_written_page(eventq_pa);
                    }
                }
                if (rising & (CR0_SMMUEN | CR0_EVENTQEN | CR0_CMDQEN)) != 0
                    && SmmuEnv::host_unbarriered_hw_store()
                {
                    self.hazard(format_args!(
                        "SMMU_CR0 enable written ({val:#x}) with no memory barrier since the last \
                         store or clean of hardware-visible memory"
                    ));
                }
                if (old & !val & CR0_EVENTQEN) != 0 {
                    // No record is written once this is acknowledged. Until then they are.
                    self.release_events();
                }
                self.regs.cr0 = val;
                self.cr0_ack_polls = self.cfg.ack_polls;
                self.cr0_ack_seen = val == old;
                self.driver_wrote_cr0 = true;
                if (old & !val & CR0_SMMUEN) != 0 {
                    if (self.regs.gbpa & GBPA_UPDATE) != 0 {
                        self.hazard(format_args!(
                            "SMMU_CR0.SMMUEN cleared while SMMU_GBPA.Update was still 1: the previous GBPA update was not polled to completion"
                        ));
                    }
                    self.stop_translating(true);
                    self.draining = true;
                }
                if (old & !val & CR0_SMMUEN) != 0 && (old & !val & CR0_ATSCHK) != 0 {
                    self.hazard(format_args!(
                        "SMMU_CR0 written ({val:#x}) clearing SMMUEN and ATSCHK together: each \
                         field takes effect when it likes, and with ATSCHK clear first a \
                         Translated transaction skips the stream table"
                    ));
                }
                if (val & CR0_SMMUEN) != 0 {
                    self.driver_enabled = true;
                }
                if (rising & CR0_EVENTQEN) != 0
                    && let Some(dw) = self.event_at_enable.take()
                {
                    self.record_event(dw);
                }
                self.check_disabled_bypass("a write to SMMU_CR0");
                if (rising & CR0_SMMUEN) != 0 {
                    if self.cfg.ats && (val & CR0_ATSCHK) == 0 {
                        self.hazard(format_args!(
                            "SMMU enabled with SMMU_CR0.ATSCHK == 0 on hardware with ATS: \
                             Translated transactions would skip the stream table"
                        ));
                    }
                    if self.cfg_cache_unknown {
                        self.hazard(format_args!(
                            "SMMU enabled without a completed CMD_CFGI_ALL since reset: the \
                             configuration caches hold unknown contents"
                        ));
                    }
                    if self.tlb_unknown {
                        self.hazard(format_args!(
                            "SMMU enabled without a completed all-entries TLB invalidation since \
                             reset: the TLB holds unknown contents"
                        ));
                    }
                    if !self.phys_mem.is_page_allocated(self.strtab_base() & TABLE_PTR_MASK) {
                        let base = self.regs.strtab_base;
                        self.hazard(format_args!(
                            "SMMU enabled with SMMU_STRTAB_BASE ({base:#x}) not pointing at \
                             allocated memory"
                        ));
                    }
                    if self.ste_cache.iter().any(|e| e.cached)
                        || self.l1_cache.iter().any(|e| e.cached)
                    {
                        self.hazard(format_args!(
                            "SMMU enabled with configuration still cached from before: \
                             CMD_CFGI_ALL was not issued first"
                        ));
                    }
                    self.rescan_reachable();
                    self.refill_caches();
                }
            }
            REG_CR1 => {
                if (self.regs.cr0 & (CR0_SMMUEN | CR0_EVENTQEN | CR0_CMDQEN)) != 0 {
                    let cr0 = self.regs.cr0;
                    self.hazard(format_args!(
                        "SMMU_CR1 written while enabled (CR0 {cr0:#x}); its fields are guarded by \
                         the enables"
                    ));
                }
                self.regs.cr1 = val;
            }
            REG_CR2 => {
                if self.smmuen() {
                    self.hazard(format_args!("SMMU_CR2 written while SMMUEN is set"));
                }
                if !self.cfg.btm && (val & (1 << 2)) != 0 {
                    self.hazard(format_args!(
                        "SMMU_CR2 written ({val:#x}) with PTM set while SMMU_IDR0.BTM == 0"
                    ));
                }
                self.regs.cr2 = val;
            }
            REG_GBPA => {
                if (val & GBPA_UPDATE) == 0 {
                    self.hazard(format_args!(
                        "SMMU_GBPA written without the Update bit ({val:#x}): the write has no \
                         effect"
                    ));
                    return;
                }
                if (self.regs.gbpa & GBPA_UPDATE) != 0 {
                    self.hazard(format_args!(
                        "SMMU_GBPA written while a previous update was still in progress"
                    ));
                }
                if self.cfg.gbpa_attrs_unknown
                    && (val & GBPA_ABORT) != 0
                    && (val & GBPA_ATTR_MASK) == GBPA_UNKNOWN_ATTRS
                {
                    self.hazard(format_args!(
                        "SMMU_GBPA written ({val:#x}) with the UNKNOWN values its other fields \
                         read as: the value was built from a read of the register, not chosen"
                    ));
                }
                self.regs.gbpa = val;
                if (val & GBPA_ABORT) == 0 {
                    self.last_bypass_gbpa = Some(val & !GBPA_UPDATE);
                }
                self.gbpa_polls = self.cfg.ack_polls;
                self.check_disabled_bypass("a write to SMMU_GBPA");
            }
            REG_IRQ_CTRL => {
                // An enabled interrupt source with a non-zero MSI address makes the SMMU write
                // to that address each time the interrupt is raised. Allow it only when the
                // driver explicitly programmed `CFG0..2` with the platform `SETSPI_NSR` doorbell
                // and a Device memory attribute.
                let rising = val & !self.regs.irq_ctrl;
                let doorbell = SmmuEnv::msi_setspi_doorbell_paddr();
                for (bit, what, cfg0, cfg2, written) in [
                    (
                        IRQ_CTRL_GERROR,
                        "global error",
                        self.regs.gerror_irq_cfg0,
                        self.regs.gerror_irq_cfg2,
                        self.gerror_cfg_written,
                    ),
                    (
                        IRQ_CTRL_EVENTQ,
                        "event queue",
                        self.regs.eventq_irq_cfg0,
                        self.regs.eventq_irq_cfg2,
                        self.eventq_cfg_written,
                    ),
                ] {
                    if self.cfg.msi && (rising & bit) != 0 && (cfg0 & MSI_ADDR_MASK) != 0 {
                        let addr = cfg0 & MSI_ADDR_MASK;
                        if !written[0] || Some(addr) != doorbell {
                            self.hazard(format_args!(
                                "The {what} interrupt was enabled with a non-zero MSI address \
                                 ({cfg0:#x}): the SMMU would write its MSIs to memory the driver \
                                 did not choose"
                            ));
                        } else {
                            if !written[1] || !written[2] {
                                self.hazard(format_args!(
                                    "The {what} interrupt was enabled with MSI address {addr:#x} \
                                     before CFG1 and CFG2 were programmed"
                                ));
                            }
                            if (cfg2 & MSI_CFG2_MEMATTR_MASK) > 0x3 {
                                self.hazard(format_args!(
                                    "The {what} interrupt MSI CFG2 ({cfg2:#x}) does not specify a \
                                     Device memory type for the SETSPI_NSR doorbell"
                                ));
                            }
                        }
                    }
                }
                self.regs.irq_ctrl = val;
                self.irq_ack_polls = self.cfg.ack_polls;
            }
            REG_GERRORN => {
                let was_cmdq_err = self.cmdq_err_active();
                self.regs.gerrorn = val;
                if was_cmdq_err && !self.cmdq_err_active() {
                    // Acknowledged: the error code is no longer meaningful.
                    self.regs.cmdq_cons &= 0x000f_ffff;
                }
            }
            REG_GERROR_IRQ_CFG1 if self.cfg.msi => self.write_msi_cfg1(MsiSource::Gerror, val),
            REG_GERROR_IRQ_CFG2 if self.cfg.msi => self.write_msi_cfg2(MsiSource::Gerror, val),
            REG_EVENTQ_IRQ_CFG1 if self.cfg.msi => self.write_msi_cfg1(MsiSource::Eventq, val),
            REG_EVENTQ_IRQ_CFG2 if self.cfg.msi => self.write_msi_cfg2(MsiSource::Eventq, val),
            REG_STRTAB_BASE_CFG => {
                if self.smmuen() {
                    self.hazard(format_args!(
                        "SMMU_STRTAB_BASE_CFG written ({val:#x}) while SMMUEN is set"
                    ));
                }
                self.regs.strtab_base_cfg = val;
            }
            REG_CMDQ_PROD => {
                if !self.cmdqen() {
                    self.regs.cmdq_prod = val;
                    return;
                }
                self.check_cr0_acked("SMMU_CMDQ_PROD written");
                let mask = self.cmdq_wrap_mask();
                let entries = 1u32 << self.cmdq_log2size();
                let old = self.regs.cmdq_prod;
                let cons = self.regs.cmdq_cons & 0x000f_ffff;
                let added = val.wrapping_sub(old) & mask;
                let used = old.wrapping_sub(cons) & mask;
                if (val & !mask) != 0 || used + added > entries {
                    self.hazard(format_args!(
                        "SMMU_CMDQ_PROD advanced from {old:#x} to {val:#x} with CONS {cons:#x}: \
                         more entries than the queue of {entries} has free"
                    ));
                }
                if val != old && SmmuEnv::host_unbarriered_hw_store() {
                    self.hazard(format_args!(
                        "SMMU_CMDQ_PROD written ({val:#x}) with no memory barrier since the last \
                         store or clean of hardware-visible memory: the hardware may read the \
                         queue, or what its commands are about, before those stores are there"
                    ));
                }
                // Every newly published entry must be in memory, not just in the CPU cache.
                let mut idx = old;
                while idx != (val & mask) {
                    let pa = self.cmdq_entry_pa(idx);
                    for d in 0..2u64 {
                        let mem = self.poc(pa + d * 8);
                        let cpu = SmmuEnv::host_pmm_read_cpu_cache64(pa + d * 8);
                        if mem != cpu {
                            self.hazard(format_args!(
                                "Command queue entry {idx:#x} published before it was cleaned to \
                                 the point of coherency (CPU {cpu:#x?}, memory {mem:#x?})"
                            ));
                        }
                    }
                    idx = (idx + 1) & mask;
                }
                self.regs.cmdq_prod = val & mask;
                self.cons_idle_left = self.cfg.cons_idle_polls;
                if self.cfg.eager_cmds {
                    self.consume_commands(u32::MAX);
                }
            }
            REG_CMDQ_CONS => {
                if self.cmdqen() {
                    self.hazard(format_args!(
                        "SMMU_CMDQ_CONS written ({val:#x}) while the command queue is enabled"
                    ));
                }
                self.regs.cmdq_cons = val;
            }
            other => self.unmodelled("32-bit write to", other, val as u64),
        }
    }

    fn read64(&mut self, offset: u64) -> u64 {
        match offset {
            REG_STRTAB_BASE => self.regs.strtab_base,
            REG_CMDQ_BASE => self.regs.cmdq_base,
            REG_EVENTQ_BASE => self.regs.eventq_base,
            REG_GERROR_IRQ_CFG0 if self.cfg.msi => self.regs.gerror_irq_cfg0,
            REG_EVENTQ_IRQ_CFG0 if self.cfg.msi => self.regs.eventq_irq_cfg0,
            other => {
                self.unmodelled("64-bit read of", other, 0);
                0
            }
        }
    }

    fn write64(&mut self, offset: u64, val: u64) {
        match offset {
            REG_STRTAB_BASE => {
                if self.smmuen() {
                    self.hazard(format_args!(
                        "SMMU_STRTAB_BASE written ({val:#x}) while SMMUEN is set"
                    ));
                }
                self.regs.strtab_base = val;
            }
            REG_CMDQ_BASE => {
                if self.cmdqen() {
                    self.hazard(format_args!(
                        "SMMU_CMDQ_BASE written ({val:#x}) while the command queue is enabled"
                    ));
                }
                if (val & 0x1f) as u32 > self.cfg.cmdqs {
                    let max = self.cfg.cmdqs;
                    self.hazard(format_args!(
                        "SMMU_CMDQ_BASE.LOG2SIZE ({}) exceeds SMMU_IDR1.CMDQS ({max})",
                        val & 0x1f
                    ));
                }
                self.regs.cmdq_base = val;
            }
            REG_EVENTQ_BASE => {
                if self.eventqen() {
                    self.hazard(format_args!(
                        "SMMU_EVENTQ_BASE written ({val:#x}) while the event queue is enabled"
                    ));
                }
                if (val & 0x1f) as u32 > self.cfg.eventqs {
                    let max = self.cfg.eventqs;
                    self.hazard(format_args!(
                        "SMMU_EVENTQ_BASE.LOG2SIZE ({}) exceeds SMMU_IDR1.EVENTQS ({max})",
                        val & 0x1f
                    ));
                }
                self.regs.eventq_base = val;
            }
            REG_GERROR_IRQ_CFG0 if self.cfg.msi => self.write_msi_cfg0(MsiSource::Gerror, val),
            REG_EVENTQ_IRQ_CFG0 if self.cfg.msi => self.write_msi_cfg0(MsiSource::Eventq, val),
            other => self.unmodelled("64-bit write to", other, val),
        }
    }

    fn write_msi_cfg0(&mut self, src: MsiSource, val: u64) {
        let reg = src.reg_prefix();
        let what = src.interrupt_name();
        if (self.regs.irq_ctrl & src.irq_ctrl_bit()) != 0 {
            self.hazard(format_args!(
                "{reg}_CFG0 written ({val:#x}) while the {what} interrupt is enabled"
            ));
        }
        if (val & !MSI_ADDR_MASK) != 0 {
            self.hazard(format_args!("{reg}_CFG0 written ({val:#x}) with non-zero RES0 bits"));
        }
        let oas = super::registers::oas_bits(self.cfg.oas & 0x7).unwrap_or(48);
        if val != 0 && (val >> oas) != 0 {
            self.hazard(format_args!(
                "{reg}_CFG0 written ({val:#x}) with address bits above SMMU_IDR5.OAS ({oas} bits)"
            ));
        }
        match src {
            MsiSource::Gerror => {
                self.regs.gerror_irq_cfg0 = val & MSI_ADDR_MASK;
                self.gerror_cfg_written[0] = true;
            }
            MsiSource::Eventq => {
                self.regs.eventq_irq_cfg0 = val & MSI_ADDR_MASK;
                self.eventq_cfg_written[0] = true;
            }
        }
    }

    fn write_msi_cfg1(&mut self, src: MsiSource, val: u32) {
        let reg = src.reg_prefix();
        let what = src.interrupt_name();
        if (self.regs.irq_ctrl & src.irq_ctrl_bit()) != 0 {
            self.hazard(format_args!(
                "{reg}_CFG1 written ({val:#x}) while the {what} interrupt is enabled"
            ));
        }
        match src {
            MsiSource::Gerror => {
                self.regs.gerror_irq_cfg1 = val;
                self.gerror_cfg_written[1] = true;
            }
            MsiSource::Eventq => {
                self.regs.eventq_irq_cfg1 = val;
                self.eventq_cfg_written[1] = true;
            }
        }
    }

    fn write_msi_cfg2(&mut self, src: MsiSource, val: u32) {
        let reg = src.reg_prefix();
        let what = src.interrupt_name();
        if (self.regs.irq_ctrl & src.irq_ctrl_bit()) != 0 {
            self.hazard(format_args!(
                "{reg}_CFG2 written ({val:#x}) while the {what} interrupt is enabled"
            ));
        }
        if (val & !MSI_CFG2_MASK) != 0 {
            self.hazard(format_args!("{reg}_CFG2 written ({val:#x}) with non-zero RES0 bits"));
        }
        match src {
            MsiSource::Gerror => {
                self.regs.gerror_irq_cfg2 = val & MSI_CFG2_MASK;
                self.gerror_cfg_written[2] = true;
            }
            MsiSource::Eventq => {
                self.regs.eventq_irq_cfg2 = val & MSI_CFG2_MASK;
                self.eventq_cfg_written[2] = true;
            }
        }
    }

    // ------------------------------------------------------------------
    // Memory observers
    // ------------------------------------------------------------------

    // A store into hardware-visible memory, reported before it is made.
    fn on_write(&mut self, page_pa: u64, entry_idx: u32, old_val: u64, new_val: u64, level: u32) {
        let Some(kind) = HwStructKind::from_level_code(level) else {
            // A translation table descriptor.
            self.stage1_tlb.on_pte_write(
                &self.phys_mem,
                page_pa,
                entry_idx,
                old_val,
                new_val,
                level,
            );
            return;
        };
        if !self.phys_mem.is_page_allocated(page_pa) {
            return;
        }
        // The driver must agree with the hardware about what a page holds.
        let expect = match kind {
            HwStructKind::L1StreamDesc => TRACK_L1,
            HwStructKind::StreamEntry => TRACK_LEAF,
            HwStructKind::ContextDesc => TRACK_CD,
            HwStructKind::Command => TRACK_NONE,
        };
        let tracked = self.tracked_index(page_pa).map(|t| self.tracked[t].kind);
        let is_cmdq =
            self.cmdqen() && page_pa == (self.regs.cmdq_base & BASE_ADDR_MASK & !(PAGE_SIZE - 1));
        let mismatch = match kind {
            HwStructKind::Command => tracked.is_some() || (self.cmdqen() && !is_cmdq),
            _ => is_cmdq || tracked.is_some_and(|k| k != expect),
        };
        if mismatch {
            self.hazard(format_args!(
                "Store of a {kind:?} doubleword to page {page_pa:#x}, which the hardware reads as \
                 something else (tracked kind {tracked:?}, command queue {is_cmdq})"
            ));
        }
        self.check_struct_store(kind, page_pa, entry_idx as usize, old_val, new_val);
    }

    // Returns the structure at `pa` as the CPU currently has it, cleaned or not.
    fn cpu_struct(&self, pa: u64) -> Option<[u64; STRUCT_DWORDS]> {
        let mut dw = [0u64; STRUCT_DWORDS];
        for (i, slot) in dw.iter_mut().enumerate() {
            *slot = SmmuEnv::host_pmm_read_cpu_cache64(pa + (i as u64) * 8)?;
        }
        Some(dw)
    }

    // Returns the StreamID of the first entry of the second-level table at `leaf_pa`.
    fn leaf_base_sid(&self, leaf_pa: u64) -> Option<u32> {
        if !self.strtab_two_level() {
            return (leaf_pa == (self.strtab_base() & TABLE_PTR_MASK)).then_some(0);
        }
        (0..self.l1_count().min(MAX_SIM_L1_DESCS)).find_map(|i| {
            let cached = self.l1_cache[i];
            let in_memory = self.poc(self.strtab_base() + (i as u64) * 8).unwrap_or(0);
            let points = |val: u64| (val & 0x1f) != 0 && (val & TABLE_PTR_MASK) == leaf_pa;
            ((cached.cached && points(cached.val)) || points(in_memory))
                .then_some((i * STRUCTS_PER_PAGE) as u32)
        })
    }

    // A store into a configuration structure is about to be made. Whether or not it is ever
    // cleaned, the hardware may read it at once: a coherent SMMU reads what the CPU wrote, and a
    // dirty cache line may be written back at any moment. So the value being stored, together
    // with the rest of the structure as the CPU has it, is checked as something the hardware
    // could load right now.
    fn check_struct_store(
        &mut self,
        kind: HwStructKind,
        page_pa: u64,
        dword: usize,
        cpu_old: u64,
        new_val: u64,
    ) {
        if !self.smmuen() || dword >= DWORDS_PER_PAGE || new_val == cpu_old {
            return;
        }
        let Some(t) = self.tracked_index(page_pa) else {
            // Not a page the hardware can reach.
            return;
        };
        let shadow = self.tracked[t].shadow[dword];
        match (kind, self.tracked[t].kind) {
            (HwStructKind::L1StreamDesc, TRACK_L1) => {
                if (shadow & 0x1f) != 0 {
                    self.hazard(format_args!(
                        "Level 1 stream table descriptor {dword} changed while valid ({shadow:#x} \
                         -> {new_val:#x}): its second-level table is in use"
                    ));
                }
                if (new_val & 0x1f) == 0 {
                    return;
                }
                // Every entry of the table this makes reachable must already be fit to load,
                // in memory and as the CPU has it.
                let leaf = new_val & TABLE_PTR_MASK;
                let log2size = self.strtab_log2size();
                for j in 0..STRUCTS_PER_PAGE {
                    let sid = (dword * STRUCTS_PER_PAGE + j) as u32;
                    if (sid >> log2size) != 0 {
                        break;
                    }
                    let ste_pa = leaf + (j as u64) * 64;
                    let (cpu, mem) = (self.cpu_struct(ste_pa), self.poc_struct(ste_pa));
                    if cpu != mem || cpu.is_none() {
                        self.hazard(format_args!(
                            "Level 1 stream table descriptor {dword} stored while the entry of \
                             StreamID {sid:#x} in its second-level table at {leaf:#x} was not \
                             allocated or not cleaned"
                        ));
                        break;
                    }
                    if let Some(dw) = cpu {
                        self.validate_ste(sid, &dw);
                    }
                }
            }
            (HwStructKind::StreamEntry, TRACK_LEAF) | (HwStructKind::ContextDesc, TRACK_CD) => {
                let is_ste = kind == HwStructKind::StreamEntry;
                let s = dword / STRUCT_DWORDS;
                let d = dword % STRUCT_DWORDS;
                let struct_pa = page_pa + (s * STRUCT_DWORDS * 8) as u64;
                let reachable = if is_ste {
                    self.leaf_reachable(page_pa)
                } else {
                    self.cd_reachable(struct_pa)
                };
                if !reachable {
                    return;
                }
                let what = if is_ste { "stream table entry" } else { "context descriptor" };
                let Some(mut candidate) = self.cpu_struct(struct_pa) else {
                    return;
                };
                if cpu_old != shadow {
                    self.hazard(format_args!(
                        "Doubleword {d} of the reachable {what} at {struct_pa:#x} stored twice \
                         before being cleaned ({shadow:#x} -> {cpu_old:#x} -> {new_val:#x}): the \
                         hardware may have read the value in between"
                    ));
                } else if (self.tracked[t].dirty[s] & (1 << d)) != 0 {
                    self.hazard(format_args!(
                        "Doubleword {d} of the reachable {what} at {struct_pa:#x} changed again \
                         ({cpu_old:#x} -> {new_val:#x}) before its previous change was invalidated"
                    ));
                }
                let others_pending = (0..STRUCT_DWORDS).any(|other| {
                    other != d
                        && (candidate[other] != self.tracked[t].shadow[s * STRUCT_DWORDS + other]
                            || (self.tracked[t].dirty[s] & (1 << other)) != 0)
                });
                if others_pending {
                    self.hazard(format_args!(
                        "More than one doubleword of the reachable {what} at {struct_pa:#x} \
                         changed without an invalidation in between (doubleword {d} stored \
                         as {new_val:#x} while another change is pending): the hardware may read a \
                         mixture of old and new"
                    ));
                }
                candidate[d] = new_val;
                if !is_ste {
                    if (candidate[0] & (1 << 31)) == 0 {
                        self.hazard(format_args!(
                            "Context descriptor at {struct_pa:#x} made invalid by a store \
                             (doubleword 0 {:#x}) while a stream table entry still reaches it",
                            candidate[0]
                        ));
                    }
                    return;
                }
                let Some(sid) = self.leaf_base_sid(page_pa).map(|base| base + s as u32) else {
                    return;
                };
                self.validate_ste(sid, &candidate);
                if Self::ste_v(&candidate) && Self::ste_is_stage1(&candidate) {
                    // The context descriptor must be complete, and in memory, before anything
                    // points at it.
                    let cd_pa = Self::ste_cd_pa(&candidate);
                    let valid = |cd: Option<[u64; STRUCT_DWORDS]>| {
                        cd.is_some_and(|dw| (dw[0] & (1 << 31)) != 0)
                    };
                    let (cpu, mem) = (self.cpu_struct(cd_pa), self.poc_struct(cd_pa));
                    if !valid(cpu) || cpu != mem {
                        self.hazard(format_args!(
                            "Stream table entry of StreamID {sid:#x} stored pointing at the \
                             context descriptor at {cd_pa:#x}, which is not yet valid and cleaned \
                             (CPU doubleword 0 {:#x?}, memory {:#x?})",
                            cpu.map(|dw| dw[0]),
                            mem.map(|dw| dw[0])
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    // A range of memory was cleaned: the hardware can now read what the CPU wrote there.
    fn on_cache_clean(&mut self, page_pa: u64, offset: usize, size: usize) {
        if !self.phys_mem.is_page_allocated(page_pa) {
            return;
        }
        self.phys_mem.on_cache_clean();
        if let Some(t) = self.tracked_index(page_pa) {
            let kind = self.tracked[t].kind;
            let first = offset / 8;
            let last = (offset + size).div_ceil(8).min(DWORDS_PER_PAGE);
            for d in first..last {
                let now = SmmuEnv::host_pmm_read_poc_dram64(page_pa + (d as u64) * 8).unwrap_or(0);
                if now == self.tracked[t].shadow[d] {
                    continue;
                }
                let before = self.tracked[t].shadow[d];
                self.tracked[t].shadow[d] = now;
                // A level 1 descriptor is a whole structure in one doubleword, so it can never
                // be seen half-updated.
                if kind == TRACK_L1 {
                    continue;
                }
                let s = d / STRUCT_DWORDS;
                let struct_pa = page_pa + (s * STRUCT_DWORDS * 8) as u64;
                let reachable = if kind == TRACK_LEAF {
                    self.leaf_reachable(page_pa)
                } else {
                    self.cd_reachable(struct_pa)
                };
                if !reachable {
                    self.tracked[t].dirty[s] = 0;
                    continue;
                }
                self.tracked[t].dirty[s] |= 1 << (d % STRUCT_DWORDS);
                if self.tracked[t].dirty[s].count_ones() > 1 {
                    let what = if kind == TRACK_LEAF {
                        "stream table entry"
                    } else {
                        "context descriptor"
                    };
                    let mask = self.tracked[t].dirty[s];
                    self.hazard(format_args!(
                        "More than one doubleword of the reachable {what} at {struct_pa:#x} \
                         changed without an invalidation in between (doublewords {mask:#010b}; \
                         doubleword {} went {before:#x} -> {now:#x}): the hardware may read a \
                         mixture of old and new",
                        d % STRUCT_DWORDS
                    ));
                }
            }
        }
        self.stage1_tlb.on_cache_clean(&self.phys_mem, page_pa + (offset as u64), size);
        self.rescan_reachable();
        self.refill_caches();
    }

    fn on_page_free(&mut self, page_pa: u64) {
        if self.phys_mem.is_page_allocated(page_pa) {
            if self.cmdqen() && page_pa == (self.regs.cmdq_base & BASE_ADDR_MASK & !(PAGE_SIZE - 1))
            {
                self.hazard(format_args!(
                    "Command queue page {page_pa:#x} freed while the command queue is enabled"
                ));
            }
            if self.eventqen()
                && page_pa == (self.regs.eventq_base & BASE_ADDR_MASK & !(PAGE_SIZE - 1))
            {
                self.hazard(format_args!(
                    "Event queue page {page_pa:#x} freed while the event queue is enabled"
                ));
            }
            if self.smmuen() {
                if let Some(t) = self.tracked_index(page_pa) {
                    let kind = self.tracked[t].kind;
                    let reachable = match kind {
                        TRACK_L1 => true,
                        TRACK_LEAF => self.leaf_reachable(page_pa),
                        _ => (0..STRUCTS_PER_PAGE)
                            .any(|s| self.cd_reachable(page_pa + (s as u64) * 64)),
                    };
                    if reachable {
                        self.hazard(format_args!(
                            "Configuration structure page {page_pa:#x} (kind {kind}) freed while \
                             the hardware can still reach it"
                        ));
                    }
                }
                if self.cd_cache.iter().any(|c| c.cached && (c.pa & !(PAGE_SIZE - 1)) == page_pa) {
                    self.hazard(format_args!(
                        "Page {page_pa:#x} freed while a context descriptor in it is still cached"
                    ));
                }
            }
            if let Some(t) = self.tracked_index(page_pa) {
                self.tracked[t].kind = TRACK_NONE;
            }
        }
        self.stage1_tlb.on_page_free(&mut self.phys_mem, page_pa);
    }

    // The last pin of a page was released: nothing may still let a device reach it.
    fn on_page_unpinned(&mut self, page_pa: u64) {
        // (While `draining`, what transactions under way may still be using is what the TLB
        // model still holds, so this is also the check that nothing is released too early
        // then. It is no mistake to release, meanwhile, a page whose own invalidation and
        // `CMD_SYNC` have completed: another thread's unpin may be at exactly that point.)
        self.stage1_tlb.on_page_unpinned(page_pa);
        // A passthru BTI's streams reach all of memory until they are aborted. That is what
        // quarantine is for: a leaked pin's memory is only released once they have been, and
        // the hardware has forgotten that they bypassed.
        if let Some(set) = self.leaked_pin_streams
            && self.policy.is_some_and(|policy| !policy.enforced)
        {
            if self.draining && self.powered && self.cfg_cache_unknown {
                self.hazard(format_args!(
                    "Pinned page {page_pa:#x} of a leaked pin released while passthru streams are still draining (CMD_CFGI_ALL + CMD_SYNC incomplete)"
                ));
            }
            let (id, mask) = (set as u32, (set >> 32) as u32);
            let limit = 1u64 << self.strtab_log2size().min(32);
            let bypassing = (0..limit as u32)
                .filter(|sid| (sid & !mask) == (id & !mask))
                .find(|&sid| self.route(sid) == Route::Bypass);
            if let Some(sid) = bypassing {
                self.hazard(format_args!(
                    "Pinned page {page_pa:#x} of a leaked pin released while StreamID {sid:#x} of \
                     its BTI still bypasses translation"
                ));
            }
        }
    }
}

impl SimSmmuV3 {
    // ------------------------------------------------------------------
    // Callbacks registered with the host mocks
    // ------------------------------------------------------------------

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn mmio_read32_cb(ctx: *mut c_void, offset: u64) -> u32 {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| if s.note_access(offset, None) { s.read32(offset) } else { 0 })
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn mmio_write32_cb(ctx: *mut c_void, offset: u64, val: u32) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            if s.note_access(offset, Some(u64::from(val))) {
                s.write32(offset, val);
            }
        });
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn mmio_read64_cb(ctx: *mut c_void, offset: u64) -> u64 {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| if s.note_access(offset, None) { s.read64(offset) } else { 0 })
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn mmio_write64_cb(ctx: *mut c_void, offset: u64, val: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| {
            if s.note_access(offset, Some(val)) {
                s.write64(offset, val);
            }
        });
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn pmm_on_write_cb(
        ctx: *mut c_void,
        page_pa: u64,
        entry_idx: u32,
        old_val: u64,
        new_val: u64,
        level: u32,
    ) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| s.on_write(page_pa, entry_idx, old_val, new_val, level));
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn pmm_on_cache_clean_cb(
        ctx: *mut c_void,
        page_pa: u64,
        offset: usize,
        size: usize,
    ) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| s.on_cache_clean(page_pa, offset, size));
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn pmm_on_page_free_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| s.on_page_free(page_pa));
    }

    /// Observer of the driver's translation table page caches, registered with `host_env`.
    ///
    /// # Safety
    /// `ctx` must be non-null, properly aligned, and point to a live, pinned `SimSmmuV3`, with
    /// no overlapping reentrant borrow of its interior state.
    unsafe extern "C" fn table_cache_cb(ctx: *mut c_void, event: u32, page_pa: u64, cache: usize) {
        // SAFETY: By the `# Safety` contract above, `ctx` points to a live pinned `SimSmmuV3`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| match event {
            e if e == TableCacheEvent::Retired as u32 => {
                s.stage1_tlb.on_table_retired(page_pa, cache)
            }
            e if e == TableCacheEvent::Reused as u32 => {
                s.stage1_tlb.on_table_reused(page_pa, cache)
            }
            e if e == TableCacheEvent::Trim as u32 => s.stage1_tlb.on_table_cache_trim(cache),
            _ => unreachable!("unexpected TableCacheEvent: {event}"),
        });
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn pmm_on_page_unpinned_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| s.on_page_unpinned(page_pa));
    }

    /// # Safety
    /// `ctx` must be a valid, non-null pointer to a pinned `SimSmmuV3`.
    unsafe extern "C" fn pmm_on_page_alloc_cb(ctx: *mut c_void, page_pa: u64) {
        // SAFETY: `ctx` was registered by `SimSmmuV3::activate` and points to a pinned model.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.with_state_mut(|s| s.phys_mem.on_page_alloc(page_pa));
    }
}

impl Drop for SimSmmuV3 {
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

/// Drop guard for a PMT moved into [`InjectedV3::UnpinAndClose`] so an unfired hook still unpins
/// and closes the PMT cleanly when test hooks are cleared during teardown.
struct PendingUnpinPmtV3(Option<RefPtr<SmmuV3Pmt>>);

impl Drop for PendingUnpinPmtV3 {
    fn drop(&mut self) {
        if let Some(pmt) = self.0.take() {
            pmt.release_pinned_memory();
            pmt.on_dispatcher_zero_handles();
            drop(pmt);
        }
    }
}

/// An input address no BTI ever has mapped: device address spaces start at 2 MiB.
const NEVER_MAPPED_IOVA: u64 = 0x1000;

const fn empty_zbi_v3_config() -> DcfgArmSmmuV3Driver {
    const EMPTY_IRQ: DcfgArmSmmuIrq = DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() };
    DcfgArmSmmuV3Driver {
        mmio_phys: 0,
        eventq_irq: EMPTY_IRQ,
        gerror_irq: EMPTY_IRQ,
        flags: ArmSmmuV3Flags::empty(),
        handoff_stream_id_cnt: 0,
        handoff_stream_ids: [0; KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS as usize],
        expected_stream_id_bits: 0,
        reserved: [0; 7],
    }
}

/// Native Rust [`SmmuUnderTest`] harness driving [`SmmuV3`], [`SmmuV3Bti`], and [`SmmuV3Pmt`]
/// against a [`SimSmmuV3`] hardware model and the shared [`AbstractIommuSpec`].
///
/// The shared test sequences name BTIs with SMMUv2's `(mask << 16) | id` encoding. This harness
/// translates to and from SMMUv3's `(mask << 32) | id` at its boundary, so that the same
/// sequences drive both drivers.
pub struct RustSmmuV3Harness {
    mode: ArmSmmuMode,
    in_driver_call: std::rc::Rc<core::cell::Cell<bool>>,
    // The hardware configuration `reset_default` selects.
    default_cfg: SimV3Config,
    zbi_config: DcfgArmSmmuV3Driver,
    smmu: Option<RefPtr<SmmuV3>>,
    fetched_smmu: Option<RefPtr<SmmuV3>>,
    btis: [Option<(RefPtr<SmmuV3Bti>, bool)>; MAX_MODEL_BTIS],
    pmts: [Option<RefPtr<SmmuV3Pmt>>; MAX_MODEL_PMTS],
    // What the "boot data" says the hardware will be. See `set_expected_caps`.
    expected_sid_bits: Option<u8>,
    // The flags the boot data gives each interrupt, if not rising-edge.
    irq_flags: Option<ArmSmmuIrqFlags>,
    // Whether the boot data sets `ArmSmmuV3Flags::MSI_IRQ`.
    msi_irq: bool,
    expected_attr_perms_ovr: Option<bool>,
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
    /// The reference specification of what a device should be able to access.
    spec: std::rc::Rc<core::cell::RefCell<kalloc::Box<AbstractIommuSpec>>>,
    /// The simulated hardware, heap-pinned so host callback registrations remain valid. Declared
    /// last so all driver objects drop before the MMIO handler and observers are unregistered.
    hw: std::rc::Rc<core::pin::Pin<kalloc::Box<SimSmmuV3>>>,
}

impl core::fmt::Debug for RustSmmuV3Harness {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RustSmmuV3Harness")
            .field("mode", &self.mode)
            .field("hw_use", &self.hw_use)
            .field("smmu_created", &self.smmu.is_some())
            .finish_non_exhaustive()
    }
}

impl RustSmmuV3Harness {
    /// Returns a shared reference to the pinned simulated hardware model.
    #[inline]
    pub fn hw(&self) -> &SimSmmuV3 {
        self.hw.as_ref().as_ref().get_ref()
    }

    /// Returns a shared borrow of the abstract IOMMU reference specification.
    #[inline]
    pub fn spec(&self) -> core::cell::Ref<'_, AbstractIommuSpec> {
        core::cell::Ref::map(self.spec.borrow(), |b| &**b)
    }

    /// Returns a mutable borrow of the abstract IOMMU reference specification.
    #[inline]
    pub fn spec_mut(&mut self) -> core::cell::RefMut<'_, AbstractIommuSpec> {
        core::cell::RefMut::map(self.spec.borrow_mut(), |b| &mut **b)
    }
    /// Converts a BTI ID in the shared sequences' `(mask << 16) | id` form to SMMUv3's.
    #[inline]
    pub const fn to_v3_bti_id(seq_bti_id: u64) -> u64 {
        (((seq_bti_id >> 16) & 0xffff) << 32) | (seq_bti_id & 0xffff)
    }

    /// Converts an SMMUv3 BTI ID to the shared sequences' `(mask << 16) | id` form.
    #[inline]
    pub const fn from_v3_bti_id(v3_bti_id: u64) -> u64 {
        (((v3_bti_id >> 32) & 0xffff) << 16) | (v3_bti_id & 0xffff)
    }

    /// Creates and initializes a new [`RustSmmuV3Harness`] with default parameters.
    pub fn new_default() -> Result<Self, Status> {
        let hw = SimSmmuV3::new_boxed(
            DEFAULT_V3_MODEL_MMIO_PHYS,
            DEFAULT_V3_MODEL_EVENTQ_IRQ,
            DEFAULT_V3_MODEL_GERROR_IRQ,
            DEFAULT_V3_MODEL_IRQ_SLOT,
        )?;
        let mut spec_uninit =
            kalloc::Box::<AbstractIommuSpec>::try_new_uninit().map_err(|_| Status::NO_MEMORY)?;
        // SAFETY: `spec_uninit` is a freshly allocated box initialized by `init_in_place`.
        let spec = unsafe {
            AbstractIommuSpec::init_in_place(spec_uninit.as_mut_ptr());
            spec_uninit.assume_init()
        };
        Ok(Self {
            mode: ArmSmmuMode::Disabled,
            in_driver_call: std::rc::Rc::new(core::cell::Cell::new(false)),
            default_cfg: SimV3Config::default(),
            zbi_config: empty_zbi_v3_config(),
            smmu: None,
            fetched_smmu: None,
            btis: [const { None }; MAX_MODEL_BTIS],
            pmts: [const { None }; MAX_MODEL_PMTS],
            expected_sid_bits: None,
            irq_flags: None,
            msi_irq: false,
            expected_attr_perms_ovr: None,
            hw_use: HwUse::NotOurs,
            power_cycle_period: 0,
            power_cycle_ops: 0,
            awaiting_first_power_on: false,
            boot_off_ops: 0,
            most_boot_off_ops: 0,
            power_cycle_failed: false,
            spec: std::rc::Rc::new(core::cell::RefCell::new(spec)),
            hw: std::rc::Rc::new(hw),
        })
    }

    fn parse_mode_from_str(mode_str: &str, mmio_phys: u64) -> ArmSmmuMode {
        crate::arm_smmu::common::get_smmu_mode(mode_str, Some(mmio_phys))
            .unwrap_or(ArmSmmuMode::Disabled)
    }

    fn cleanup_handles(&mut self) {
        // A sequence which gave up halfway may have left something to be done at a point which
        // was never reached. (The closures hold BTIs and PMTs.)
        self.hw.activate();
        SmmuEnv::host_clear_test_hooks();
        self.in_driver_call.set(false);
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
            SmmuV3::destroy_for_test(smmu);
        }
        self.hw.deactivate();
    }

    /// Resets the hardware model (with configuration `cfg`), the PMM state, the interrupt
    /// table, and the reference model, and selects operating mode `mode_str`.
    pub fn reset_with_config(&mut self, mode_str: &str, cfg: SimV3Config) {
        self.cleanup_handles();
        SmmuEnv::host_set_boot_option_mode(mode_str);
        self.mode = Self::parse_mode_from_str(mode_str, self.hw.mmio_phys_base());
        self.spec.borrow_mut().reset(self.mode);
        self.hw.reset_with_config(cfg);
        self.expected_sid_bits = None;
        self.irq_flags = None;
        self.msi_irq = false;
        self.expected_attr_perms_ovr = None;
        self.hw_use = HwUse::NotOurs;
        self.power_cycle_ops = 0;
        self.awaiting_first_power_on = false;
        self.boot_off_ops = 0;
        self.power_cycle_failed = false;
    }

    /// Says what the "boot data" given to the next SMMU created will claim of the hardware's
    /// capabilities (`ArmSmmuV3Flags::EXPECTED_*`). Cleared by a reset.
    pub fn set_expected_caps(&mut self, sid_bits: Option<u8>, attr_perms_ovr: Option<bool>) {
        self.expected_sid_bits = sid_bits;
        self.expected_attr_perms_ovr = attr_perms_ovr;
    }

    /// Makes every `period`th operation on a BTI or a pin happen while the SMMU is prepared for
    /// power-off (and, every other time, without power), with the SMMU re-initialized
    /// straight after it. Zero switches this off. Not cleared by a reset.
    ///
    /// The sequences shared with SMMUv2 know nothing of power. Run this way, they check that
    /// whatever was done to a BTI while the hardware was not in use is what the hardware does
    /// once it is in use again. An SMMU which is off at boot is powered, and initialized for
    /// the first time, after a few such operations, or as soon as the sequence looks at what
    /// the hardware does (translates through it, or has a device fault), whichever is first.
    pub fn set_power_cycling(&mut self, period: u32) {
        self.power_cycle_period = period;
        self.power_cycle_ops = 0;
    }

    /// Sets the trigger mode and polarity flags the boot data gives each of the SMMU's
    /// interrupts (rising-edge unless told). Cleared by a reset.
    pub fn set_irq_flags(&mut self, flags: Option<ArmSmmuIrqFlags>) {
        self.irq_flags = flags;
    }

    /// Sets whether the boot data sets `ArmSmmuV3Flags::MSI_IRQ`. Cleared by a reset.
    pub fn set_msi_irq(&mut self, msi_irq: bool) {
        self.msi_irq = msi_irq;
    }

    /// Returns what the driver has been told of the hardware's power.
    pub const fn hw_use(&self) -> HwUse {
        self.hw_use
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
        self.hw.deactivate();
        if res.is_ok() && self.hw_use == HwUse::On {
            self.hw_use = HwUse::Prepared;
        }
        res
    }

    /// Removes the hardware's power.
    pub fn hw_power_off(&mut self) {
        self.hw.power_off();
        self.hw_use = HwUse::NotOurs;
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
            }
            self.awaiting_first_power_on = false;
            self.hw_use =
                if self.mode == ArmSmmuMode::Disabled { HwUse::NotOurs } else { HwUse::On };
        }
        res
    }

    // See `set_power_cycling`. Returns whether the operation which follows happens with the
    // hardware not in use, in which case `end_power_cycle` must be called after it.
    fn begin_power_cycle(&mut self) -> bool {
        if self.power_cycle_period == 0 || self.smmu.is_none() || self.mode == ArmSmmuMode::Disabled
        {
            return false;
        }
        match self.hw_use {
            // Off at boot, and not yet powered: the operation happens before the driver has
            // ever seen the hardware.
            HwUse::NotOurs => {
                if self.awaiting_first_power_on {
                    self.boot_off_ops += 1;
                }
                self.awaiting_first_power_on
            }
            HwUse::Prepared => false,
            HwUse::On => {
                self.power_cycle_ops += 1;
                if !self.power_cycle_ops.is_multiple_of(self.power_cycle_period) {
                    return false;
                }
                if self.prepare_power_off().is_err() {
                    self.power_cycle_failed = true;
                    return false;
                }
                // Every other time the power really goes; otherwise the hardware keeps
                // whatever it held, stale caches included.
                if (self.power_cycle_ops / self.power_cycle_period).is_multiple_of(2) {
                    self.hw_power_off();
                }
                true
            }
        }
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
        self.hw.pmm_store_allocation_limit(None);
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

    fn prepare_zbi_config(&mut self, handoff_stream_ids: &[u64]) {
        let cfg = self.hw.hardware_config();
        let flags = self.irq_flags.unwrap_or(ArmSmmuIrqFlags::RISING_EDGE);
        let irq = |num| DcfgArmSmmuIrq { num, flags };
        self.zbi_config = empty_zbi_v3_config();
        self.zbi_config.mmio_phys = self.hw.mmio_phys_base();
        self.zbi_config.eventq_irq = irq(self.hw.eventq_irq());
        if cfg.combined_irq {
            self.zbi_config.flags = ArmSmmuV3Flags::COMBINED_IRQ;
        } else {
            self.zbi_config.gerror_irq = irq(self.hw.gerror_irq());
        }
        if !cfg.powered_at_boot {
            self.zbi_config.flags |= ArmSmmuV3Flags::OFF_AT_BOOT;
        }
        if self.msi_irq {
            self.zbi_config.flags |= ArmSmmuV3Flags::MSI_IRQ;
        }
        if let Some(sid_bits) = self.expected_sid_bits {
            self.zbi_config.flags |= ArmSmmuV3Flags::EXPECTED_STREAM_ID_BITS_VALID;
            self.zbi_config.expected_stream_id_bits = sid_bits;
        }
        if let Some(ovr) = self.expected_attr_perms_ovr {
            self.zbi_config.flags |= ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR_VALID;
            if ovr {
                self.zbi_config.flags |= ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR;
            }
        }
        let n = handoff_stream_ids.len().min(KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS as usize);
        self.zbi_config.handoff_stream_ids[..n].copy_from_slice(&handoff_stream_ids[..n]);
        self.zbi_config.handoff_stream_id_cnt = n as u32;
    }

    /// Creates and initializes the SMMU, handing off the given StreamID sets (in SMMUv3's
    /// `(mask << 32) | id` form) from the "bootloader".
    pub fn create_smmu_with_handoff(&mut self, handoff_stream_ids: &[u64]) -> Result<(), Status> {
        self.prepare_zbi_config(handoff_stream_ids);
        // The model needs to know what is intended before the driver touches the hardware.
        let mode = SmmuEnv::boot_option_smmu_mode(Some(self.hw.mmio_phys_base()));
        self.hw.set_policy((mode != ArmSmmuMode::Disabled).then(|| SimV3Policy {
            enforced: mode == ArmSmmuMode::Enforced,
            handoff: self.zbi_config.handoff_stream_ids,
            handoff_count: self.zbi_config.handoff_stream_id_cnt as usize,
        }));
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        // SAFETY: Host test environment; `self.zbi_config.mmio_phys` points to the simulated
        // SMMUv3 register frame activated above.
        let res = unsafe { SmmuV3::create(&self.zbi_config) };
        drop(_driver_call);
        self.hw.deactivate();
        let smmu = res?;
        self.mode = smmu.op_mode();
        self.smmu = Some(smmu);
        self.spec.borrow_mut().on_smmu_created(self.mode);
        self.hw_use = if self.hw.is_powered() && self.mode != ArmSmmuMode::Disabled {
            HwUse::On
        } else {
            HwUse::NotOurs
        };
        self.awaiting_first_power_on = !self.hw.is_powered() && self.mode != ArmSmmuMode::Disabled;
        self.boot_off_ops = 0;
        Ok(())
    }

    /// Selects the hardware configuration which [`SmmuUnderTest::reset_default`] resets to, so
    /// that the shared sequences (which always reset to "the default") can be run against
    /// different hardware.
    pub fn set_default_config(&mut self, cfg: SimV3Config) {
        self.default_cfg = cfg;
    }

    /// Returns the driver's BTI object behind `bti`, if it is still open.
    pub fn bti_ref(&self, bti: BtiHandle) -> Option<&RefPtr<SmmuV3Bti>> {
        self.btis[bti.0].as_ref().map(|(b, _)| b)
    }

    /// Returns the SMMU under test, if one has been created.
    ///
    /// Callers that clone the returned [`RefPtr`] must drop their clone before this harness is
    /// reset or dropped, so the driver's teardown runs while the simulated hardware is still live.
    pub fn smmu_ref(&self) -> Option<&RefPtr<SmmuV3>> {
        self.smmu.as_ref()
    }

    // The hardware cannot tell an aborted stream nobody owns from a passthru BTI's stream
    // which is aborted because the BTI is faulted: both are `STE.Config == 0b000`. The
    // reference specification can, and calls the latter a translation fault, in SMMUv2's
    // terms. Report the hardware's abort in the specification's terms when that is the case.
    fn normalize(
        &self,
        stream_id: u32,
        iova: u64,
        perms: u32,
        hw: DmaTranslationResult,
    ) -> DmaTranslationResult {
        if self.mode == ArmSmmuMode::Passthru && hw.fault == DmaFaultType::UnmappedStream {
            let spec = self.spec.borrow().translate_dma(stream_id, iova, perms);
            if spec.fault == DmaFaultType::TranslationFault {
                return spec;
            }
        }
        hw
    }

    /// Has the hardware record an event numbered `code` for `stream_id`, of the kind a device can
    /// cause whatever its stream's configuration, and delivers the interrupt. Returns whether
    /// the driver's event queue handler ran.
    ///
    /// `code` must not be a translation fault. The driver aborts the streams of the BTI which
    /// owns `stream_id`, unless they were handed off by the bootloader.
    pub fn inject_forbidden_event(&mut self, stream_id: u32, code: u64) -> bool {
        self.power_on_to_observe();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        self.hw.inject_event(stream_id, code);
        let serviced = self.hw.service_pending_interrupts();
        drop(_driver_call);
        self.hw.deactivate();
        if serviced.eventq {
            self.spec.borrow_mut().set_bti_streams_aborted_by_stream_id(stream_id);
        }
        serviced.eventq
    }

    // Tells the reference specification about an event queue interrupt the hardware model
    // delivered for a fault on `stream_id`: the driver's handler puts the owning BTI into its
    // fault state.
    fn note_stream_fault(&mut self, stream_id: u32, serviced: ServicedV3Interrupts) {
        if serviced.eventq {
            self.spec.borrow_mut().set_bti_fault_by_stream_id(stream_id, true);
        }
    }
}

/// Something a test has done inside a driver operation, at a point of its choosing, as another
/// thread or another CPU would have ([`RustSmmuV3Harness::inject`]).
#[derive(Clone, Copy, Debug)]
pub enum InjectedV3 {
    /// A device on this stream reads an address which is never mapped. If that is recorded as
    /// an event, the event queue's interrupt is taken and the event worker runs.
    StreamFault(u16),
    /// `zx_bti_release_quarantine`.
    ReleaseQuarantine(BtiHandle),
    /// `zx_pmt_unpin`, and the PMT's handle closed. The handle is the injected operation's
    /// from the moment it is given to `inject`.
    UnpinAndClose(PmtHandle),
}

impl RustSmmuV3Harness {
    fn enter_driver_call(&self) -> DriverCallGuard {
        let prev = self.in_driver_call.replace(true);
        DriverCallGuard { in_driver_call: self.in_driver_call.clone(), prev }
    }

    /// Has `op` done when the driver next reaches `point`, having passed it `skip` times
    /// before: inside whichever of this harness's operations gets there, on this thread, as
    /// another thread or CPU could have done it at that moment. Several given for the same
    /// time are done in the order they were given.
    ///
    /// The reference specification is told of `op` when it is done, which is before it is told
    /// of the operation it was done inside.
    ///
    /// `op` must not need a lock the driver holds at `point`, nor wait for the operation it
    /// runs inside: there is one thread, and either would never return. The host environment
    /// ends the test run if it does not.
    pub fn inject(&mut self, point: TestPoint, skip: u32, op: InjectedV3) {
        let hw = self.hw.clone();
        let spec = self.spec.clone();
        let in_driver_call = self.in_driver_call.clone();
        let (what, action): (&'static str, std::boxed::Box<dyn FnOnce()>) = match op {
            InjectedV3::StreamFault(stream_id) => (
                "a faulting access and its event",
                std::boxed::Box::new(move || {
                    assert!(
                        in_driver_call.get(),
                        "injected hook ran outside an active driver call on its harness"
                    );
                    // Deactivate first so the outer operation's remaining PMM allocation
                    // budget is saved before `device_access` activates the model, then
                    // reactivate afterwards so the outer operation gets its budget back.
                    hw.deactivate();
                    let (_, serviced) =
                        hw.device_access(stream_id as u32, NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
                    hw.activate();
                    if serviced.eventq {
                        spec.borrow_mut().set_bti_fault_by_stream_id(u32::from(stream_id), true);
                    }
                }),
            ),
            InjectedV3::ReleaseQuarantine(bti) => {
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
            InjectedV3::UnpinAndClose(pmt) => {
                let mut pending =
                    PendingUnpinPmtV3(Some(self.pmts[pmt.0].take().expect("a PMT to unpin")));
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
        };
        SmmuEnv::host_add_test_hook(point, skip, what, action);
    }

    /// Returns whether everything given to `inject` has been done. If not, the operation meant
    /// to reach the point did not, and the test has not tested what it set out to.
    pub fn injected_all_done(&self) -> bool {
        SmmuEnv::host_pending_test_hooks() == 0
    }

    /// Returns the physical address of the register at `offset`, for a test hook at an access
    /// to it.
    pub fn reg_paddr(&self, offset: u64) -> u64 {
        self.hw.mmio_phys_base() + offset
    }
}

impl Drop for RustSmmuV3Harness {
    fn drop(&mut self) {
        self.cleanup_handles();
    }
}

impl MtHarness for RustSmmuV3Harness {
    type Bti = RefPtr<SmmuV3Bti>;
    type Pmt = RefPtr<SmmuV3Pmt>;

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
        std::boxed::Box::new(move |bti_id| smmu.create_bti(Self::to_v3_bti_id(bti_id)))
    }

    fn mt_device(&self) -> std::boxed::Box<dyn FnMut(Option<u16>) -> (bool, bool) + Send + '_> {
        let hw = self.hw();
        std::boxed::Box::new(move |fault| {
            let out;
            if let Some(stream_id) = fault {
                // Recorded if the stream is translated with events on, and the access is not
                // one the model answers with a diagnostic of its own.
                let records =
                    matches!(hw.route(stream_id as u32), Route::Stage1 { record: true, .. });
                let (res, serviced) =
                    hw.device_access(stream_id as u32, NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
                out = (records && is_reported_fault(res.fault), serviced.eventq || serviced.gerror);
            } else {
                let serviced = hw.service_pending_interrupts();
                out = (false, serviced.eventq || serviced.gerror);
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
            MtPowerStep::Prepare => smmu.prepare_power_off().is_ok(),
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
        self.hw_use = if self.mode == ArmSmmuMode::Disabled { HwUse::NotOurs } else { HwUse::On };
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

impl SmmuUnderTest for RustSmmuV3Harness {
    fn backend_name(&self) -> &'static str {
        "Rust(v3)"
    }

    fn set_boot_option_mode(&mut self, mode_str: &str) {
        SmmuEnv::host_set_boot_option_mode(mode_str);
        self.mode = Self::parse_mode_from_str(mode_str, self.hw.mmio_phys_base());
        self.spec.borrow_mut().set_mode(self.mode);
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
        const _: () = assert!(
            core::mem::size_of::<zx_iommu_desc_arm_smmu_t>() == core::mem::size_of::<u64>()
        );
        let desc = zx_iommu_desc_arm_smmu_t { register_base: self.hw.mmio_phys_base() };
        let desc_bytes = desc.register_base.to_ne_bytes();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = SmmuV3::fetch(&desc_bytes);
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

        let v3_bti_id = Self::to_v3_bti_id(bti_id);
        let cycling = self.begin_power_cycle();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let res = self.smmu.as_ref().expect("checked above").create_bti(v3_bti_id);
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
        match res {
            Ok(bti) => {
                self.btis[free_idx] = Some((bti, false));
                let sid_mask = (v3_bti_id >> 32) as u32;
                let sid_val = (v3_bti_id as u32) & !sid_mask;
                let canon_bti_id =
                    Self::from_v3_bti_id((u64::from(sid_mask) << 32) | u64::from(sid_val));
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
        let res = self.btis[bti.0].as_ref().map(|(b, _)| b.aspace_size()).unwrap_or(0);
        self.hw.deactivate();
        res
    }

    fn bti_pmo_count(&mut self, bti: BtiHandle) -> u64 {
        self.btis[bti.0].as_ref().map(|(b, _)| b.pmo_count()).unwrap_or(0)
    }

    fn bti_quarantine_count(&mut self, bti: BtiHandle) -> usize {
        self.btis[bti.0].as_ref().map(|(b, _)| b.quarantine_count()).unwrap_or(0)
    }

    fn bti_id(&mut self, bti: BtiHandle) -> u64 {
        self.btis[bti.0].as_ref().map(|(b, _)| Self::from_v3_bti_id(b.bti_id())).unwrap_or(0)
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
                let iova_base =
                    pmt.query_address(0, PAGE_SIZE as usize).map(|q| q.device_vaddr).unwrap_or(0);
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
                let iova_base =
                    pmt.query_address(0, PAGE_SIZE as usize).map(|q| q.device_vaddr).unwrap_or(0);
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
            // Closing a pin which is still pinned leaks it, and its BTI is quarantined.
            let (pinned, bti_idx) = {
                let spec = self.spec.borrow();
                let spec_pmt = spec.pmt(pmt.0);
                (spec_pmt.pinned, spec_pmt.bti_idx)
            };
            if pinned {
                let leaked_streams =
                    self.btis[bti_idx].as_ref().map(|(bti, _)| bti.bti_id()).or_else(|| {
                        let spec = self.spec.borrow();
                        spec.bti_is_bound_in_hw(bti_idx)
                            .then(|| Self::to_v3_bti_id(spec.bti(bti_idx).bti_id))
                    });
                self.hw.set_leaked_pin_streams(leaked_streams);
            }
            pmt_ref.on_dispatcher_zero_handles();
            self.spec.borrow_mut().on_pmt_zero_handles(pmt.0);
            drop(pmt_ref);
            self.hw.set_leaked_pin_streams(None);
            self.spec.borrow_mut().on_pmt_dropped(pmt.0);
        }
        drop(_driver_call);
        self.hw.deactivate();
        self.end_power_cycle(cycling);
    }

    fn device_access(&mut self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult {
        self.power_on_to_observe();
        let _driver_call = self.enter_driver_call();
        let (res, serviced) = self.hw.device_access(stream_id, iova, perms);
        drop(_driver_call);
        self.note_stream_fault(stream_id, serviced);
        self.normalize(stream_id, iova, perms, res)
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
        let res = self.hw.translate_dma(stream_id, iova, perms);
        self.normalize(stream_id, iova, perms, res)
    }

    fn spec_translate_dma(&self, stream_id: u32, iova: u64, perms: u32) -> DmaTranslationResult {
        self.spec.borrow().translate_dma(stream_id, iova, perms)
    }

    fn read_poc_dram64(&self, pa: u64) -> Option<u64> {
        self.hw.read_poc_dram64(pa)
    }

    fn verify_invariants(&mut self) -> bool {
        // An interrupt which became deliverable during the last operation fires now. Nothing
        // but a device access raises the event queue interrupt, and those are accounted for
        // where they are made, so there is nothing to tell the specification here.
        let _driver_call = self.enter_driver_call();
        let _ = self.hw.service_pending_interrupts();
        drop(_driver_call);
        if !self.hw.verify_quiescent() {
            return false;
        }
        if self.power_cycle_failed {
            debug::dprintf!(INFO, "A power cycle made around an operation failed\n");
            return false;
        }
        if self.smmu.is_some() && self.mode != ArmSmmuMode::Disabled && self.hw_use != HwUse::On {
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
                let limit = 1u32 << self.hw.hardware_config().sid_bits.min(16);
                for sid in (0..8).chain(0x18..0x24).chain(0x40..0x48).chain(0x100..0x144) {
                    if sid >= limit {
                        continue;
                    }
                    for iova in [NEVER_MAPPED_IOVA, 0x20_0000] {
                        let res = self.hw.translate_dma(sid, iova, IOMMU_FLAG_PERM_READ);
                        if res.fault != DmaFaultType::UnmappedStream {
                            debug::dprintf!(
                                INFO,
                                "[Prepared for power-off] sid={:#x} iova={:#x} was not \
                                 aborted: {:?}\n",
                                sid,
                                iova,
                                res
                            );
                            return false;
                        }
                    }
                }
            }
            // The hardware is not translating, so there is nothing to compare with the
            // reference specification.
            return true;
        }
        if !self.spec.borrow().verify_distinct_contexts(|sid| self.hw.context_for_stream(sid)) {
            return false;
        }
        // A sample of streams, most of which no BTI owns: whatever the model's own invariants
        // say, the hardware must dispose of each as the reference specification does. Handoff
        // streams are left out; the specification does not know them.
        if self.smmu.is_some() && self.mode != ArmSmmuMode::Disabled {
            let policy = SimV3Policy {
                handoff: self.zbi_config.handoff_stream_ids,
                handoff_count: self.zbi_config.handoff_stream_id_cnt as usize,
                ..SimV3Policy::default()
            };
            let limit = 1u32 << self.hw.hardware_config().sid_bits.min(16);
            for sid in (0..8).chain(0x18..0x20).chain(0x40..0x48).chain(0x100..0x124) {
                if sid >= limit || policy.is_handoff(sid) {
                    continue;
                }
                let actual = self.translate_dma(sid, NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
                let expected =
                    self.spec.borrow().translate_dma(sid, NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
                if actual != expected {
                    debug::dprintf!(
                        INFO,
                        "[AbstractIommuSpec MISMATCH] sid={:#x} iova={:#x}: actual={:?} != \
                         expected={:?}\n",
                        sid,
                        NEVER_MAPPED_IOVA,
                        actual,
                        expected
                    );
                    return false;
                }
            }
        }
        let hw = self.hw();
        let spec = self.spec();
        let passthru = self.mode == ArmSmmuMode::Passthru;
        spec.verify_all_mappings(|sid, iova, perms| {
            let res = hw.translate_dma(sid, iova, perms);
            // See `normalize`.
            if passthru && res.fault == DmaFaultType::UnmappedStream {
                let expected = spec.translate_dma(sid, iova, perms);
                if expected.fault == DmaFaultType::TranslationFault {
                    return expected;
                }
            }
            res
        })
    }

    fn reset_default(&mut self, mode_str: &str) {
        self.reset_with_config(mode_str, self.default_cfg);
    }

    fn create_smmu(&mut self) -> Result<(), Status> {
        self.create_smmu_with_handoff(&[])
    }

    fn try_create_duplicate_smmu(&mut self) -> Result<(), Status> {
        self.prepare_zbi_config(&[]);
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        // SAFETY: Host test environment; `self.zbi_config.mmio_phys` points to the simulated
        // SMMUv3 register frame activated above.
        let res = unsafe { SmmuV3::create(&self.zbi_config) };
        match res {
            Ok(dup) => {
                SmmuV3::destroy_for_test(dup);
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

    fn context_for_stream(&self, stream_id: u32) -> Option<u32> {
        self.hw.context_for_stream(stream_id)
    }

    fn inject_stream_fault(&mut self, stream_id: u32) -> bool {
        // SMMUv3 has no fault status register to set from outside: a fault is reported because
        // a transaction faulted. Have the device read an address which is never mapped. A
        // stream which is not being translated cannot fault, and one whose BTI is already in
        // fault mode records nothing.
        self.power_on_to_observe();
        self.hw.activate();
        let _driver_call = self.enter_driver_call();
        let (_, serviced) =
            self.hw.device_access(stream_id, NEVER_MAPPED_IOVA, IOMMU_FLAG_PERM_READ);
        drop(_driver_call);
        self.hw.deactivate();
        self.note_stream_fault(stream_id, serviced);
        serviced.eventq
    }

    fn stage1_roots(&self, out: &mut [Stage1Root; MAX_SIM_CONTEXT_BANKS]) -> usize {
        self.hw.stage1_roots(out)
    }

    fn run_concurrent_round(&mut self, round: &MtRound) -> Option<Vec<Vec<MtOutcome>>> {
        run_round(self, round)
    }
}
