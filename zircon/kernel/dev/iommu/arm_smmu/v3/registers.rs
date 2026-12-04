// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 Non-secure register layouts (register Page 0 and Page 1).
//!
//! Only the registers and fields the driver uses are defined. Offsets and bit positions are from
//! Arm IHI 0070H.a section 6.3. The register types are stamped out by the shared
//! `define_smmu_reg!` macro; see `common/mmio.rs`.

use regio::{Offset, RwUnsafe};

#[allow(unused_imports)]
pub(crate) use crate::arm_smmu::common::mmio::FieldDesc;
use crate::arm_smmu::common::mmio::define_smmu_reg;
#[allow(unused_imports)]
pub(in crate::arm_smmu) use crate::arm_smmu::common::mmio::{SmmuMmio, SmmuRegValue};

/// Size in bytes of each of the two SMMUv3 register pages.
pub const SMMU_V3_REG_PAGE_SIZE: usize = 0x10000;

/// Offset of register Page 1 from the start of the register frame.
pub const SMMU_V3_PAGE1_OFFSET: usize = 0x10000;

/// Total size in bytes of the SMMUv3 Non-secure register frame (Page 0 and Page 1).
pub const SMMU_V3_REG_FRAME_SIZE: usize = 2 * SMMU_V3_REG_PAGE_SIZE;

/// `SMMU_IDR0.ST_LEVEL` value: only a linear stream table is supported.
pub const IDR0_ST_LEVEL_LINEAR: u32 = 0;
/// `SMMU_IDR0.STALL_MODEL` value: stalling is forced for every fault eligible to stall.
pub const IDR0_STALL_MODEL_FORCED: u32 = 0b10;
/// `SMMU_IDR0.STALL_MODEL` value: both the stall and terminate fault models are supported.
pub const IDR0_STALL_MODEL_BOTH: u32 = 0b00;
/// `SMMU_IDR0.TTENDIAN` value: only big-endian translation tables are supported.
pub const IDR0_TTENDIAN_BIG_ONLY: u32 = 0b11;
/// `SMMU_IDR0.TTF` bit indicating support for the AArch64 translation table format.
pub const IDR0_TTF_AARCH64: u32 = 0b10;

/// `SMMU_STRTAB_BASE_CFG.FMT` value for a linear stream table.
pub const STRTAB_FMT_LINEAR: u32 = 0b00;
/// `SMMU_STRTAB_BASE_CFG.FMT` value for a two-level stream table.
pub const STRTAB_FMT_2LEVEL: u32 = 0b01;

/// `SMMU_CR1` cacheability value: Write-Back cacheable.
pub const CR1_CACHE_WB: u32 = 0b01;
/// `SMMU_CR1` shareability value: Inner Shareable.
pub const CR1_SH_INNER: u32 = 0b11;
/// `SMMU_GBPA.ALLOCCFG` bit 3: override incoming allocation hints (`IHI 0070H.a` section 5.2).
pub const GBPA_ALLOCCFG_OVR: u32 = 0b1000;
/// `SMMU_GBPA.SHCFG` encoding: Non-shareable.
pub const GBPA_SHCFG_NON_SHAREABLE: u32 = 0b00;
/// `SMMU_GBPA.SHCFG` encoding: use the shareability of the incoming transaction.
pub const GBPA_SHCFG_USE_INCOMING: u32 = 0b01;
/// `SMMU_*_IRQ_CFG2.MemAttr` encoding for Device-nGnRnE memory (IHI 0070H.a sections 5.2 & 6.3.23;
/// Device memory forces effective Outer Shareable regardless of `SH`).
pub const IRQ_CFG2_MEMATTR_DEVICE_NGNRNE: u32 = 0x0;

/// `SMMU_CMDQ_CONS.ERR` value: the command at `RD` is illegal.
pub const CMDQ_ERR_ILL: u32 = 1;
/// `SMMU_CMDQ_CONS.ERR` value: the command at `RD` could not be fetched.
pub const CMDQ_ERR_ABT: u32 = 2;

