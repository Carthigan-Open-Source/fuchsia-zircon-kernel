// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 in-memory structure layouts: level 1 stream table descriptors, stream table
//! entries, context descriptors, commands, and event records.
//!
//! Each structure is described one 64-bit doubleword at a time, because a doubleword is the unit
//! the SMMU reads atomically (Arm IHI 0070H.a section 3.21.3) and so the unit in which the driver
//! changes a structure the SMMU can reach. Bit positions are from chapters 4, 5 and 7 of the
//! specification; a field at structure bit `n` is at bit `n % 64` of doubleword `n / 64`.
//!
//! [`store_dw`] is the single place where a store into memory read by the SMMU is made, apart
//! from [`zero_and_clean_page`] which zeroes an entire page the hardware cannot reach.

use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(is_kernel))]
use crate::arm_smmu::common::env::HwVisibleWrite;
use crate::arm_smmu::common::env::{HwStructKind, SmmuEnv};
use crate::arm_smmu::common::mmio::define_smmu_reg;
use crate::arm_smmu::common::{PAGE_SIZE, PAGE_SIZE_USIZE};

/// Number of 64-bit doublewords in a stream table entry and in a context descriptor.
pub const CFG_STRUCT_DWORDS: usize = 8;
/// Size in bytes of a stream table entry and of a context descriptor.
pub const CFG_STRUCT_BYTES: usize = CFG_STRUCT_DWORDS * 8;
/// Number of stream table entries, or context descriptors, in one 4 KiB page.
pub const CFG_STRUCTS_PER_PAGE: usize = PAGE_SIZE_USIZE / CFG_STRUCT_BYTES;
/// Number of level 1 stream table descriptors in one 4 KiB page.
pub const L1_DESCS_PER_PAGE: usize = PAGE_SIZE_USIZE / 8;
/// The stream table split point the driver uses: a second-level table holds `2^6` entries, which
/// is exactly one 4 KiB page.
pub const STRTAB_SPLIT: u32 = 6;

/// Number of 64-bit doublewords in a command queue entry.
pub const CMD_DWORDS: usize = 2;
/// Size in bytes of a command queue entry.
pub const CMD_BYTES: usize = CMD_DWORDS * 8;
/// Number of 64-bit doublewords in an event queue record.
pub const EVENT_DWORDS: usize = 4;
/// Size in bytes of an event queue record.
pub const EVENT_BYTES: usize = EVENT_DWORDS * 8;

const _: () = assert!(CFG_STRUCTS_PER_PAGE == 1 << STRTAB_SPLIT);
const _: () = assert!(PAGE_SIZE == 4096);

/// A stream table entry or context descriptor as it lies in memory.
pub type CfgStruct = [AtomicU64; CFG_STRUCT_DWORDS];

/// Atomically stores `val` into doubleword `slot` of a structure of the given `kind` with
/// `Relaxed` ordering, first reporting the store to the host test hardware model (a no-op in the
/// kernel).
///
/// Every store into a stream table, a context descriptor, or the command queue goes through this
/// function (apart from [`zero_and_clean_page`] which zeroes an entire unreachable page), so that
/// the model observes all of them. `AtomicU64` with `Ordering::Relaxed` performs a single-copy
/// 64-bit store without requiring `&mut` aliasing; visibility of the store to the SMMU hardware is
/// ordered by [`clean_dwords`] (`dc cvac` + `dsb sy`) and/or `CommandQueue::publish`'s `dsb sy`.
#[inline]
pub fn store_dw(slot: &AtomicU64, kind: HwStructKind, val: u64) {
    #[cfg(is_kernel)]
    let _ = kind;
    #[cfg(not(is_kernel))]
    {
        let old_val = slot.load(Ordering::Relaxed);
        // SAFETY: `slot` is an 8-byte-aligned `&AtomicU64` reference within an allocated page;
        // `HwVisibleWrite::Structure` does not dereference `vaddr`.
        unsafe {
            SmmuEnv::observe_hw_visible_write(
                slot.as_ptr().addr(),
                HwVisibleWrite::Structure { kind, old_val, new_val: val },
            );
        }
    }
    slot.store(val, Ordering::Relaxed);
}