define_smmu_reg! {
    /// Identification Register 0 (`SMMU_IDR0`).
    pub struct Idr0(u32) @ 0x000 => {
        28:27 => st_level, set_st_level ["ST_LEVEL"]: u32;
        26:26 => term_model, set_term_model ["TERM_MODEL"]: u32;
        25:24 => stall_model, set_stall_model ["STALL_MODEL"]: u32;
        22:21 => ttendian, set_ttendian ["TTENDIAN"]: u32;
        14:14 => sev, set_sev ["SEV"]: u32;
        13:13 => msi, set_msi ["MSI"]: u32;
        12:12 => asid16, set_asid16 ["ASID16"]: u32;
        10:10 => ats, set_ats ["ATS"]: u32;
        7:6   => httu, set_httu ["HTTU"]: u32;
        5:5   => btm, set_btm ["BTM"]: u32;
        4:4   => cohacc, set_cohacc ["COHACC"]: u32;
        3:2   => ttf, set_ttf ["TTF"]: u32;
        1:1   => s1p, set_s1p ["S1P"]: u32;
        0:0   => s2p, set_s2p ["S2P"]: u32;
    }
}

define_smmu_reg! {
    /// Identification Register 1 (`SMMU_IDR1`).
    pub struct Idr1(u32) @ 0x004 => {
        30:30 => tables_preset, set_tables_preset ["TABLES_PRESET"]: u32;
        29:29 => queues_preset, set_queues_preset ["QUEUES_PRESET"]: u32;
        27:27 => attr_types_ovr, set_attr_types_ovr ["ATTR_TYPES_OVR"]: u32;
        26:26 => attr_perms_ovr, set_attr_perms_ovr ["ATTR_PERMS_OVR"]: u32;
        25:21 => cmdqs, set_cmdqs ["CMDQS"]: u32;
        20:16 => eventqs, set_eventqs ["EVENTQS"]: u32;
        15:11 => priqs, set_priqs ["PRIQS"]: u32;
        10:6  => ssidsize, set_ssidsize ["SSIDSIZE"]: u32;
        5:0   => sidsize, set_sidsize ["SIDSIZE"]: u32;
    }
}

define_smmu_reg! {
    /// Identification Register 3 (`SMMU_IDR3`).
    pub struct Idr3(u32) @ 0x00c => {
        10:10 => ril, set_ril ["RIL"]: u32;
    }
}

define_smmu_reg! {
    /// Identification Register 5 (`SMMU_IDR5`).
    pub struct Idr5(u32) @ 0x014 => {
        31:16 => stall_max, set_stall_max ["STALL_MAX"]: u32;
        11:10 => vax, set_vax ["VAX"]: u32;
        6:6   => gran64k, set_gran64k ["GRAN64K"]: u32;
        5:5   => gran16k, set_gran16k ["GRAN16K"]: u32;
        4:4   => gran4k, set_gran4k ["GRAN4K"]: u32;
        2:0   => oas, set_oas ["OAS"]: u32;
    }
}

define_smmu_reg! {
    /// Architecture Identification Register (`SMMU_AIDR`).
    pub struct Aidr(u32) @ 0x01c => {
        7:4 => arch_major_rev, set_arch_major_rev ["ArchMajorRev"]: u32;
        3:0 => arch_minor_rev, set_arch_minor_rev ["ArchMinorRev"]: u32;
    }
}

define_smmu_reg! {
    /// Control Register 0 (`SMMU_CR0`). Each field takes effect when the same field of
    /// [`Cr0Ack`] reads back the written value.
    pub struct Cr0(u32) @ 0x020 => {
        4:4 => atschk, set_atschk ["ATSCHK"]: u32;
        3:3 => cmdqen, set_cmdqen ["CMDQEN"]: u32;
        2:2 => eventqen, set_eventqen ["EVENTQEN"]: u32;
        1:1 => priqen, set_priqen ["PRIQEN"]: u32;
        0:0 => smmuen, set_smmuen ["SMMUEN"]: u32;
    }
}

define_smmu_reg! {
    /// Control Register 0 Acknowledgment (`SMMU_CR0ACK`).
    pub struct Cr0Ack(u32) @ 0x024 => {
        4:4 => atschk, set_atschk ["ATSCHK"]: u32;
        3:3 => cmdqen, set_cmdqen ["CMDQEN"]: u32;
        2:2 => eventqen, set_eventqen ["EVENTQEN"]: u32;
        1:1 => priqen, set_priqen ["PRIQEN"]: u32;
        0:0 => smmuen, set_smmuen ["SMMUEN"]: u32;
    }
}

define_smmu_reg! {
    /// Control Register 1 (`SMMU_CR1`): attributes of the SMMU's own accesses to the stream
    /// table, context descriptors, and queues.
    pub struct Cr1(u32) @ 0x028 => {
        11:10 => table_sh, set_table_sh ["TABLE_SH"]: u32;
        9:8   => table_oc, set_table_oc ["TABLE_OC"]: u32;
        7:6   => table_ic, set_table_ic ["TABLE_IC"]: u32;
        5:4   => queue_sh, set_queue_sh ["QUEUE_SH"]: u32;
        3:2   => queue_oc, set_queue_oc ["QUEUE_OC"]: u32;
        1:0   => queue_ic, set_queue_ic ["QUEUE_IC"]: u32;
    }
}

define_smmu_reg! {
    /// Control Register 2 (`SMMU_CR2`).
    pub struct Cr2(u32) @ 0x02c => {
        2:2 => ptm, set_ptm ["PTM"]: u32;
        1:1 => recinvsid, set_recinvsid ["RECINVSID"]: u32;
        0:0 => e2h, set_e2h ["E2H"]: u32;
    }
}

define_smmu_reg! {
    /// Global Bypass Attribute register (`SMMU_GBPA`): treatment of transactions while
    /// `SMMU_CR0.SMMUEN == 0`. A write must set `Update` and then wait for it to clear.
    pub struct Gbpa(u32) @ 0x044 => {
        31:31 => update, set_update ["Update"]: u32;
        20:20 => abort, set_abort ["ABORT"]: u32;
        19:18 => instcfg, set_instcfg ["INSTCFG"]: u32;
        17:16 => privcfg, set_privcfg ["PRIVCFG"]: u32;
        13:12 => shcfg, set_shcfg ["SHCFG"]: u32;
        11:8  => alloccfg, set_alloccfg ["ALLOCCFG"]: u32;
        4:4   => mtcfg, set_mtcfg ["MTCFG"]: u32;
        3:0   => memattr, set_memattr ["MemAttr"]: u32;
    }
}

define_smmu_reg! {
    /// Interrupt Control register (`SMMU_IRQ_CTRL`), acknowledged through [`IrqCtrlAck`].
    pub struct IrqCtrl(u32) @ 0x050 => {
        2:2 => eventq_irqen, set_eventq_irqen ["EVENTQ_IRQEN"]: u32;
        1:1 => priq_irqen, set_priq_irqen ["PRIQ_IRQEN"]: u32;
        0:0 => gerror_irqen, set_gerror_irqen ["GERROR_IRQEN"]: u32;
    }
}

define_smmu_reg! {
    /// Interrupt Control Acknowledgment register (`SMMU_IRQ_CTRLACK`).
    pub struct IrqCtrlAck(u32) @ 0x054 => {
        2:2 => eventq_irqen, set_eventq_irqen ["EVENTQ_IRQEN"]: u32;
        1:1 => priq_irqen, set_priq_irqen ["PRIQ_IRQEN"]: u32;
        0:0 => gerror_irqen, set_gerror_irqen ["GERROR_IRQEN"]: u32;
    }
}

define_smmu_reg! {
    /// Global Error register (`SMMU_GERROR`). An error is active while its bit differs from the
    /// same bit of [`GerrorN`].
    pub struct Gerror(u32) @ 0x060 => {
        8:8 => sfm_err, set_sfm_err ["SFM_ERR"]: u32;
        7:7 => msi_gerror_abt_err, set_msi_gerror_abt_err ["MSI_GERROR_ABT_ERR"]: u32;
        6:6 => msi_priq_abt_err, set_msi_priq_abt_err ["MSI_PRIQ_ABT_ERR"]: u32;
        5:5 => msi_eventq_abt_err, set_msi_eventq_abt_err ["MSI_EVENTQ_ABT_ERR"]: u32;
        4:4 => msi_cmdq_abt_err, set_msi_cmdq_abt_err ["MSI_CMDQ_ABT_ERR"]: u32;
        3:3 => priq_abt_err, set_priq_abt_err ["PRIQ_ABT_ERR"]: u32;
        2:2 => eventq_abt_err, set_eventq_abt_err ["EVENTQ_ABT_ERR"]: u32;
        0:0 => cmdq_err, set_cmdq_err ["CMDQ_ERR"]: u32;
    }
}