/// Cleans the CPU data cache over `dwords` to the point of coherency.
///
/// Returns only once the stores are in memory: on arm64 the clean ends with a `dsb sy`. A call
/// site which relies on that says so. The others are followed by a command, and
/// `CommandQueue::publish` has a `dsb sy` of its own before the hardware is told of it.
#[inline]
pub fn clean_dwords(dwords: &[AtomicU64]) {
    if dwords.is_empty() {
        return;
    }
    // SAFETY: `dwords` is a live reference, so it covers mapped memory.
    unsafe {
        SmmuEnv::clean_dcache_range(
            dwords.as_ptr().expose_provenance(),
            core::mem::size_of_val(dwords),
        );
    }
}

/// Zeroes an entire 4 KiB SMMUv3 structure or queue page at `vaddr` and cleans the CPU data cache
/// over it to the point of coherency.
///
/// Do not use this for stage-1 translation table pages, which must report
/// `HwVisibleWrite::TableZeroFill` to the host hardware model instead.
///
/// # Safety
///
/// `vaddr` must be the non-zero, page-aligned physmap virtual address of an allocated 4 KiB page,
/// and the caller must have exclusive write access to all `PAGE_SIZE_USIZE` bytes at `vaddr` with
/// no concurrent readers or writers (CPU or SMMU) and no live Rust references aliasing any part
/// of the page (including `&[AtomicU64; L1_DESCS_PER_PAGE]` from [`page_dwords`] or `&CfgStruct`
/// from [`cfg_struct_in_page`]).
#[inline]
pub(super) unsafe fn zero_and_clean_page(vaddr: usize) {
    debug_assert_ne!(vaddr, 0);
    debug_assert!(vaddr.is_multiple_of(PAGE_SIZE_USIZE));
    // SAFETY: Guaranteed by the caller.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(vaddr),
            0,
            PAGE_SIZE_USIZE,
        );
        SmmuEnv::clean_dcache_range(vaddr, PAGE_SIZE_USIZE);
    }
}

/// Reinterprets the physmap virtual address of a page as its array of 512 atomic doublewords.
///
/// # Safety
///
/// `page_vaddr` must be the non-zero, page-aligned physmap virtual address of an allocated 4 KiB
/// page which remains allocated, mapped, and accessed only atomically for lifetime `'a`.
#[inline]
pub(crate) unsafe fn page_dwords<'a>(page_vaddr: usize) -> &'a [AtomicU64; L1_DESCS_PER_PAGE] {
    debug_assert_ne!(page_vaddr, 0);
    debug_assert!(page_vaddr.is_multiple_of(PAGE_SIZE_USIZE));
    // SAFETY: Guaranteed by the caller.
    unsafe { &*core::ptr::with_exposed_provenance::<[AtomicU64; L1_DESCS_PER_PAGE]>(page_vaddr) }
}

/// Returns configuration structure number `index` of the page of structures at `page_vaddr`.
///
/// # Safety
///
/// As for [`page_dwords`].
#[inline]
pub(crate) unsafe fn cfg_struct_in_page<'a>(page_vaddr: usize, index: usize) -> &'a CfgStruct {
    assert!(index < CFG_STRUCTS_PER_PAGE);
    // SAFETY: Guaranteed by the caller.
    let dwords = unsafe { page_dwords::<'a>(page_vaddr) };
    let start = index * CFG_STRUCT_DWORDS;
    (&dwords[start..start + CFG_STRUCT_DWORDS]).try_into().expect("slice has CFG_STRUCT_DWORDS")
}

/// Mask of the bits of a physical address which fit a 4 KiB aligned, 48-bit pointer field.
const PAGE_ADDR_MASK: u64 = ((1u64 << 48) - 1) & !(PAGE_SIZE - 1);
/// Mask of the bits of a physical address which fit a 64-byte aligned, 48-bit pointer field.
const CFG_STRUCT_ADDR_MASK: u64 = ((1u64 << 48) - 1) & !((CFG_STRUCT_BYTES as u64) - 1);

// ============================================================================
// Level 1 stream table descriptor (section 5.1)
// ============================================================================

define_smmu_reg! {
    /// Level 1 Stream Table Descriptor (`L1STD`).
    pub struct L1Std(u64) => {
        55:6 => l2ptr, set_l2ptr ["L2Ptr"]: u64;
        4:0  => span, set_span ["Span"]: u64;
    }
}

impl L1Std {
    /// `Span` of a descriptor whose second-level table holds `2^STRTAB_SPLIT` entries.
    pub const FULL_SPAN: u64 = (STRTAB_SPLIT as u64) + 1;

    /// Returns the descriptor for the full second-level table page at `leaf_paddr`.
    #[inline]
    pub fn for_leaf(leaf_paddr: u64) -> Self {
        assert_eq!(leaf_paddr & !PAGE_ADDR_MASK, 0);
        Self((leaf_paddr & PAGE_ADDR_MASK) | Self::FULL_SPAN)
    }

    /// Returns `true` if this descriptor points at a second-level table.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.span() != 0
    }

    /// Returns the physical address of the second-level table.
    #[inline]
    pub const fn leaf_paddr(&self) -> u64 {
        self.0 & PAGE_ADDR_MASK
    }
}

// ============================================================================
// Stream table entry (section 5.2)
// ============================================================================

/// Stream configuration (`STE.Config`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SteConfig {
    /// Transactions are aborted and no event is recorded (`0b000`).
    #[default]
    Abort = 0b000,
    /// Stage 1 and stage 2 are bypassed (`0b100`).
    Bypass = 0b100,
    /// Stage 1 translates through the context descriptor; stage 2 is bypassed (`0b101`).
    Stage1 = 0b101,
    /// Stage 2 only (`0b110`). Not used by this driver.
    Stage2 = 0b110,
    /// Stage 1 and stage 2 (`0b111`). Not used by this driver.
    Nested = 0b111,
}

impl SteConfig {
    /// Decodes a raw `Config` field. Values `0b0xx` all behave as `0b000`.
    #[inline]
    pub const fn from_raw(raw: u32) -> Self {
        match raw & 0x7 {
            0b100 => Self::Bypass,
            0b101 => Self::Stage1,
            0b110 => Self::Stage2,
            0b111 => Self::Nested,
            _ => Self::Abort,
        }
    }

    /// Returns a short name for diagnostics.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Abort => "Abort",
            Self::Bypass => "Bypass",
            Self::Stage1 => "Stage1",
            Self::Stage2 => "Stage2",
            Self::Nested => "Nested",
        }
    }
}

define_smmu_reg! {
    /// Stream table entry doubleword 0 (`STE[63:0]`): validity, stream configuration, and the
    /// context descriptor pointer. Everything which depends on a BTI's mode is in this
    /// doubleword.
    pub struct SteDw0(u64) => {
        63:59 => s1cdmax, set_s1cdmax ["S1CDMax"]: u64;
        55:6  => s1contextptr, set_s1contextptr ["S1ContextPtr"]: u64;
        5:4   => s1fmt, set_s1fmt ["S1Fmt"]: u64;
        3:1   => config, set_config ["Config"]: enum SteConfig;
        0:0   => v, set_v ["V"]: bool;
    }
}

impl SteDw0 {
    /// The resting state of a stream no BTI owns: valid, abort, no event recorded.
    #[inline]
    pub fn quiet_abort() -> Self {
        let mut dw = Self(0);
        dw.set_v(true).set_config(SteConfig::Abort);
        dw
    }

    /// Stage 1 and stage 2 bypass.
    #[inline]
    pub fn bypass() -> Self {
        let mut dw = Self(0);
        dw.set_v(true).set_config(SteConfig::Bypass);
        dw
    }

    /// Stage 1 translation through the single context descriptor at `cd_paddr`.
    #[inline]
    pub fn stage1(cd_paddr: u64) -> Self {
        assert_eq!(cd_paddr & !CFG_STRUCT_ADDR_MASK, 0);
        let mut dw = Self(cd_paddr & CFG_STRUCT_ADDR_MASK);
        dw.set_v(true).set_config(SteConfig::Stage1);
        dw
    }

    /// Returns the physical address held in `S1ContextPtr`.
    #[inline]
    pub const fn cd_paddr(&self) -> u64 {
        self.0 & CFG_STRUCT_ADDR_MASK
    }
}

/// `STE.S1DSS` value: a transaction without a SubstreamID is terminated when substreams are in
/// use. Ignored when `S1CDMax == 0`.
pub const STE_S1DSS_TERMINATE: u64 = 0b00;
/// Cacheability value for `STE.S1CIR` and `STE.S1COR`: Write-Back, Read-Allocate.
pub const STE_S1C_CACHE_WBRA: u64 = 0b01;
/// Shareability value for `STE.S1CSH`: Inner Shareable.
pub const STE_SH_INNER: u64 = 0b11;
/// `STE.STRW` value: the stream is a Non-secure EL1 stream.
pub const STE_STRW_NSEL1: u64 = 0b00;
/// `STE.SHCFG` value: use the incoming Shareability attribute.
pub const STE_SHCFG_INCOMING: u64 = 0b01;
/// `STE.PRIVCFG` value: every transaction is treated as unprivileged.
pub const STE_PRIVCFG_UNPRIV: u64 = 0b10;