define_smmu_reg! {
    /// Global Error Acknowledgment register (`SMMU_GERRORN`). Software toggles a bit to match
    /// [`Gerror`] to acknowledge that error.
    pub struct GerrorN(u32) @ 0x064 => {
        8:8 => sfm_err, set_sfm_err ["SFM_ERR"]: u32;
        7:7 => msi_gerror_abt_err, set_msi_gerror_abt_err ["MSI_GERROR_ABT_ERR"]: u32;
        6:6 => msi_priq_abt_err, set_msi_priq_abt_err ["MSI_PRIQ_ABT_ERR"]: u32;
        5:5 => msi_eventq_abt_err, set_msi_eventq_abt_err ["MSI_EVENTQ_ABT_ERR"]: u32;
        4:4 => msi_cmdq_abt_err, set_msi_cmdq_abt_err ["MSI_CMDQ_ABT_ERR"]: u32;
        3:3 => priq_abt_err, set_priq_abt_err ["PRIQ_ABT_ERR"]: u32;
        2:2 => eventq_abt_err, set_eventq_abt_err ["EVENTQ_ABT_ERR"]: u32;
        0:0 => cmdq_err, set_cmdq_err ["CMDQ_ERR"]: u32;
    }
}

define_smmu_reg! {
    /// Global Error interrupt configuration register 0 (`SMMU_GERROR_IRQ_CFG0`): where the SMMU
    /// writes the MSI which reports a global error. Implemented where `SMMU_IDR0.MSI == 1`, and
    /// may only be written while `SMMU_IRQ_CTRL.GERROR_IRQEN == 0`. No MSI is sent while `ADDR`
    /// is zero.
    pub struct GerrorIrqCfg0(u64) @ 0x068 => {
        55:2 => addr, set_addr ["ADDR"]: u64;
    }
}

define_smmu_reg! {
    /// Global Error interrupt configuration register 1 (`SMMU_GERROR_IRQ_CFG1`): 32-bit MSI data
    /// payload. Guarded by `SMMU_IRQ_CTRL.GERROR_IRQEN`.
    pub struct GerrorIrqCfg1(u32) @ 0x070 => {
        31:0 => data, set_data ["DATA"]: u32;
    }
}

define_smmu_reg! {
    /// Global Error interrupt configuration register 2 (`SMMU_GERROR_IRQ_CFG2`): shareability and
    /// memory type attributes for global error MSIs. Guarded by `SMMU_IRQ_CTRL.GERROR_IRQEN`.
    pub struct GerrorIrqCfg2(u32) @ 0x074 => {
        5:4 => sh, set_sh ["SH"]: u32;
        3:0 => memattr, set_memattr ["MemAttr"]: u32;
    }
}

define_smmu_reg! {
    /// Event queue interrupt configuration register 0 (`SMMU_EVENTQ_IRQ_CFG0`), as
    /// [`GerrorIrqCfg0`] for the event queue interrupt and `SMMU_IRQ_CTRL.EVENTQ_IRQEN`.
    pub struct EventqIrqCfg0(u64) @ 0x0b0 => {
        55:2 => addr, set_addr ["ADDR"]: u64;
    }
}

define_smmu_reg! {
    /// Event queue interrupt configuration register 1 (`SMMU_EVENTQ_IRQ_CFG1`): 32-bit MSI data
    /// payload. Guarded by `SMMU_IRQ_CTRL.EVENTQ_IRQEN`.
    pub struct EventqIrqCfg1(u32) @ 0x0b8 => {
        31:0 => data, set_data ["DATA"]: u32;
    }
}