define_smmu_reg! {
    /// Stream table entry doubleword 1 (`STE[127:64]`): stage 1 attributes and overrides. The
    /// driver writes one constant value here for every entry; see [`SteDw1::driver_constant`].
    pub struct SteDw1(u64) => {
        51:50 => instcfg, set_instcfg ["INSTCFG"]: u64;
        49:48 => privcfg, set_privcfg ["PRIVCFG"]: u64;
        47:46 => nscfg, set_nscfg ["NSCFG"]: u64;
        45:44 => shcfg, set_shcfg ["SHCFG"]: u64;
        40:37 => alloccfg, set_alloccfg ["ALLOCCFG"]: u64;
        36:36 => mtcfg, set_mtcfg ["MTCFG"]: u64;
        35:32 => memattr, set_memattr ["MemAttr"]: u64;
        31:30 => strw, set_strw ["STRW"]: u64;
        29:28 => eats, set_eats ["EATS"]: u64;
        27:27 => s1stalld, set_s1stalld ["S1STALLD"]: u64;
        16:13 => cont, set_cont ["CONT"]: u64;
        12:12 => dre, set_dre ["DRE"]: u64;
        7:6   => s1csh, set_s1csh ["S1CSH"]: u64;
        5:4   => s1cor, set_s1cor ["S1COR"]: u64;
        3:2   => s1cir, set_s1cir ["S1CIR"]: u64;
        1:0   => s1dss, set_s1dss ["S1DSS"]: u64;
    }
}

impl SteDw1 {
    /// Returns the baseline doubleword 1 value written to every stream table entry. It is valid
    /// for an entry in any of the abort, bypass and stage 1 configurations, which is what allows
    /// an entry to move between them with a single store to doubleword 0.
    ///
    /// Note that when `SMMU_IDR1.ATTR_TYPES_OVR != 0` and an SMMU starts disabled (`SMMUEN == 0`)
    /// with `SMMU_GBPA.ABORT == 0`, `SmmuV3::init` copies the bootloader's `SMMU_GBPA` bypass
    /// attribute overrides onto the value returned here before initializing the stream table:
    /// `MTCFG`, `MemAttr`, `ALLOCCFG`, and `SHCFG` when `MTCFG != 0`, or explicit `ALLOCCFG`
    /// (`(ALLOCCFG & 0b1000) != 0`) and `SHCFG` (`SHCFG != 0b00`, avoiding `0b00` Non-shareable on
    /// zero-reset hardware) overrides when `MTCFG == 0`.
    ///
    /// - Context descriptor fetches are Write-Back cacheable and Inner Shareable.
    /// - Every transaction is treated as unprivileged, which is what the access permissions
    ///   built by `common::vmsav8_64` assume, where the hardware can override the privilege a
    ///   device presents (`force_unprivileged` is `true` when `SMMU_IDR1.ATTR_PERMS_OVR` is set;
    ///   `PRIVCFG` is reserved otherwise, and the device's own attribute is used).
    /// - By default, bypassed transactions keep their incoming memory type and Shareability
    ///   (`attr_types_ovr` is `true` when `SMMU_IDR1.ATTR_TYPES_OVR` is set; `SHCFG` is `RES0`
    ///   otherwise and incoming Shareability is used automatically, unless `SmmuV3::init` copies
    ///   `SMMU_GBPA` overrides as noted above).
    /// - Stage 1 stalling is disabled where that is configurable (`stall_disable` is `true` when
    ///   `SMMU_IDR0.STALL_MODEL` reports that both fault models are supported; `S1STALLD` is
    ///   reserved otherwise).
    #[inline]
    pub fn driver_constant(
        stall_disable: bool,
        force_unprivileged: bool,
        attr_types_ovr: bool,
    ) -> Self {
        let mut dw = Self(0);
        dw.set_s1dss(STE_S1DSS_TERMINATE)
            .set_s1cir(STE_S1C_CACHE_WBRA)
            .set_s1cor(STE_S1C_CACHE_WBRA)
            .set_s1csh(STE_SH_INNER)
            .set_s1stalld(stall_disable as u64)
            .set_strw(STE_STRW_NSEL1);
        if attr_types_ovr {
            dw.set_shcfg(STE_SHCFG_INCOMING);
        }
        if force_unprivileged {
            dw.set_privcfg(STE_PRIVCFG_UNPRIV);
        }
        dw
    }
}

// ============================================================================
// Context descriptor (section 5.4)
// ============================================================================