define_smmu_reg! {
    /// Event queue interrupt configuration register 2 (`SMMU_EVENTQ_IRQ_CFG2`): shareability and
    /// memory type attributes for event queue MSIs. Guarded by `SMMU_IRQ_CTRL.EVENTQ_IRQEN`.
    pub struct EventqIrqCfg2(u32) @ 0x0bc => {
        5:4 => sh, set_sh ["SH"]: u32;
        3:0 => memattr, set_memattr ["MemAttr"]: u32;
    }
}

define_smmu_reg! {
    /// Stream Table Base register (`SMMU_STRTAB_BASE`). May only be written while
    /// `SMMU_CR0.SMMUEN == 0`.
    pub struct StrtabBase(u64) @ 0x080 => {
        62:62 => ra, set_ra ["RA"]: u64;
        55:6  => addr, set_addr ["ADDR"]: u64;
    }
}

define_smmu_reg! {
    /// Stream Table Base Configuration register (`SMMU_STRTAB_BASE_CFG`). May only be written
    /// while `SMMU_CR0.SMMUEN == 0`.
    pub struct StrtabBaseCfg(u32) @ 0x088 => {
        17:16 => fmt, set_fmt ["FMT"]: u32;
        10:6  => split, set_split ["SPLIT"]: u32;
        5:0   => log2size, set_log2size ["LOG2SIZE"]: u32;
    }
}

define_smmu_reg! {
    /// Command Queue Base register (`SMMU_CMDQ_BASE`). May only be written while
    /// `SMMU_CR0.CMDQEN == 0`.
    pub struct CmdqBase(u64) @ 0x090 => {
        62:62 => ra, set_ra ["RA"]: u64;
        55:5  => addr, set_addr ["ADDR"]: u64;
        4:0   => log2size, set_log2size ["LOG2SIZE"]: u64;
    }
}

define_smmu_reg! {
    /// Command Queue Producer index register (`SMMU_CMDQ_PROD`), written by software.
    pub struct CmdqProd(u32) @ 0x098 => {
        19:0 => wr, set_wr ["WR"]: u32;
    }
}

define_smmu_reg! {
    /// Command Queue Consumer index register (`SMMU_CMDQ_CONS`), advanced by the SMMU.
    pub struct CmdqCons(u32) @ 0x09c => {
        30:24 => err, set_err ["ERR"]: u32;
        19:0  => rd, set_rd ["RD"]: u32;
    }
}

define_smmu_reg! {
    /// Event Queue Base register (`SMMU_EVENTQ_BASE`). May only be written while
    /// `SMMU_CR0.EVENTQEN == 0`.
    pub struct EventqBase(u64) @ 0x0a0 => {
        62:62 => wa, set_wa ["WA"]: u64;
        55:5  => addr, set_addr ["ADDR"]: u64;
        4:0   => log2size, set_log2size ["LOG2SIZE"]: u64;
    }
}

/// Registers in register Page 1. Their offsets are relative to the start of Page 1, so they are
/// accessed through the Page 1 [`SmmuMmio`] handle.
pub mod page1 {
    use super::*;

    define_smmu_reg! {
        /// Event Queue Producer index register (`SMMU_EVENTQ_PROD`), advanced by the SMMU.
        pub struct EventqProd(u32) @ 0x0a8 => {
            31:31 => ovflg, set_ovflg ["OVFLG"]: u32;
            19:0  => wr, set_wr ["WR"]: u32;
        }
    }

    define_smmu_reg! {
        /// Event Queue Consumer index register (`SMMU_EVENTQ_CONS`), written by software.
        pub struct EventqCons(u32) @ 0x0ac => {
            31:31 => ovackflg, set_ovackflg ["OVACKFLG"]: u32;
            19:0  => rd, set_rd ["RD"]: u32;
        }
    }
}

/// Returns the number of bits of physical address described by an `SMMU_IDR5.OAS` (or `CD.IPS`)
/// encoding, or `None` for a reserved encoding.
pub const fn oas_bits(oas: u32) -> Option<u32> {
    match oas {
        0 => Some(32),
        1 => Some(36),
        2 => Some(40),
        3 => Some(42),
        4 => Some(44),
        5 => Some(48),
        6 => Some(52),
        7 => Some(56),
        _ => None,
    }
}