/// `CD.TG0` value: 4 KiB translation granule for the `TTB0` region.
pub const CD_TG0_4K: u64 = 0b00;
/// `CD.TG1` value: 4 KiB translation granule for the `TTB1` region.
pub const CD_TG1_4K: u64 = 0b10;
/// Cacheability value for `CD.IR0` and `CD.OR0`: Write-Back, Read-Allocate, Write-Allocate.
pub const CD_CACHE_WBWA: u64 = 0b01;
/// Shareability value for `CD.SH0`: Inner Shareable.
pub const CD_SH_INNER: u64 = 0b11;
/// `MAIR0` value: attribute 0 is Normal memory, Inner and Outer Write-Back cacheable. Stage 1
/// page descriptors built by `common::vmsav8_64` use attribute index 0.
pub const CD_MAIR0_NORMAL_WB: u64 = 0xff;

define_smmu_reg! {
    /// Context descriptor doubleword 0 (`CD[63:0]`): translation control, validity, fault
    /// handling, and ASID. Everything which depends on a BTI's mode is in this doubleword.
    pub struct CdDw0(u64) => {
        63:48 => asid, set_asid ["ASID"]: u64;
        47:47 => aset, set_aset ["ASET"]: bool;
        46:46 => a, set_a ["A"]: bool;
        45:45 => r, set_r ["R"]: bool;
        44:44 => s, set_s ["S"]: bool;
        43:43 => ha, set_ha ["HA"]: bool;
        42:42 => hd, set_hd ["HD"]: bool;
        41:41 => aa64, set_aa64 ["AA64"]: bool;
        40:40 => pan, set_pan ["PAN"]: bool;
        39:39 => tbi1, set_tbi1 ["TBI1"]: bool;
        38:38 => tbi0, set_tbi0 ["TBI0"]: bool;
        37:37 => uwxn, set_uwxn ["UWXN"]: bool;
        36:36 => wxn, set_wxn ["WXN"]: bool;
        35:35 => affd, set_affd ["AFFD"]: bool;
        34:32 => ips, set_ips ["IPS"]: u64;
        31:31 => v, set_v ["V"]: bool;
        30:30 => epd1, set_epd1 ["EPD1"]: bool;
        29:28 => sh1, set_sh1 ["SH1"]: u64;
        27:26 => or1, set_or1 ["OR1"]: u64;
        25:24 => ir1, set_ir1 ["IR1"]: u64;
        23:22 => tg1, set_tg1 ["TG1"]: u64;
        21:16 => t1sz, set_t1sz ["T1SZ"]: u64;
        15:15 => endi, set_endi ["ENDI"]: bool;
        14:14 => epd0, set_epd0 ["EPD0"]: bool;
        13:12 => sh0, set_sh0 ["SH0"]: u64;
        11:10 => or0, set_or0 ["OR0"]: u64;
        9:8   => ir0, set_ir0 ["IR0"]: u64;
        7:6   => tg0, set_tg0 ["TG0"]: u64;
        5:0   => t0sz, set_t0sz ["T0SZ"]: u64;
    }
}

impl CdDw0 {
    /// Returns doubleword 0 of a valid context descriptor for a 4 KiB granule, AArch64 stage 1
    /// translation of the lower `2^(64 - t0sz)` bytes of the input address space.
    ///
    /// - Walks of the `TTB0` region are enabled, cacheable and Inner Shareable; walks of the
    ///   `TTB1` region are disabled.
    /// - Faults terminate the transaction (no stall). `record` selects whether a fault is also
    ///   recorded in the event queue.
    /// - A fault is reported to the client device as an abort.
    /// - The ASID is in the SMMU's own ASID space (`ASET`), not shared with any PE.
    #[inline]
    pub fn stage1(asid: u16, ips: u32, t0sz: u32, record: bool) -> Self {
        let mut dw = Self(0);
        dw.set_t0sz(t0sz as u64)
            .set_tg0(CD_TG0_4K)
            .set_ir0(CD_CACHE_WBWA)
            .set_or0(CD_CACHE_WBWA)
            .set_sh0(CD_SH_INNER)
            .set_epd0(false)
            .set_t1sz(t0sz as u64)
            .set_tg1(CD_TG1_4K)
            .set_epd1(true)
            .set_v(true)
            .set_ips(ips as u64)
            .set_aa64(true)
            .set_s(false)
            .set_r(record)
            .set_a(true)
            .set_aset(true)
            .set_asid(asid as u64);
        dw
    }
}

define_smmu_reg! {
    /// Context descriptor doubleword 1 (`CD[127:64]`): the `TTB0` translation table base.
    pub struct CdDw1(u64) => {
        55:4 => ttb0, set_ttb0 ["TTB0"]: u64;
        0:0  => nscfg0, set_nscfg0 ["NSCFG0"]: bool;
    }
}

impl CdDw1 {
    /// Returns doubleword 1 for the level 0 translation table page at `root_paddr`.
    #[inline]
    pub fn for_root(root_paddr: u64) -> Self {
        assert_eq!(root_paddr & !PAGE_ADDR_MASK, 0);
        Self(root_paddr & PAGE_ADDR_MASK)
    }

    /// Returns the physical address held in `TTB0`.
    #[inline]
    pub const fn root_paddr(&self) -> u64 {
        self.0 & PAGE_ADDR_MASK
    }
}

define_smmu_reg! {
    /// Context descriptor doubleword 3 (`CD[255:192]`): memory attribute indirection.
    pub struct CdDw3(u64) => {
        63:32 => mair1, set_mair1 ["MAIR1"]: u64;
        31:0  => mair0, set_mair0 ["MAIR0"]: u64;
    }
}

// ============================================================================
// Commands (chapter 4)
// ============================================================================

/// Command opcode: invalidate the cached configuration of one StreamID.
pub const CMD_OP_CFGI_STE: u64 = 0x03;
/// Command opcode: invalidate the cached configuration of a range of StreamIDs.
pub const CMD_OP_CFGI_STE_RANGE: u64 = 0x04;
/// Command opcode: invalidate every stage 1 TLB entry of a VMID.
pub const CMD_OP_TLBI_NH_ALL: u64 = 0x10;
/// Command opcode: invalidate the stage 1 TLB entries of an ASID.
pub const CMD_OP_TLBI_NH_ASID: u64 = 0x11;
/// Command opcode: invalidate the stage 1 TLB entries of an ASID and address (range).
pub const CMD_OP_TLBI_NH_VA: u64 = 0x12;
/// Command opcode: invalidate every Non-secure non-Hyp TLB entry.
pub const CMD_OP_TLBI_NSNH_ALL: u64 = 0x30;
/// Command opcode: synchronize.
pub const CMD_OP_SYNC: u64 = 0x46;

/// `CMD_SYNC.CS` value: no completion signal; software polls the consumer index.
pub const CMD_SYNC_CS_NONE: u64 = 0b00;
/// `TG` value of an address-based invalidation command: 4 KiB granule.
pub const CMD_TLBI_TG_4K: u64 = 0b01;
/// Largest `NUM` field value of a range invalidation command (`NUM + 1` is at most 32).
pub const CMD_TLBI_RANGE_NUM_MAX: u64 = 31;

define_smmu_reg! {
    /// Command doubleword 0. Which fields apply depends on the opcode.
    pub struct CmdDw0(u64) => {
        63:48 => asid, set_asid ["ASID"]: u64;
        47:32 => vmid, set_vmid ["VMID"]: u64;
        24:20 => scale, set_scale ["SCALE"]: u64;
        16:12 => num, set_num ["NUM"]: u64;
        13:12 => cs, set_cs ["CS"]: u64;
        7:0   => opcode, set_opcode ["Opcode"]: u64;
    }
}

impl CmdDw0 {
    /// Returns the StreamID of a configuration invalidation command (bits `[63:32]`).
    #[inline]
    pub const fn stream_id(&self) -> u32 {
        (self.0 >> 32) as u32
    }
}

define_smmu_reg! {
    /// Command doubleword 1. Which fields apply depends on the opcode.
    pub struct CmdDw1(u64) => {
        63:12 => addr_page, set_addr_page ["Address"]: u64;
        11:10 => tg, set_tg ["TG"]: u64;
        9:8   => ttl, set_ttl ["TTL"]: u64;
        4:0   => range, set_range ["Range"]: u64;
        0:0   => leaf, set_leaf ["Leaf"]: bool;
    }
}

/// One 16-byte command queue entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cmd {
    /// Doubleword 0, holding the opcode.
    pub dw0: CmdDw0,
    /// Doubleword 1.
    pub dw1: CmdDw1,
}

impl Cmd {
    #[inline]
    fn with_opcode(opcode: u64) -> Self {
        let mut cmd = Self::default();
        cmd.dw0.set_opcode(opcode);
        cmd
    }

    /// `CMD_CFGI_STE(StreamID, Leaf)`: invalidates the cached stream table entry of `stream_id`
    /// and every context descriptor cached through it. With `leaf == false`, also invalidates
    /// cached level 1 stream table descriptors on the path to the entry.
    #[inline]
    pub fn cfgi_ste(stream_id: u32, leaf: bool) -> Self {
        let mut cmd = Self::with_opcode(CMD_OP_CFGI_STE);
        cmd.dw0 = CmdDw0::from_value(cmd.dw0.reg_value() | ((stream_id as u64) << 32));
        cmd.dw1.set_leaf(leaf);
        cmd
    }

    /// `CMD_CFGI_ALL`: invalidates all cached configuration (`CMD_CFGI_STE_RANGE` with
    /// `Range == 31`).
    #[inline]
    pub fn cfgi_all() -> Self {
        let mut cmd = Self::with_opcode(CMD_OP_CFGI_STE_RANGE);
        cmd.dw1.set_range(31);
        cmd
    }

    /// `CMD_TLBI_NH_ASID(VMID = 0, ASID)`.
    #[inline]
    pub fn tlbi_nh_asid(asid: u16) -> Self {
        let mut cmd = Self::with_opcode(CMD_OP_TLBI_NH_ASID);
        cmd.dw0.set_asid(asid as u64);
        cmd
    }

    /// `CMD_TLBI_NH_VA(VMID = 0, ASID, Addr, Leaf)` for the single 4 KiB page at `va`.
    #[inline]
    pub fn tlbi_nh_va(asid: u16, va: u64, leaf: bool) -> Self {
        let mut cmd = Self::with_opcode(CMD_OP_TLBI_NH_VA);
        cmd.dw0.set_asid(asid as u64);
        cmd.dw1.set_addr_page(va >> 12).set_leaf(leaf);
        cmd
    }

    /// `CMD_TLBI_NH_VA` in its range form (requires `SMMU_IDR3.RIL`): invalidates
    /// `(num + 1) << scale` pages of 4 KiB starting at `va`.
    #[inline]
    pub fn tlbi_nh_va_range(asid: u16, va: u64, scale: u32, num: u32, leaf: bool) -> Self {
        debug_assert!((num as u64) <= CMD_TLBI_RANGE_NUM_MAX);
        debug_assert!(scale <= 31);
        let mut cmd = Self::tlbi_nh_va(asid, va, leaf);
        cmd.dw0.set_scale(scale as u64).set_num(num as u64);
        cmd.dw1.set_tg(CMD_TLBI_TG_4K);
        cmd
    }

    /// `CMD_TLBI_NSNH_ALL`.
    #[inline]
    pub fn tlbi_nsnh_all() -> Self {
        Self::with_opcode(CMD_OP_TLBI_NSNH_ALL)
    }

    /// `CMD_SYNC` with no completion signal.
    #[inline]
    pub fn sync() -> Self {
        let mut cmd = Self::with_opcode(CMD_OP_SYNC);
        cmd.dw0.set_cs(CMD_SYNC_CS_NONE);
        cmd
    }
}

// ============================================================================
// Event records (section 7.3)
// ============================================================================

/// Event number: a transaction's StreamID is outside the stream table.
pub const EVT_C_BAD_STREAMID: u32 = 0x02;
/// Event number: an external abort on fetching a stream table entry.
pub const EVT_F_STE_FETCH: u32 = 0x03;
/// Event number: the stream table entry is invalid or misconfigured.
pub const EVT_C_BAD_STE: u32 = 0x04;
/// Event number: a transaction without a SubstreamID on a stream configured to terminate them.
pub const EVT_F_STREAM_DISABLED: u32 = 0x06;
/// Event number: an external abort on fetching a context descriptor.
pub const EVT_F_CD_FETCH: u32 = 0x09;
/// Event number: the context descriptor is invalid or misconfigured.
pub const EVT_C_BAD_CD: u32 = 0x0a;
/// Event number: an external abort on a translation table walk.
pub const EVT_F_WALK_EABT: u32 = 0x0b;
/// Event number: translation fault.
pub const EVT_F_TRANSLATION: u32 = 0x10;
/// Event number: address size fault.
pub const EVT_F_ADDR_SIZE: u32 = 0x11;
/// Event number: access flag fault.
pub const EVT_F_ACCESS: u32 = 0x12;
/// Event number: permission fault.
pub const EVT_F_PERMISSION: u32 = 0x13;
/// Event number: conflicting TLB entries.
pub const EVT_F_TLB_CONFLICT: u32 = 0x20;
/// Event number: conflicting cached configuration.
pub const EVT_F_CFG_CONFLICT: u32 = 0x21;

/// Event number: unsupported upstream transaction.
pub const EVT_F_UUT: u32 = 0x01;
/// Event number: an ATS translation request on a stream which may not make one.
pub const EVT_F_BAD_ATS_TREQ: u32 = 0x05;
/// Event number: an ATS Translated transaction on a stream which may not make one.
pub const EVT_F_TRANSL_FORBIDDEN: u32 = 0x07;
/// Event number: a SubstreamID the stream's configuration cannot take.
pub const EVT_C_BAD_SUBSTREAMID: u32 = 0x08;

/// Returns the specification's name for event number `code`.
pub const fn event_code_to_string(code: u32) -> &'static str {
    match code {
        EVT_F_UUT => "F_UUT",
        EVT_C_BAD_STREAMID => "C_BAD_STREAMID",
        EVT_F_STE_FETCH => "F_STE_FETCH",
        EVT_C_BAD_STE => "C_BAD_STE",
        EVT_F_BAD_ATS_TREQ => "F_BAD_ATS_TREQ",
        EVT_F_STREAM_DISABLED => "F_STREAM_DISABLED",
        EVT_F_TRANSL_FORBIDDEN => "F_TRANSL_FORBIDDEN",
        EVT_C_BAD_SUBSTREAMID => "C_BAD_SUBSTREAMID",
        EVT_F_CD_FETCH => "F_CD_FETCH",
        EVT_C_BAD_CD => "C_BAD_CD",
        EVT_F_WALK_EABT => "F_WALK_EABT",
        EVT_F_TRANSLATION => "F_TRANSLATION",
        EVT_F_ADDR_SIZE => "F_ADDR_SIZE",
        EVT_F_ACCESS => "F_ACCESS",
        EVT_F_PERMISSION => "F_PERMISSION",
        EVT_F_TLB_CONFLICT => "F_TLB_CONFLICT",
        EVT_F_CFG_CONFLICT => "F_CFG_CONFLICT",
        _ => "UNKNOWN",
    }
}

define_smmu_reg! {
    /// Event record doubleword 0: event number and the stream it concerns.
    pub struct EventDw0(u64) => {
        63:32 => stream_id, set_stream_id ["StreamID"]: u64;
        31:12 => substream_id, set_substream_id ["SubstreamID"]: u64;
        11:11 => ssv, set_ssv ["SSV"]: bool;
        7:0   => code, set_code ["Code"]: u64;
    }
}

define_smmu_reg! {
    /// Event record doubleword 1 of a translation-related fault (`F_TRANSLATION`, `F_ADDR_SIZE`,
    /// `F_ACCESS`, `F_PERMISSION`). Other events lay this doubleword out differently.
    pub struct EventDw1(u64) => {
        41:40 => class, set_class ["CLASS"]: u64;
        39:39 => s2, set_s2 ["S2"]: bool;
        35:35 => rnw, set_rnw ["RnW"]: bool;
        34:34 => ind, set_ind ["InD"]: bool;
        33:33 => pnu, set_pnu ["PnU"]: bool;
        31:31 => stall, set_stall ["Stall"]: bool;
        15:0  => stag, set_stag ["STAG"]: u64;
    }
}

/// One 32-byte event queue record, copied out of the queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventRecord {
    /// The record's four doublewords.
    pub dw: [u64; EVENT_DWORDS],
}

impl EventRecord {
    /// Returns the event number.
    #[inline]
    pub const fn code(&self) -> u32 {
        EventDw0::from_value(self.dw[0]).code() as u32
    }

    /// Returns the StreamID of the transaction which caused the event.
    #[inline]
    pub const fn stream_id(&self) -> u32 {
        EventDw0::from_value(self.dw[0]).stream_id() as u32
    }

    /// Returns the fault syndrome doubleword, decoded as for a translation-related fault.
    #[inline]
    pub const fn syndrome(&self) -> EventDw1 {
        EventDw1::from_value(self.dw[1])
    }

    /// Returns the input address of the transaction which caused the event.
    #[inline]
    pub const fn input_addr(&self) -> u64 {
        self.dw[2]
    }

    /// Returns `true` if the event is a stage 1 translation-related fault: the device accessed
    /// an address it has no mapping, or insufficient permission, for.
    #[inline]
    pub const fn is_translation_fault(&self) -> bool {
        matches!(self.code(), EVT_F_TRANSLATION | EVT_F_ADDR_SIZE | EVT_F_ACCESS | EVT_F_PERMISSION)
    }
}
