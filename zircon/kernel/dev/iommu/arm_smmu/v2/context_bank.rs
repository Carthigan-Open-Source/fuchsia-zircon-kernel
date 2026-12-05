// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv2 Context Bank (`CBARn`, `CBA2Rn`, `SMMU_CBn_*`) state and hardware programming.
//!
//! -- Notes about TLB invalidation operations --
//!
//! Barriers:
//!
//! TLB operations are generally performed after making changes to the Page Table Entries (PTEs)
//! in RAM, to either define a new mapping in, or to remove an existing mapping from, a device's
//! address space.
//!
//! In either case, it is important to make sure that after we make changes to the PTEs:
//!
//! 1) The changes have been flushed from the CPU's data cache to physical memory, so that the HW
//!    is guaranteed to see the new values the next time it goes to physical memory to perform a
//!    page table walk.
//! 2) TLB entries for the region of the device's address space have been properly invalidated
//!    after changes to the PTEs are made and before other code starts to run.
//!
//! For #1, it is expected that anyone manipulating page table entries in RAM will perform a
//! `clean_dcache_range` on all of the pages which they manipulated as part of their PTE
//! maintenance _before_ TLB invalidation takes place. This is handled by [`DeviceAspace`].
//! Additionally, the ARM64 implementation of `CleanDataCacheRange` ends with a `dsb sy` barrier
//! ensuring that all modified bytes must be flushed all of the way to physical memory before
//! subsequent instructions are allowed to execute.
//!
//! For #2, all of the TLB invalidation operations end by calling
//! [`ContextBank::tlb_sync_invalidate_operation`], which ends by calling
//! [`SmmuEnv::device_memory_barrier`]. On ARM64 Zircon, this issues a `dsb sy` instruction, as is
//! suggested by section 5.4.2 of the ARM SMMUv2 spec. This ensures that all requested TLB entries
//! have been properly invalidated before execution continues. This avoids potential hazards such
//! as returning a page of memory to the PMM which is still referenced by a stale table-entry in
//! the TLBs, despite having been invalidated in the PTEs residing in physical memory.
//!
//! ASIDs:
//!
//! All context banks managed by the SMMU driver are assigned a unique ASID during initialization.
//! This is for a couple of reasons, but the most important is to avoid any potential of TLB
//! aliasing, as alluded to by the ARM SMMUv2 spec. TLB behavior requirements are discussed in
//! sections 2.5 and 2.6, however this discussion is far from clear, precise, and obvious. What
//! determines if a TLB cache hit happens? It depends on the precise definition of a Translation
//! Context, vs. a Translation Context Bank, vs a Translation Regime, vs a set of "attributes" vs
//! a "TLB tag" and so on.
//!
//! There is one statement made (immediately before section 2.5.1) which does seem unusually
//! clear. It reads:
//!
//! > If multiple context banks have the same attributes but describe different translations, the
//! > results of a TLB lookup are UNPREDICTABLE. For example, where two context banks use the same
//! > ASID and VMID, each context bank might use TLB entries that are intended to be used by the
//! > other context bank.
//!
//! To avoid any chance of two context banks accidentally colliding over TLB entries for each
//! other, we ensure that all context bank hardware has a unique ASID assigned to it during
//! startup, and we make sure that all TLB entries have been invalidated (globally) at the end of
//! initialization. Following this, we can target all of the TLB entries for a given context bank
//! for invalidation using the unique ASID we have assigned to that context bank.

use debug::dprintf;
use fbl::{DoublyLinkedListContainable, DoublyLinkedListNode, Recyclable, UniquePtr};
use kalloc::AllocError;
use zx_status::Status;

use crate::arm_smmu::common::utils::poll_until;
use crate::arm_smmu::common::{
    ArmSmmuMode, DEFAULT_TCR_T0SZ, DEFAULT_TTBR0_ADDR_SPACE_SZ, DeviceAspace, PAGE_MASK,
    PAGE_SHIFT, PAGE_SIZE, SmmuEnv, TlbInvalidator,
};
use crate::arm_smmu::v2::reg_shadow::RegShadow;
use crate::arm_smmu::v2::registers::gr1::{
    Cba2r, Cba2rVa64, Cbar, CbarS1TS2Bypass, CbarType, Cbfrsynra,
};
use crate::arm_smmu::v2::registers::s1cbr::{
    ContextidrEae1, Far, Fsr, Fsynr0, Mair0, Mair1, Sctlr, Tcr, Tcr2, Tcr32Bit, Tcr64Bit,
    TcrExt32Bit, TcrIps, TcrIrg0, TcrOrg0, TcrSh0, TcrTg0, TcrTg1, Tlbiasid, TlbivaAArch64,
    Tlbstatus, Tlbsync, Ttbr0_32Bit, Ttbr0_64Bit, Ttbr0Ext32Bit, Ttbr1_32Bit, Ttbr1_64Bit,
    Ttbr1Ext32Bit,
};
use crate::arm_smmu::v2::registers::{SmmuMmio, s2cbr};
use crate::arm_smmu::v2::utils::{
    AddrMode, BtiMode, SmmuController, arm_cbar_type_to_string, arm_smmu_mode_to_string,
    bti_mode_to_string,
};

// We need to allocate a unique ASID for every context bank in the system that we control. For now,
// we just use a context bank's index with some upper bits set in it.
//
// TODO(johngro): We need to make sure that when we come out of the bootloaders and claim the
// hardware, that we do not end up adopting any hardware which is using one of the ASIDs we plan to
// use. Currently, we have no reference hardware which enters the kernel with the hardware
// configured to perform address translation at all, so it isn't an issue yet. Some day, however,
// we should take the time to provide a 100% guarantee that there will be no collisions.

/// Reserved ASID value (`0xFFFF`) assigned to disabled `TTBR` registers so no transaction can hit
/// the TLB cache.
pub const UNUSED_ASID: u16 = 0xFFFF;

/// `MAIRn` attribute encoding for normal memory, inner and outer write-back cacheable.
pub const MAIR_ATTR_NORMAL_WB: u32 = 0xff;

/// `CBAR.MemAttr` value with which the stage 2 attribute step of a stage 1 bank changes
/// nothing: inner and outer write-back, the weakest memory type. See [`ContextBank::cbar_stage1`].
pub const CBAR_MEMATTR_NO_EFFECT: u32 = 0b1111;
/// `CBAR.BPSHCFG` value with which the stage 2 attribute step of a stage 1 bank changes
/// nothing: non-shareable, the weakest. See [`ContextBank::cbar_stage1`].
pub const CBAR_BPSHCFG_NON_SHAREABLE: u32 = 0b11;

/// `TCR2.SEP` value: take the sign bit of an input address from where the upstream bus has it
/// (IHI 0062D.c sections 1.6.4 and 16.5.39). See `ContextBank::disable_regs_before_ttbr`.
pub const TCR2_SEP_UPSTREAM: u32 = 0b111;

/// Fixed upper byte (`0x5A00`) ORed with `cb_ndx` to form a unique 16-bit ASID per Context Bank.
pub const UPPER_ASID_BITS: u16 = 0x5A00;

/// Mask (`0xFF00`) covering the fixed upper bits of a Context Bank ASID.
pub const UPPER_ASID_MASK: u16 = 0xFF00;

/// Page-count threshold above which [`ContextBank::tlb_invalidate_region`] invalidates the entire
/// ASID instead of issuing per-page `TLBIVA` operations.
pub const INVALIDATE_ALL_PAGE_COUNT_THRESHOLD: u64 = 256;

/// Info fetched from the `TCR` and `TTBRn` registers describing how a translation table base
/// register is configured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TtbrInfo {
    /// Whether translation table walking via this TTBR is enabled.
    pub enabled: bool,
    /// Log2 of the translation granule size in bytes (`12` for 4 KiB, `14` for 16 KiB, `16` for
    /// 64 KiB).
    pub granule_size_bits: u32,
    /// Lowest valid virtual address covered by this TTBR region.
    pub first_valid_addr: u64,
    /// Highest valid virtual address covered by this TTBR region.
    pub last_valid_addr: u64,
    /// Physical base address of the root translation table.
    pub ttbr_paddr: u64,
}

/// [`TlbInvalidator`] adapter that forwards page/region invalidations from [`DeviceAspace`] to a
/// [`ContextBank`].
pub(crate) struct ContextBankInvalidator<'a>(&'a ContextBank);

impl TlbInvalidator for ContextBankInvalidator<'_> {
    #[inline]
    fn invalidate(&mut self, base: u64, size: u64) {
        // Zero size means flush everything for this ASID; otherwise flush the requested range.
        if size == 0 {
            self.0.tlb_invalidate_by_asid();
        } else {
            self.0.tlb_invalidate_region(base, size);
        }
    }
}

/// Representation of a single SMMUv2 Translation Context Bank (`CBARn`, `CBA2Rn`, and Context Bank
/// register page `cb_ndx`).
#[derive(DoublyLinkedListContainable, Recyclable)]
pub struct ContextBank {
    #[dll_node]
    list_node: DoublyLinkedListNode<ContextBank>,
    cb_ndx: u32,
    mode: BtiMode,
    gr1_base: SmmuMmio,
    cb_base: SmmuMmio,
    addr_mode: AddrMode,
    ttbrs: [TtbrInfo; 2],
    // The stage 1 output address size to program when this bank translates.
    pa_size: TcrIps,
    // The stage 1 `TCR.T0SZ` value (`64 - max_iova_bits`) to program on this bank.
    t0sz: u32,
}

// SAFETY: The only `!Send` field of `ContextBank` is `list_node: DoublyLinkedListNode<ContextBank>`
// (which contains `UnsafeCell<NodeLinks<Self>>`). `ContextBank` and any intrusive list containing
// it are only accessed or transferred across threads while holding the owning `SmmuV2` or
// `SmmuV2Bti` synchronization lock.
unsafe impl Send for ContextBank {}

impl Drop for ContextBank {
    #[inline]
    fn drop(&mut self) {
        debug_assert!(!self.list_node.in_container());
        debug_assert!(self.gr1_base.is_null());
        debug_assert!(self.cb_base.is_null());
        debug_assert!(self.mode == BtiMode::Shutdown);
    }
}

impl ContextBank {
    /// Default `TCR.T0SZ` value (`16`) configuring a 48-bit device address space.
    pub const DEFAULT_TCR_T0SZ: u32 = DEFAULT_TCR_T0SZ;

    /// Default `TTBR0` stage-1 device address space size in bytes (`1 << 48`).
    pub const DEFAULT_TTBR0_ADDR_SPACE_SZ: u64 = DEFAULT_TTBR0_ADDR_SPACE_SZ;

    /// Reserved ASID value (`0xFFFF`) assigned to disabled `TTBR` registers.
    pub const UNUSED_ASID: u16 = UNUSED_ASID;

    /// Fixed upper byte (`0x5A00`) ORed with `cb_ndx` to form a unique 16-bit ASID.
    pub const UPPER_ASID_BITS: u16 = UPPER_ASID_BITS;

    /// Mask (`0xFF00`) covering the fixed upper bits of a Context Bank ASID.
    pub const UPPER_ASID_MASK: u16 = UPPER_ASID_MASK;

    /// Constructs a new, uninitialized [`ContextBank`] for hardware context bank index `cb_ndx`.
    #[inline]
    const fn new(cb_ndx: u32) -> Self {
        Self {
            list_node: DoublyLinkedListNode::new(),
            cb_ndx,
            mode: BtiMode::Invalid,
            gr1_base: SmmuMmio::null(),
            cb_base: SmmuMmio::null(),
            addr_mode: AddrMode::Invalid,
            pa_size: TcrIps::Bits32,
            t0sz: DEFAULT_TCR_T0SZ,
            ttbrs: [
                TtbrInfo {
                    enabled: false,
                    granule_size_bits: 0,
                    first_valid_addr: 0,
                    last_valid_addr: 0,
                    ttbr_paddr: 0,
                },
                TtbrInfo {
                    enabled: false,
                    granule_size_bits: 0,
                    first_valid_addr: 0,
                    last_valid_addr: 0,
                    ttbr_paddr: 0,
                },
            ],
        }
    }

    /// Returns the hardware index (`0..num_cbs`) of this Context Bank.
    #[inline]
    pub(crate) const fn cb_ndx(&self) -> u32 {
        self.cb_ndx
    }

    /// Returns the current [`BtiMode`] of this Context Bank.
    #[inline]
    pub(crate) const fn mode(&self) -> BtiMode {
        self.mode
    }

    /// Returns the current [`AddrMode`] of this Context Bank.
    #[inline]
    pub(crate) const fn addr_mode(&self) -> AddrMode {
        self.addr_mode
    }

    /// Returns the `GR1` MMIO bank handle associated with this Context Bank.
    #[inline]
    pub(in crate::arm_smmu) const fn gr1_base(&self) -> SmmuMmio {
        self.gr1_base
    }

    /// Returns the per-Context-Bank (`SMMU_CBn_BASE`) MMIO bank handle.
    #[inline]
    pub(in crate::arm_smmu) const fn cb_base(&self) -> SmmuMmio {
        self.cb_base
    }

    /// Returns the two [`TtbrInfo`] descriptors (`TTBR0` and `TTBR1`) for this Context Bank.
    #[inline]
    pub(crate) const fn ttbrs(&self) -> &[TtbrInfo; 2] {
        &self.ttbrs
    }

    /// Returns `true` if this Context Bank is currently linked into an intrusive doubly-linked
    /// list.
    #[inline]
    pub(crate) fn in_container(&self) -> bool {
        self.list_node.in_container()
    }

    /// Computes the unique 16-bit ASID assigned to hardware context bank `cb_ndx`.
    #[inline]
    pub(crate) fn asid_for_cb_ndx(cb_ndx: u32) -> u16 {
        debug_assert!(cb_ndx <= 0xFF);
        (cb_ndx as u16) | Self::UPPER_ASID_BITS
    }

    /// Returns the unique 16-bit ASID assigned to this Context Bank.
    #[inline]
    pub(crate) fn asid(&self) -> u16 {
        Self::asid_for_cb_ndx(self.cb_ndx)
    }

    /// Records the `TTBR0` bookkeeping fields from an attached [`DeviceAspace`].
    ///
    /// Called by `SmmuV2Bti` during BTI construction when attaching a newly created stage-1 address
    /// space to its Context Bank.
    #[inline]
    pub(crate) fn attach_aspace(&mut self, aspace: &DeviceAspace) {
        debug_assert_eq!(self.ttbrs[0].ttbr_paddr, 0);
        self.ttbrs[0].granule_size_bits = aspace.granule_size_bits();
        self.ttbrs[0].first_valid_addr = aspace.first_valid_address();
        self.ttbrs[0].last_valid_addr = aspace.last_valid_address();
        self.ttbrs[0].ttbr_paddr = aspace.root_tt_paddr();
    }

    /// Updates this Context Bank's `TCR.T0SZ` (and `TTBR0` when an address space's root table was
    /// promoted from `L0` to `L1`) on the first power-on of an off-at-boot SMMUv2 once hardware
    /// `IDR2.UBS` is probed (replacing the provisional 32-bit `T0SZ`).
    ///
    /// This precondition is load-bearing: before finalization, `RegShadow` holds the provisional
    /// `T0SZ = 32` paired with an `L0` root (which VMSAv8-64 would walk from `L1`), and on a live
    /// bank hardware could walk the already-returned old `L0` page between the `TCR` and `TTBR0`
    /// writes. Must therefore be called while the bank's `RegShadow` is not yet live
    /// (`!shadow.bank_live(cb_ndx)`), immediately before `RegShadow::hw_replay_bank`.
    pub(crate) fn update_iova_bits(&mut self, actual_bits: u32, aspace: Option<&DeviceAspace>) {
        debug_assert!((32..=48).contains(&actual_bits));
        // Off-at-boot instances never adopt bootloader banks.
        debug_assert_ne!(self.mode, BtiMode::Adopted);
        if self.mode == BtiMode::Shutdown {
            return;
        }
        let new_t0sz = 64 - actual_bits;
        self.t0sz = new_t0sz;
        if let Some(aspace) = aspace {
            self.ttbrs[0].first_valid_addr = aspace.first_valid_address();
            self.ttbrs[0].last_valid_addr = aspace.last_valid_address();
            self.ttbrs[0].ttbr_paddr = aspace.root_tt_paddr();
        }
        Tcr64Bit::read_from(&self.cb_base).set_t0sz(new_t0sz).write_to(&self.cb_base);
        if self.mode == BtiMode::Translation {
            debug_assert_ne!(self.ttbrs[0].ttbr_paddr, 0);
            Ttbr0_64Bit::from_value(0)
                .set_asid(self.asid() as u64)
                .set_base_addr_from_value(self.ttbrs[0].ttbr_paddr)
                .write_to(&self.cb_base);
        }
    }

    /// Enables context fault interrupts (`SCTLR.CFIE = 1`) for this Context Bank.
    #[inline]
    pub(crate) fn enable_fault_interrupt(&mut self) {
        Sctlr::read_from(&self.cb_base).set_cfie(1).write_to(&self.cb_base);
    }

    /// Disables context fault interrupts (`SCTLR.CFIE = 0`) for this Context Bank.
    #[inline]
    pub(crate) fn disable_fault_interrupt(&mut self) {
        Sctlr::read_from(&self.cb_base).set_cfie(0).write_to(&self.cb_base);
    }

    /// Returns a [`ContextBankInvalidator`] implementing [`TlbInvalidator`] for [`DeviceAspace`]
    /// map/unmap operations.
    #[inline]
    pub(crate) const fn make_inval_op(&self) -> ContextBankInvalidator<'_> {
        ContextBankInvalidator(self)
    }

    /// Issues a `TLBSYNC` operation on `cb_base`, spins until `TLBSTATUS.SACTIVE == 0`, and
    /// executes a `DeviceMemoryBarrier` (`dsb sy`).
    fn tlb_sync_invalidate_operation(cb_base: &SmmuMmio) {
        SmmuEnv::assert_may_block("SMMUv2 TLB sync");
        Tlbsync::from_value(0).write_to(cb_base);
        // The wait is bounded, and starts once the hardware has been asked. Every caller is a
        // thread holding only mutexes (context faults are handled by the fault worker, not in
        // the interrupt handler), so the wait can behave: it spins for as long as the hardware
        // normally takes, then sleeps with bounded backoff between polls, and if the hardware has
        // still not answered after `POLL_TIMEOUT_NS` it panics. There is nothing else to do with
        // an SMMU which has stopped answering: memory whose invalidation has not completed cannot
        // be released.
        if !poll_until(|| Tlbstatus::read_from(cb_base).sactive() == 0) {
            panic!(
                "SMMUv2 context bank at {:#x} : TLB sync did not complete (TLBSTATUS {:#x})",
                cb_base.base(),
                Tlbstatus::read_from(cb_base).reg_value()
            );
        }

        // See Section 5.4.2 "TLB maintenance operation processing"'s SYNC assembly example. We
        // need a `dsb sy` instruction following this operation.
        SmmuEnv::device_memory_barrier();
    }

    /// Posts, without synchronizing, the invalidation of every TLB entry tagged `asid`.
    fn tlb_post_invalidate_by_asid_at(asid: u16, cb_base: &SmmuMmio) {
        Tlbiasid::from_value(0).set_asid(asid as u32).write_to(cb_base);
    }

    /// Invalidates all TLB entries tagged with `asid` via `cb_base` and synchronizes completion.
    fn tlb_invalidate_by_asid_at(asid: u16, cb_base: &SmmuMmio) {
        // Note that the `asid` passed here does not necessarily have to be the same as the ASID
        // assigned to this context bank in the registers pointed to by `cb_base`, however they
        // currently always should be.
        Self::tlb_post_invalidate_by_asid_at(asid, cb_base);
        Self::tlb_sync_invalidate_operation(cb_base);
    }

    /// Invalidates all TLB entries tagged with this Context Bank's ASID and synchronizes
    /// completion.
    #[inline]
    pub(crate) fn tlb_invalidate_by_asid(&self) {
        Self::tlb_invalidate_by_asid_at(self.asid(), &self.cb_base);
    }

    /// Invalidates TLB entries covering `[base_va, base_va + size)` for `asid` via `cb_base` and
    /// synchronizes completion.
    fn tlb_invalidate_region_at(base_va: u64, size: u64, asid: u16, cb_base: &SmmuMmio) {
        debug_assert_eq!(base_va & PAGE_MASK, 0);
        debug_assert_eq!(size & PAGE_MASK, 0);

        // If the number of page entries to invalidate is below our (arbitrary) acceptable
        // threshold, invalidate TLB entries based on device virtual addresses. Otherwise, simply
        // invalidate the entire TLB for this context bank.
        let page_count = size >> PAGE_SHIFT;
        if page_count > INVALIDATE_ALL_PAGE_COUNT_THRESHOLD {
            Self::tlb_invalidate_by_asid_at(asid, cb_base);
        } else {
            // TODO(johngro): Figure out exactly what rules our behavior has to conform to here.
            // Specifically, how many individual virtual address invalidate operations are we
            // allowed to queue before we must throttle ourselves, either by explicitly sync'ing
            // queued operations, or via some other mechanism.
            //
            // Section 5.4.2 "TLB maintenance operation processing" of the SMMUv2 docs says a
            // couple of different things on this topic. Specifically, they say:
            //
            // > An SMMU must accept an unbounded number of memory-mapped TLB maintenance
            // > operations without relying on the forward progress of client transactions.
            //
            // Which seems to imply that there is no limit. We are free to queue VA invalidate
            // operations as much as we want. But, just after this they say:
            //
            // > Note: Software must ensure that it limits the number of TLB Invalidate and SYNC
            // > operations issued to the same TLB invalidation resource. Failure to adhere to this
            // > can result in a situation where new operations are continuously added at a rate
            // > that prevents all operations being completed, preventing the TLB status from
            // > reporting that the context bank is inactive.
            //
            // But they provide no guidance as to what this limit should be. Are we limited in the
            // number of VA invalidate operations we are allowed to post before syncing, or are
            // they just saying "hey, be careful: if you are constantly invalidating your TLBs, you
            // can run into a situation where no one ever sees the SYNC state of their invalidation
            // operation complete"?
            //
            // We assume the latter, and that we can queue as many VA invalidate operations as we
            // want before sync, but it would be good to confirm this.
            let final_va = base_va + size;
            let mut va = base_va;
            while va < final_va {
                TlbivaAArch64::from_value(0)
                    .set_asid(asid as u64)
                    .set_address(va)
                    .write_to(cb_base);
                va += PAGE_SIZE;
            }
            Self::tlb_sync_invalidate_operation(cb_base);
        }
    }

    /// Invalidates TLB entries covering `[base_va, base_va + size)` for this Context Bank's ASID
    /// and synchronizes completion.
    #[inline]
    pub(crate) fn tlb_invalidate_region(&self, base_va: u64, size: u64) {
        Self::tlb_invalidate_region_at(base_va, size, self.asid(), &self.cb_base);
    }

    /// Allocates a [`UniquePtr<ContextBank>`] and caches `smmu.gr1_base()` and
    /// `smmu.get_cb_base(cb_ndx)`.
    fn create<S: SmmuController>(smmu: &S, cb_ndx: u32) -> Result<UniquePtr<Self>, Status> {
        let mut cb =
            UniquePtr::try_new(Self::new(cb_ndx)).map_err(|AllocError| Status::NO_MEMORY)?;

        // Cache references to the base addresses for our registers. While we exist, we are the
        // only thing allowed to write to them. Specifically, we own all of the registers in
        // context bank register page #cb_ndx, and the following registers in global register
        // space 1:
        //
        // + CBAR(cb_ndx)
        // + CBA2R(cb_ndx)
        // + CBFRSYNRA(cb_ndx)
        cb.gr1_base = smmu.gr1_base();
        cb.cb_base = smmu.get_cb_base(cb_ndx);
        cb.pa_size = smmu.stage1_output_size();
        cb.t0sz = smmu.stage1_t0sz();
        Ok(cb)
    }

    /// Validates `cb_ndx`, allocates a [`UniquePtr<ContextBank>`], and disables its hardware
    /// registers.
    pub(in crate::arm_smmu) fn create_and_lockdown<S: SmmuController>(
        smmu: &S,
        cb_ndx: u32,
    ) -> Result<UniquePtr<Self>, Status> {
        Self::validate_ndx(smmu, cb_ndx)?;
        let cb = Self::create(smmu, cb_ndx)?;
        Self::disable_regs(cb.gr1_base, cb.cb_base, cb.cb_ndx, cb.pa_size, cb.t0sz);
        Ok(cb)
    }

    /// Gives up a context bank which was adopted from the bootloader, without touching it.
    ///
    /// For the paths on which a bank was adopted but the BTI which would have held it could not
    /// be created. The registers are left as the bootloader had them; this only puts the object
    /// into the state its destructor expects.
    pub(crate) fn abandon_adoption(&mut self) {
        debug_assert_eq!(self.mode, BtiMode::Adopted);
        self.gr1_base = SmmuMmio::null();
        self.cb_base = SmmuMmio::null();
        self.mode = BtiMode::Shutdown;
    }

    /// Validates `cb_ndx`, allocates a [`UniquePtr<ContextBank>`], and adopts its initial state
    /// from the existing hardware registers.
    pub(in crate::arm_smmu) fn create_and_adopt<S: SmmuController>(
        smmu: &S,
        cb_ndx: u32,
    ) -> Result<UniquePtr<Self>, Status> {
        Self::validate_ndx(smmu, cb_ndx)?;
        let mut cb = Self::create(smmu, cb_ndx)?;
        if let Err(status) = cb.adopt_register_state(smmu) {
            // `create` initialized `cb.gr1_base` and `cb.cb_base`. Reset these fields and set
            // `cb.mode` to `BtiMode::Shutdown` before `cb` is dropped so `Drop`'s debug assertions
            // do not trip on the adoption error path.
            cb.gr1_base = SmmuMmio::null();
            cb.cb_base = SmmuMmio::null();
            cb.mode = BtiMode::Shutdown;
            return Err(status);
        }
        Ok(cb)
    }

    /// Computes the effective address space size in bytes for `mode`.
    ///
    /// Accesses registers when `mode == BtiMode::Translation` and should only be called from a
    /// `ContextBank`'s owning BTI with the BTI's lock held.
    fn aspace_size_for_mode(&self, mode: BtiMode) -> u64 {
        if mode == BtiMode::Translation {
            // We currently only support AArch64 addressing, and only ever use the bottom half of
            // our address space (via TTBR0). Computing the effective size of our address space can
            // be done using TCR.T0SZ with the formula:
            //
            // size = 2**(64 - TCR.T0SZ)
            //
            // See Section 1.5.1 "Defining the VA subranges for stage 1 translations" for more
            // details.
            let tcr = Tcr64Bit::read_from(&self.cb_base);
            let mut t0sz = tcr.t0sz();

            // We should never configure for a full 64-bit address space as doing so would make it
            // impossible to report our actual `aspace_size` in byte units, which is what the
            // current ABI demands.
            if t0sz == 0 {
                t0sz = 16;
            }

            1u64 << (64 - t0sz)
        } else if mode == BtiMode::Bypass {
            // When we are operating in passthru mode, the addresses we will be returning for
            // pinned memory will be PA/IPAs of the underlying VMO. The max physical address we can
            // encounter should be determined by our page size and translation table format. For
            // VMSAv8-64, we get 36 bits of address, plus the number of bits in our page size. This
            // is the maximum size of a physical address an MMU can output, so it should be safe to
            // report it as the "size of the device's address space". Any address it gets back from
            // a pin operation should be somewhere in this range (48 bits, when we are using 4k
            // pages).
            const ADDR_SPACE_BITS: u32 = 36 + PAGE_SHIFT;
            const _: () = assert!(
                ADDR_SPACE_BITS < 64,
                "Page size too large to compute maximum physical address size for this system"
            );
            1u64 << ADDR_SPACE_BITS
        } else {
            0
        }
    }

    /// Returns the effective address space size in bytes for this Context Bank's current mode.
    #[inline]
    pub(crate) fn aspace_size(&self) -> u64 {
        self.aspace_size_for_mode(self.mode)
    }

    /// Decodes a `TCR.TG0` field value (`reg_bits`) into log2 granule size bits.
    fn decode_granule_size_bits(&self, reg_bits: TcrTg0) -> u32 {
        match reg_bits {
            TcrTg0::Granule4KB => 12,  // 4KB
            TcrTg0::Granule64KB => 16, // 64KB
            TcrTg0::Granule16KB => 14, // 16KB
            TcrTg0::Reserved => {
                dprintf!(
                    INFO,
                    "WARNING - unrecognized encoded context bank granule size ({}) in CB {}\n",
                    reg_bits as u32,
                    self.cb_ndx
                );
                0
            }
        }
    }

    /// Decodes `TCR.TG1`, whose encoding of the granule sizes differs from `TG0`'s.
    fn decode_tg1_granule_size_bits(&self, reg_bits: TcrTg1) -> u32 {
        match reg_bits {
            TcrTg1::Granule4KB => 12,  // 4KB
            TcrTg1::Granule64KB => 16, // 64KB
            TcrTg1::Granule16KB => 14, // 16KB
            TcrTg1::Reserved0 => {
                dprintf!(
                    INFO,
                    "WARNING - unrecognized encoded context bank TG1 granule size ({}) in CB {}\n",
                    reg_bits as u32,
                    self.cb_ndx
                );
                0
            }
        }
    }

    /// Decodes the valid virtual address ranges of `TTBR0` and `TTBR1` from `t0sz`, `t1sz`, and
    /// `self.addr_mode`.
    fn decode_ttbr_regions(&mut self, t0sz: u32, t1sz: u32) {
        // First valid address for TTBR0 is always 0x0.
        self.ttbrs[0].first_valid_addr = 0x0;

        match self.addr_mode {
            AddrMode::Mode64Bit => {
                // Section 1.5.1, Figure 1-7
                //
                // Notes about the valid range of t[01]sz. The register field width of the size
                // fields in the TCR is 6 bits (when using VA64 addressing), so we should be able
                // to assert that these values are < 64.
                //
                // Values on the range [0, 12) don't really make any sense. The maximum size of an
                // address space when using VMSAv8-64 page tables is 52 bits, 36 bits from the page
                // tables and a 16 bit (max) page size. That said, while they don't make sense,
                // they can be programmed. When filling out bookkeeping while adopting register
                // state, compute the range's size in a naive fashion, simply applying the
                // `2**(64 - t[01]sz)` formula while ignoring the fact that values less than 12
                // might be nonsensical. Be sure to special case sz == 0. It is technically illegal
                // to shift a 64-bit value to the left by >= 64 bits.
                debug_assert!(t0sz < 64);
                debug_assert!(t1sz < 64);
                self.ttbrs[0].last_valid_addr =
                    if t0sz != 0 { (1u64 << (64 - t0sz)) - 1 } else { 0xFFFF_FFFF_FFFF_FFFF };
                self.ttbrs[1].first_valid_addr =
                    if t1sz != 0 { !((1u64 << (64 - t1sz)) - 1) } else { 0x0 };
                self.ttbrs[1].last_valid_addr = 0xFFFF_FFFF_FFFF_FFFF;
            }
            AddrMode::Ext32Bit => {
                // Section 1.5.1, Table 1-7
                debug_assert!(t0sz < 8);
                debug_assert!(t1sz < 8);

                // Stage-1 AArch32 Long-descriptor addressing always uses a 32-bit input address
                // space; stage-2 AArch32 signed `T0SZ` is decoded directly in
                // `adopt_register_state`.
                const MAX_ADDR_BITS: u64 = 32;
                const MAX_ADDR: u64 = (1u64 << MAX_ADDR_BITS) - 1;

                if t1sz == 0 {
                    // Section 1.5.1, Figure 1-5
                    // "Control of TTBR0 and TTBR1 regions, when SMMU_CBn_TCR.T1SZ is zero"
                    self.ttbrs[0].last_valid_addr = (1u64 << (32 - t0sz)) - 1;

                    if t0sz == 0 {
                        if self.ttbrs[1].enabled {
                            dprintf!(
                                INFO,
                                "WARNING - TTBR1 is unused but enabled in context bank {}\n",
                                self.cb_ndx
                            );
                        }
                    } else {
                        self.ttbrs[1].first_valid_addr = self.ttbrs[0].last_valid_addr + 1;
                        self.ttbrs[1].last_valid_addr = MAX_ADDR;
                    }
                } else {
                    // Section 1.5.1, Figure 1-6
                    // "Control of TTBR0 and TTBR1 regions when SMMU_CBn_TCR.T1SZ is nonzero"
                    self.ttbrs[1].first_valid_addr = (1u64 << 32) - (1u64 << (32 - t1sz));
                    self.ttbrs[1].last_valid_addr = MAX_ADDR;

                    if t0sz == 0 {
                        self.ttbrs[0].last_valid_addr = self.ttbrs[1].first_valid_addr - 1;
                    } else {
                        self.ttbrs[0].last_valid_addr = (1u64 << (32 - t0sz)) - 1;
                    }
                }
            }
            AddrMode::Mode32Bit => {
                // Section 1.5.1, Table 1-6
                debug_assert!(t0sz < 8);
                self.ttbrs[0].last_valid_addr = (1u64 << (32 - t0sz)) - 1;

                if t0sz != 0 {
                    self.ttbrs[1].first_valid_addr = self.ttbrs[0].last_valid_addr + 1;
                    self.ttbrs[1].last_valid_addr = 0xFFFF_FFFF;
                } else {
                    // TTBR1 is not used and should be disabled, but go ahead and write something
                    // to these values so that they have deterministic values, even if they are
                    // technically undefined.
                    self.ttbrs[1].first_valid_addr = 0;
                    self.ttbrs[1].last_valid_addr = 0;
                    if self.ttbrs[1].enabled {
                        dprintf!(
                            INFO,
                            "WARNING - TTBR1 is unused but enabled in context bank {}\n",
                            self.cb_ndx
                        );
                    }
                }
            }
            AddrMode::Invalid => {
                // The addressing mode is invalid. If either TTBR is enabled, print a warning,
                // otherwise don't bother. If neither TTBR is enabled, we are not going to be
                // performing any translations anyway.
                if self.ttbrs[0].enabled || self.ttbrs[1].enabled {
                    dprintf!(
                        INFO,
                        "WARNING - Bad addressing mode ({}) when decoding TTBR regions for context \
                         bank {}\n",
                        self.addr_mode as u32,
                        self.cb_ndx
                    );
                }
            }
        }
    }

    /// Validates that `cb_ndx` is within `[0, smmu.num_cbs())` and marked available in
    /// `smmu.available_cbs()`.
    fn validate_ndx<S: SmmuController>(smmu: &S, cb_ndx: u32) -> Result<(), Status> {
        if cb_ndx >= smmu.num_cbs() {
            return Err(Status::INVALID_ARGS);
        }

        if !smmu.available_cbs().test_bit(cb_ndx) {
            return Err(Status::ALREADY_BOUND);
        }

        Ok(())
    }

    /// Transitions this Context Bank's hardware configuration and bookkeeping to `target_mode`.
    ///
    /// Note: Exclusive access is statically enforced because every live [`ContextBank`] is owned
    /// by `SmmuV2Bti::context_bank` (`#[guarded_by(lock)]`) or exclusively held during
    /// `SmmuV2::init` before BTI publication, so obtaining `&mut self` requires holding the owning
    /// lock (passing only `smmu_name` for diagnostic logging).
    ///
    /// # Panics
    ///
    /// Panics if `self` is in [`BtiMode::Adopted`] or [`BtiMode::Shutdown`], if `target_mode` is
    /// [`BtiMode::Adopted`] or [`BtiMode::Invalid`], or if transitioning directly between
    /// [`BtiMode::Translation`] and [`BtiMode::Bypass`].
    pub(crate) fn set_mode(&mut self, smmu_name: &str, target_mode: BtiMode) {
        // Upper levels should ensure that we never call this method for:
        //
        // 1) Adopted context banks.
        // 2) Context banks which have already shut down.
        // 3) Invalid target modes (`Adopted` or `Invalid`).
        // 4) To attempt to move from non-faulting mode -> a different non-faulting mode.
        assert!(self.mode != BtiMode::Adopted);
        assert!(self.mode != BtiMode::Shutdown);
        assert!(
            !matches!(target_mode, BtiMode::Adopted | BtiMode::Invalid),
            "{} : Invalid target mode ({}) for context bank {}.",
            smmu_name,
            bti_mode_to_string(target_mode),
            self.cb_ndx
        );
        assert!(
            !((self.mode == BtiMode::Translation && target_mode == BtiMode::Bypass)
                || (self.mode == BtiMode::Bypass && target_mode == BtiMode::Translation))
        );

        // If we are already in the proper mode, no action is needed.
        if self.mode == target_mode {
            return;
        }

        // Start by ensuring the bank is disabled at the register level. During operation, we
        // expect to only ever see the following mode transitions:
        //
        // 1) Initial register state (`Invalid`, already disabled by `create_and_lockdown`) ->
        //    Initial desired mode (fault/bypass/translate/shutdown)
        // 2) Current mode -> Shutdown
        // 3) Non-faulting mode (bypass/translate) -> Fault mode
        // 4) Fault mode -> Non-faulting mode (bypass/translate)
        //
        // #1 and #2 cover the create/shutdown cases. #3 and #4 cover entering into and exiting
        // from quarantine states respectively.
        //
        // In no situation should we ever go from a non-faulting mode to another non-faulting mode.
        // When `self.mode` is `Invalid` (just created by `create_and_lockdown`) or `Fault` (which
        // entered via `disable_regs`), all bank registers and TLBs are already in the clean
        // disabled state, so only fault status/syndrome needs clearing on exit from `Fault` (a
        // device may have faulted again while quarantined).
        if matches!(self.mode, BtiMode::Invalid | BtiMode::Fault) {
            if self.mode == BtiMode::Fault {
                // On `Fault -> Shutdown`, also clear `SCTLR.CFIE` (which console lockdown may
                // have enabled while in `Fault`) so released banks always return to the pool in
                // the uniform disabled state.
                if target_mode == BtiMode::Shutdown {
                    self.disable_fault_interrupt();
                }
                Self::clear_fault_regs(self.gr1_base, self.cb_base, self.cb_ndx);
            }
        } else {
            Self::disable_regs(self.gr1_base, self.cb_base, self.cb_ndx, self.pa_size, self.t0sz);
        }

        // Our TTBRs are now all disabled.
        for ttbr in &mut self.ttbrs {
            if ttbr.enabled {
                ttbr.enabled = false;
            }
        }

        // `disable_regs` has configured the bank for 64-bit addressing and a `t0sz`-sized
        // (`min(IDR2.UBS, 48)`-bit) address space with 4k pages, whether or not we are going to
        // actually perform translation.
        self.addr_mode = AddrMode::Mode64Bit;

        // Finally, set up for our new mode of operation.
        match target_mode {
            // `disable_regs` has left us faulting everything: stage 1 translation with the MMU
            // on and translation table walks disabled for both TTBRs, which is translation with
            // no valid entry anywhere. (Not `CBAR` type `S1TS2Fault`: that needs stage 2, and
            // hardware or a hypervisor may refuse it.) Nothing more to write; check that it
            // took.
            BtiMode::Fault => self.check_faulting_honored(smmu_name),

            // We are shutting down, and will not become enabled again. Our registers now belong to
            // our top-level SMMU instance, so go ahead and zero out the base addresses here so
            // that if anything in the ContextBank code attempts to touch the registers, it will
            // cause a fault. Our `Drop` impl checks to confirm that our register addresses have
            // been zeroed as an indication that we have been shut down on the way out.
            BtiMode::Shutdown => {
                self.gr1_base = SmmuMmio::null();
                self.cb_base = SmmuMmio::null();
                self.ttbrs[0].ttbr_paddr = 0;
            }

            // From a disabled state, entering either bypass or translate mode involves setting our
            // CBAR type to S1TS2Bypass. The only difference is that translation mode requires that
            // the MMU be enabled first. There is no need (just now) to allocate any PTEs or enable
            // any TTBRs. That will happen when we pin our first block of memory.
            BtiMode::Translation => {
                // (`IRPTNDX` is left at zero: we only support SMMUv2, which has an interrupt per
                // context bank, and ignores it.)
                Self::cbar_stage1().write_at(&self.gr1_base, self.cb_ndx);

                debug_assert!(!self.ttbrs[0].enabled);
                debug_assert_ne!(self.ttbrs[0].ttbr_paddr, 0);

                // Configure the TTBR0 base address and ASID, enable page table walking from TTBR0,
                // but not TTBR1, and finally enable the MMU. Note that we should have already
                // invalidated any TLB entries which were using our ASID during `disable_regs`.
                Ttbr0_64Bit::from_value(0)
                    .set_asid(self.asid() as u64)
                    .set_base_addr_from_value(self.ttbrs[0].ttbr_paddr)
                    .write_to(&self.cb_base);
                // Everything else translation depends on (the address space, the output
                // address size, how the tables are read, the memory attributes) was written by
                // `disable_regs`, above. All that is left is to let `TTBR0` be walked.
                Tcr64Bit::read_from(&self.cb_base).set_epd0(0).set_epd1(1).write_to(&self.cb_base);
                self.check_address_space_honored(smmu_name);
                Sctlr::from_value(0)
                    .set_m(1) // - MMU Enabled
                    // - Process subsequent valid transactions independently of a pending fault IRQ
                    //   on hardware implementing hit-under-fault (IHI 0062D.c section 3.7.1).
                    .set_hupcf(1)
                    //.set_e(0)     // - Translation tables are expected to use little endian.
                    //.set_cfcfg(0) // - Terminate transactions when a fault occurs.
                    //.set_cfre(0)  // - Do not return an ABORT during a fault. Just RAZ/WI instead.
                    //.set_wxn(0)   // - Disabled Writeable Execute Never
                    //.set_uwxn(0)  // - Disabled Unprivileged Writeable Execute Never
                    .write_to(&self.cb_base);

                self.ttbrs[0].enabled = true;
            }

            BtiMode::Bypass => {
                // (`IRPTNDX` is left at zero: we only support SMMUv2, which has an interrupt per
                // context bank, and ignores it.)
                Self::cbar_stage1().write_at(&self.gr1_base, self.cb_ndx);

                Sctlr::from_value(0)
                    //.set_m(0)     // - MMU Disabled
                    // - Process subsequent transactions independently of a pending fault.
                    .set_hupcf(1)
                    //.set_e(0)     // - Translation tables are expected to use little endian.
                    //.set_cfcfg(0) // - Terminate transactions when a fault occurs.
                    //.set_cfre(0)  // - Do not return an ABORT during a fault. Just RAZ/WI instead.
                    //.set_wxn(0)   // - Disabled Writeable Execute Never
                    //.set_uwxn(0)  // - Disabled Unprivileged Writeable Execute Never
                    .write_to(&self.cb_base);
            }

            BtiMode::Adopted | BtiMode::Invalid => {
                unreachable!("validated at entry to ContextBank::set_mode");
            }
        }

        self.mode = target_mode;
    }

    /// Checks that the hardware took the address space we asked for: `TCR.T0SZ` and `TCR.TG0`
    /// read back as written. Called when a bank is programmed for translation with the hardware
    /// in use; does nothing otherwise.
    ///
    /// The size of a BTI's address space is reported, and its device addresses are handed out,
    /// from what the driver wrote (the register shadow answers the read in
    /// `aspace_size_for_mode`), so that a BTI gives the same answers whether or not the hardware
    /// had power when it was created. That is only right if the hardware does what was written.
    pub(crate) fn check_address_space_honored(&self, smmu_name: &str) {
        if !RegShadow::in_use(&self.cb_base) {
            return;
        }
        let wanted = Tcr64Bit::read_from(&self.cb_base);
        let got = Tcr64Bit::read_from(&self.cb_base.raw());
        if got.t0sz() != wanted.t0sz() || got.tg0() != wanted.tg0() {
            // The hardware, or a hypervisor in front of it, did not take the translation
            // granule or the address space size the driver wrote. Every device address this
            // driver hands out for the bank assumes them, so there is nothing to carry on
            // with: a device would be given addresses which the hardware does not translate,
            // or translates to something else.
            //
            // No SMMUv2 this driver has run on does this. If one turns up, the driver has to
            // learn to configure itself from what the hardware accepts, as the address space
            // code is not written to today; this panic is where that is found out.
            panic!(
                "{} : context bank {} did not take its address space configuration (TCR \
                 written {:#010x}, reads {:#010x})",
                smmu_name,
                self.cb_ndx,
                wanted.reg_value(),
                got.reg_value()
            );
        }
    }

    /// Checks that the hardware took the faulting configuration: `TCR.EPD0` and `TCR.EPD1` set,
    /// `SCTLR.M` set, and `CBAR` a stage 1 context. Called when a bank is put into fault mode
    /// with the hardware in use, and again when `reinit_after_power_on` replays it; does nothing
    /// if the hardware is not in use.
    ///
    /// Read from the hardware itself. A read through `cb_base` or `gr1_base` is answered by the
    /// register shadow with what the driver last wrote, which would be checking the driver
    /// against itself.
    pub(crate) fn check_faulting_honored(&self, smmu_name: &str) {
        if !RegShadow::in_use(&self.cb_base) {
            return;
        }
        let tcr = Tcr64Bit::read_from(&self.cb_base.raw());
        let sctlr = Sctlr::read_from(&self.cb_base.raw());
        let cbar = Cbar::read_at(&self.gr1_base.raw(), self.cb_ndx);
        if tcr.epd0() != 1
            || tcr.epd1() != 1
            || sctlr.m() != 1
            || cbar.cbar_type() != CbarType::S1TS2Bypass
        {
            // The hardware, or a hypervisor in front of it, did not take the configuration
            // under which this bank's streams fault. Fault mode is what stands between a
            // device and memory it must no longer reach: a device which has faulted, a device
            // whose pinned memory was leaked and has been given back to the system (in
            // passthru mode nothing else protects it), a bank being set up before it has
            // tables. A bank which will not fault when told to cannot be made safe by anything
            // this driver can do next, so there is nothing to carry on with, in a release
            // build either.
            //
            // No SMMUv2 this driver has run on does this. If one turns up, this panic is
            // where that is found out, and the driver needs another way to stop a stream
            // there (invalidating its stream match registers, for one).
            panic!(
                "{} : context bank {} did not take its faulting configuration (TCR reads {:#010x}, \
                 SCTLR {:#010x}, CBAR {:#010x})",
                smmu_name,
                self.cb_ndx,
                tcr.reg_value(),
                sctlr.reg_value(),
                cbar.reg_value()
            );
        }
    }

    /// Clears latched fault syndrome (`SMMU_CBFRSYNRAn`, `SMMU_CBn_FAR`, `SMMU_CBn_FSYNR0`) and
    /// fault status (`SMMU_CBn_FSR`) registers for context bank `cb_ndx`.
    fn clear_fault_regs(gr1_base: SmmuMmio, cb_base: SmmuMmio, cb_ndx: u32) {
        Cbfrsynra::from_value(0).write_at(&gr1_base, cb_ndx);
        Far::from_value(0).write_to(&cb_base);
        Fsynr0::from_value(0).write_to(&cb_base);
        Fsr::from_value(Fsr::CLEAR_ALL).write_to(&cb_base);
    }

    /// Clears any pre-existing fault syndrome and status registers on an adopted context bank
    /// before enabling its context fault interrupt (`SCTLR.CFIE = 1`).
    pub(crate) fn clear_fault_regs_for_adopt(&mut self) {
        if Cbar::read_at(&self.gr1_base, self.cb_ndx).cbar_type() == CbarType::S2Translation {
            s2cbr::Ipafar::from_value(0).write_to(&self.cb_base);
        }
        Self::clear_fault_regs(self.gr1_base, self.cb_base, self.cb_ndx);
        SmmuEnv::device_memory_barrier();
    }

    /// Writes the Stage-1 faulting control registers (`CBA2R`, `CBAR`, `TCR` with `EPD0 = EPD1 =
    /// 1`, `TCR2` with `AS = 1`, `MAIR0`/`1`, `CONTEXTIDR`, and `SCTLR` with `M = 1`) before
    /// `TTBR0`/`TTBR1` are zeroed.
    fn disable_regs_before_ttbr(
        gr1_base: SmmuMmio,
        cb_base: SmmuMmio,
        cb_ndx: u32,
        pa_size: TcrIps,
        t0sz: u32,
    ) {
        // Make sure we are configured as an AArch64 Stage-1 context (`CBA2R.VA64 = 1`,
        // `CBAR.TYPE = S1TS2Bypass`) before writing Stage-1 `TCR` and `TCR2`: `SMMU_CBn` decodes
        // according to `CBAR.TYPE` and `CBA2R.VA64` (for example, `SMMU_CBn_TCR2` at offset
        // `0x010` is Stage-1-only and reserved in a Stage-2 context bank; IHI 0062D.c Tables
        // 16-2 and 17-2).
        //
        // Why is it OK to potentially change the bank format when it might be in use? Generally
        // speaking, it probably isn't. That said, there are two cases to consider here. This code
        // is running after initialization, or during initialization.
        //
        // If this is happening after initialization, then we are already in Stage-1 VA64 mode as
        // this is what we always configure. So, after-init, this is a no-op.
        //
        // During initialization, we follow a specific sequence for initializing the hardware. The
        // first thing we will do is disable all of the SMRGs, meaning that none of them refer to
        // any context banks. With no context banks in use, we should be free to go through
        // transient configuration states which would otherwise be invalid.
        //
        // # Nothing is inherited
        //
        // Every register written below is written whole, from values chosen here. None is
        // read first: what a bootloader, firmware, or a reset left in a bank is not something
        // this driver knows the meaning of, and a bank we set up must behave the same whatever
        // was there. (Later changes to these registers, in `set_mode`, modify what was written
        // here; they read it back from the register shadow, not from the hardware.)
        //
        // There are two exceptions, and they do not overlap with the rule:
        //
        // - `ACTLR` is never written here (`disable_regs_before_ttbr` also runs while `!live`).
        //   On MMU-500 instances, `SmmuV2::lockdown` / `reinit_after_power_on` clears only
        //   `ACTLR.CPRE` via RMW on driver-managed banks; see README "The register shadow".
        // - A bank adopted from the bootloader (`adopt_register_state`, for a handoff stream)
        //   never comes through here at all. The opposite rule applies to it: it is running a
        //   device the bootloader set up, and we change nothing of its stream or translation
        //   registers (clearing any stale fault status/syndrome before enabling `SCTLR.CFIE = 1`
        //   at adoption, and clearing `SCTLR.CFIE` plus the fault status/syndrome registers if a
        //   fault occurs). An adopted BTI can never change mode, so an adopted bank never becomes
        //   one we initialize: there is no moment at which a bank passes from the one rule to the
        //   other.
        //
        // (The global registers are another matter, and are decided one by one: see
        // `SmmuV2::init`.)
        Cba2r::from_value(0).set_va64(Cba2rVa64::Va64).write_at(&gr1_base, cb_ndx);
        Self::cbar_stage1().write_at(&gr1_base, cb_ndx);
        SmmuEnv::device_memory_barrier();

        // `TCR`, whole. Page table walking is disabled for both TTBRs: if any transaction makes
        // it to this context bank, we want it to fail, and we definitely do not want it
        // touching stale TTBRs. `set_mode` clears `EPD0` when the bank is to translate.
        //
        // - `T0SZ`, `TG0`: a `t0sz`-sized (`64 - min(IDR2.UBS, 48)`, or provisional 32-bit while
        //   off at boot) address space of 4KB pages through `TTBR0`. Both the hardware and a
        //   hypervisor or Secure monitor may override this; what the hardware took is read from
        //   the hardware, once, when the bank starts translating (`check_address_space_honored`).
        // - `SH0`, `ORGN0`, `IRGN0`: how the SMMU reads the translation tables themselves.
        //   Write-back cacheable, inner shareable, as the SMMUv3 driver configures its context
        //   descriptors and as the tables' memory is used by the CPU.
        // - `T1SZ`, `TG1`: `TTBR1` is never enabled. Its region is set to 32 MiB (`T1SZ = 39`,
        //   `2^(64 - 39) = 2^25`, the smallest VMSAv8-64 4KB `TTBR1` region permitted by
        //   IHI 0062D.c Table 2-9), with 4KB pages.
        // - `SH1`, `ORGN1`, `IRGN1`: zero (non-shareable, non-cacheable). They describe walks
        //   through `TTBR1`, of which there are none.
        // - `A1 = 0`: the ASID comes from `TTBR0`. Stage 1 leaf descriptors are not global, so
        //   both the bank's TLB entries and every invalidation of them are matched by ASID.
        Tcr64Bit::from_value(0)
            .set_t0sz(t0sz)
            .set_tg0(TcrTg0::Granule4KB)
            .set_sh0(TcrSh0::InnerShareable)
            .set_orgn0(TcrOrg0::WriteBackWriteAllocate)
            .set_irgn0(TcrIrg0::WriteBackWriteAllocate)
            .set_epd0(1)
            .set_t1sz(39)
            .set_tg1(TcrTg1::Granule4KB)
            .set_a1(0)
            .set_epd1(1)
            .write_to(&cb_base);

        // `TCR2`, whole.
        //
        // - `AS = 1`: all 16 bits of the ASID count. With `AS == 0` the upper 8 bits are
        //   treated as zero in the TLB, and must be written as zero in an invalidation
        //   (IHI 0062D.c sections 16.5.31, 16.5.32, 16.5.39), which the ASIDs used here are
        //   not. `AS` is not read back: SMMUv1 instances are filtered out by the boot shim
        //   before reaching `SmmuV2`, so `TCR2` is always present, and every SMMUv2 AArch64
        //   context supports 16-bit ASIDs (section 1.6.5; this bank is an AArch64 context
        //   because `CBA2R.VA64` was set just above).
        // - `PASize`: the size of the addresses stage 1 may output. Zero means 32 bits, and a
        //   mapping of memory above that would take an address size fault.
        // - `SEP = 0b111`: where the sign bit of an input address is taken from when the
        //   address is extended to 64 bits (IHI 0062D.c sections 1.6.4 and 16.5.39). `0b111`
        //   follows the upstream bus width (`SMMU_IDR2.UBS`): no sign extension on a 64-bit bus,
        //   sign extension from bit 48 on a 49-bit bus, and zero extension on narrower buses, so
        //   every `[0, 2^(64 - t0sz))` address stays in `TTBR0`. Anything else names a lower bit
        //   of the address: `0b000`, which is what an unwritten register is most likely to hold,
        //   names bit 31, and every device address from 2 GiB up would then be sign-extended into
        //   the upper half of the address space, which belongs to `TTBR1`, which we keep disabled.
        //   Those addresses would fault.
        // - `HA = HD = 0`: the SMMU never writes an access flag or a dirty state into our
        //   translation tables. We are the only writer of that memory, and our cache
        //   maintenance depends on it. (The leaf descriptors we write have the access flag set
        //   and `DBM` clear, so there would be nothing for the hardware to update. This says
        //   so in the register as well, where a change to the descriptors cannot undo it.)
        // - `TBI0 = TBI1 = 0`: the top byte of an input address is part of the address. (The
        //   specification notes that these only bear on address translation operations which
        //   supply a 64-bit address; a device cannot make use of them either way.)
        // - `HAD0 = HAD1 = 0`: hierarchical attributes in table descriptors are not disabled.
        //   The table descriptors we write set none of them, so there is nothing to disable;
        //   and the bits are reserved unless `SMMU_IDR2.HADS` is set.
        // - `NSCFG0 = NSCFG1 = 0`: these apply to a Secure translation context bank only, and
        //   are ignored in ours.
        Tcr2::from_value(0)
            .set_pa_size(pa_size)
            .set_as_bit(1)
            .set_sep(TCR2_SEP_UPSTREAM)
            .write_to(&cb_base);

        // The memory attributes. Every leaf descriptor we write uses attribute index 0
        // (`vmsav8_64`), so `MAIR0` attribute 0 is the stage 1 memory type of every transaction
        // the bank translates: normal, write-back cacheable. (What leaves the SMMU also depends
        // on `CBAR`: see `cbar_stage1`.) The other seven are not used, and are zero.
        Mair0::from_value(0).set_attr0(MAIR_ATTR_NORMAL_WB).write_to(&cb_base);
        Mair1::from_value(0).write_to(&cb_base);

        // `CONTEXTIDR` is a number for software's own use, which the SMMU does nothing with
        // for an AArch64 context. We have no use for it.
        ContextidrEae1::from_value(0).write_to(&cb_base);
        SmmuEnv::device_memory_barrier();

        // And explicitly _enable_ the MMU. Since `CBAR` was configured for `S1TS2Bypass` and both
        // TTBRs were disabled above, translation is demanded with no valid walks possible,
        // resulting in a Stage-1 translation fault for every transaction.
        //
        // TODO(johngro): Research what the UCI bit _specifically_ controls, and decide if we
        // should be enabling it here, enabling it later, or leaving it disabled at all times.
        Sctlr::from_value(0)
            .set_m(1) // - MMU Enabled
            //.set_e(0)     // - Translation tables are expected to use little endian.
            //.set_uci(0)   // - Cache maintenance operations from EL0 are disabled.
            // - Process all transactions independently, even with a pending fault IRQ.
            .set_hupcf(1)
            //.set_cfie(0)  // - Disabled context fault interrupts by default.
            //.set_cfcfg(0) // - Terminate transactions when a fault occurs.
            //.set_cfre(0)  // - Do not return an ABORT during a fault. Just RAZ/WI instead.
            //.set_wxn(0)   // - Disabled Writeable Execute Never
            //.set_uwxn(0)  // - Disabled Unprivileged Writeable Execute Never
            .write_to(&cb_base);
    }

    /// Zeroes `TTBR0` and `TTBR1` base addresses and assigns `UNUSED_ASID` (`0xFFFF`) so no cached
    /// TLB entry tagged with the bank's assigned ASID can match while the bank is disabled.
    fn zero_ttbr_regs(cb_base: SmmuMmio) {
        Ttbr0_64Bit::from_value(0).set_asid(UNUSED_ASID as u64).write_to(&cb_base);
        Ttbr1_64Bit::from_value(0).set_asid(UNUSED_ASID as u64).write_to(&cb_base);
    }

    /// Disables the hardware registers for context bank `cb_ndx` in `gr1_base` and `cb_base`
    /// without issuing a per-bank TLB invalidation or clearing fault status.
    ///
    /// Does not synchronize `TCR.EPD0`/`EPD1` before zeroing the TTBRs (IHI 0062D.c section 5.1);
    /// callers must guarantee no stream is routed to the bank and must follow with a global TLB
    /// invalidation + sync.
    fn disable_regs_no_tlbi(
        gr1_base: SmmuMmio,
        cb_base: SmmuMmio,
        cb_ndx: u32,
        pa_size: TcrIps,
        t0sz: u32,
    ) {
        Self::disable_regs_before_ttbr(gr1_base, cb_base, cb_ndx, pa_size, t0sz);
        Self::zero_ttbr_regs(cb_base);
    }

    /// Disables the hardware registers for context bank `cb_ndx` in `gr1_base` and `cb_base`,
    /// purges any TLB entries tagged with its assigned ASID (and `UNUSED_ASID`), and clears any
    /// latched fault status.
    fn disable_regs(
        gr1_base: SmmuMmio,
        cb_base: SmmuMmio,
        cb_ndx: u32,
        pa_size: TcrIps,
        t0sz: u32,
    ) {
        // Follow IHI 0062D.c section 5.1 ("Modifying the configuration of a translation context
        // bank") and section 5.4.2 ("TLB maintenance operation processing"):
        //
        // 1. Write `CBA2R`, `CBAR`, `TCR` (`EPD0 = EPD1 = 1`), `TCR2` (`AS = 1`, before any 16-bit
        //    ASID is passed to `TLBIASID`), `MAIR0`/`1`, `CONTEXTIDR`, and `SCTLR` (`M = 1`).
        //    `SCTLR.M` stays `1` rather than clearing `SCTLR.M = 0` as section 5.1 assumes because
        //    `disable_regs` is also called on `Passthru` `Bypass -> Fault` while `SMR.VALID == 1`,
        //    where `SCTLR.M = 0` would transiently bypass streams instead of faulting them.
        // 2. Post `TLBIASID(UNUSED_ASID)` and `TLBIASID(bank_asid)` followed by a single `TLBSYNC`
        //    *before* zeroing `TTBR0`/`TTBR1`. Per section 5.4.2, a TLB synchronization operation
        //    ensures that all preceding TLB invalidations are complete and that any translation
        //    table walk that could allocate a matching entry (`bank_asid`) under the old `TCR`
        //    has finished before subsequent register writes take effect, so hardware cannot combine
        //    the old `TCR` (`EPD0 = 0`) with the new `TTBR0` (`base = 0`). `TLBIASID(UNUSED_ASID)`
        //    is defensive (sharing the same `TLBSYNC` at zero extra sync cost).
        // 3. Rewrite `TTBR0` and `TTBR1` to `0 | UNUSED_ASID` and issue a device memory barrier.
        //    Because `EPD0 = EPD1 = 1` is already committed and synchronized, no new walks can
        //    start under either ASID, so no second `TLBSYNC` is needed.
        Self::disable_regs_before_ttbr(gr1_base, cb_base, cb_ndx, pa_size, t0sz);
        let bank_asid = Self::asid_for_cb_ndx(cb_ndx);
        Self::tlb_post_invalidate_by_asid_at(UNUSED_ASID, &cb_base);
        Self::tlb_invalidate_by_asid_at(bank_asid, &cb_base);

        Self::zero_ttbr_regs(cb_base);
        SmmuEnv::device_memory_barrier();

        // No fault is recorded in a bank which is being set up. The fault status and syndrome
        // registers are state like any other, and are not to be inherited either: a bank given
        // back with a fault still recorded in `FSR` (its last owner's device faulted again
        // after the first fault was taken, or as the owner let go; or a bootloader left one)
        // would raise its interrupt the moment the next owner enabled it, and that owner would
        // start life in fault mode, with someone else's fault reported under its name. The
        // syndrome is zeroed; the status bits are cleared by writing ones to them.
        Self::clear_fault_regs(gr1_base, cb_base, cb_ndx);
    }

    /// `SMMU_CBARn` for a bank of ours: a stage 1 context with stage 2 bypass, whose stage 2
    /// attribute step does nothing.
    ///
    /// **The rule is that a device's own transaction attributes go downstream as the device
    /// presented them, wherever that cannot let the device reach memory it should not.** None of
    /// memory type, shareability and the allocation hints can do that, so none of them is ours
    /// to change. (The one attribute we do override is the privilege, in `S2CR`, because it
    /// decides which permissions apply.)
    ///
    /// For this kind of bank the stage 2 memory attributes come from `CBAR` itself, and they
    /// "can only strengthen memory types" (IHI 0062D.c section 2.4). `MemAttr` at zero, which
    /// is what an unwritten field holds, is Device-nGnRnE, the strongest type there is: every
    /// transaction through the bank would leave the SMMU as Device memory, whatever it was.
    /// The same section says how to make the step do nothing: `MemAttr = 0b1111` (inner and
    /// outer write-back, the weakest) and `BPSHCFG = 0b11` (non-shareable, the weakest), with
    /// the allocation hints at their defaults.
    ///
    /// What then goes downstream:
    ///
    /// - Through a bank which does not translate (passthru; `SCTLR.M == 0`): what the device
    ///   presented, unchanged. `S2CR` and `SCTLR` are both left at "default" (`MTCFG == 0`).
    /// - Through a bank which translates (enforced): the memory type, shareability, and
    ///   allocation hints all come from the stage 1 leaf descriptor and `MAIR0` attribute 0
    ///   (normal write-back with read/write-allocate, leaf `SH = 0b11` Inner Shareable), not from
    ///   the device. That is the architecture and not a choice made here: "when a stage 1
    ///   descriptor specifies the attributes, this overrides all attributes except those used for
    ///   permission checking".
    fn cbar_stage1() -> CbarS1TS2Bypass {
        let mut cbar = CbarS1TS2Bypass::from_value(0);
        cbar.set_cbar_type(CbarType::S1TS2Bypass)
            .set_mem_attr(CBAR_MEMATTR_NO_EFFECT)
            .set_bpshcfg(CBAR_BPSHCFG_NON_SHAREABLE);
        cbar
    }

    /// Static helper that validates `cb_ndx` is available in `smmu` and disables its hardware
    /// registers (including per-ASID TLB invalidation and fault-register clearing).
    #[cfg(any(ktest, not(is_kernel)))]
    pub(in crate::arm_smmu) fn disable_at<S: SmmuController>(smmu: &S, cb_ndx: u32) {
        debug_assert!(cb_ndx < smmu.num_cbs());
        debug_assert!(smmu.available_cbs().test_bit(cb_ndx));
        Self::disable_regs(
            smmu.gr1_base(),
            smmu.get_cb_base(cb_ndx),
            cb_ndx,
            smmu.stage1_output_size(),
            smmu.stage1_t0sz(),
        );
    }

    /// Disables the hardware registers and clears any latched fault syndrome/status of context bank
    /// `cb_ndx` during boot-time lockdown without issuing a per-bank `TLBIASID` + `TLBSYNC`
    /// sequence (caller follows `lockdown` with a global `TLBIALLNSNH` + `TLBGSYNC`).
    pub(in crate::arm_smmu) fn disable_for_lockdown_at(
        gr1_base: SmmuMmio,
        cb_base: SmmuMmio,
        cb_ndx: u32,
        pa_size: TcrIps,
        t0sz: u32,
    ) {
        Self::disable_regs_no_tlbi(gr1_base, cb_base, cb_ndx, pa_size, t0sz);
        Self::clear_fault_regs(gr1_base, cb_base, cb_ndx);
    }

    /// Adopts the pre-existing hardware state of this Context Bank from `smmu`.
    fn adopt_register_state<S: SmmuController>(&mut self, smmu: &S) -> Result<(), Status> {
        // We should only be adopting registers during initialization.
        debug_assert_eq!(self.mode, BtiMode::Invalid);

        // Figure out whether or not this context bank is configured in a way which matches one of
        // our standard modes.
        //
        // Note that we are using the stage-1 translation definition of SCTLR here, even though we
        // have not determined yet if the CBAR has us configured for stage-2-only translation. This
        // should be fine; S2.SCTLR is basically the same as S1, just with a few bits removed. We
        // only really care about SCTLR.M right now, which is the same between the two.
        let cbar = Cbar::read_at(&self.gr1_base, self.cb_ndx);
        let sctlr = Sctlr::read_from(&self.cb_base);

        // We don't understand either S2-only or S1->S2 translation. Basically, we don't understand
        // much of anything about systems which support stage 2 translation, or operating as a
        // virtual guest in such systems. If we are adopting register state which indicates either
        // of these two modes, print a warning.
        if cbar.cbar_type() == CbarType::S1TS2Translate
            || cbar.cbar_type() == CbarType::S2Translation
        {
            dprintf!(
                INFO,
                "{} : WARNING - stage 2 translation enabled in adopted context bank {} (mode {})\n",
                smmu.name(),
                self.cb_ndx,
                arm_cbar_type_to_string(cbar.cbar_type())
            );
        }

        // Regardless of whether or not the MMU is enabled, determine what our addressing mode
        // _would_ be if enabled in order to keep our internal bookkeeping consistent. While the
        // TCR format is technically different between S1 and S2 context banks when in 32-bit
        // addressing mode, the differences don't actually matter to us here as the register is in
        // the same location, and the EAE bit (which is all we care about) is in the same bit
        // position.
        if Cba2r::read_at(&self.gr1_base, self.cb_ndx).va64() == Cba2rVa64::Va64 {
            self.addr_mode = AddrMode::Mode64Bit;
        } else if Tcr::read_from(&self.cb_base).eae() != 0 {
            self.addr_mode = AddrMode::Ext32Bit;
        } else {
            self.addr_mode = AddrMode::Mode32Bit;
        }

        // We currently do not support adopting context banks which have active translation tables.
        // Disabling the MMU for passthru mode is fine, enabling the MMU and disabling both TTBRs
        // for fault mode is also fine. Having actively configured TTBRs, however, implies that the
        // bootloader chain must have set aside _some_ memory for the translation tables.
        //
        // It is not impossible for us to verify that this memory is part of a properly reserved
        // region and will not accidentally be used by the kernel or user-mode, and to arrange a
        // proper handoff as the drivers start up for the first time, but we don't currently have
        // any use cases which require this.
        //
        // For now, we simply ASSERT that this is not the case, unless we are in disabled mode,
        // which should only be used during initial bringup. There are a few different places
        // where we might need to assert this, so we create this small closure to help us out a
        // bit.
        let assert_ttbrs_disabled = |cb_ndx: u32, ttbr0_disabled: bool, ttbr1_disabled: bool| {
            assert!(
                smmu.op_mode() == ArmSmmuMode::Disabled || (ttbr0_disabled && ttbr1_disabled),
                "{} ERROR: SMMU driver is not disabled (mode {}), but adopted Context Bank #{} \
                 has {}{}{} enabled!",
                smmu.name(),
                arm_smmu_mode_to_string(smmu.op_mode()),
                cb_ndx,
                if ttbr0_disabled { "" } else { "TTBR0" },
                if ttbr0_disabled || ttbr1_disabled { "" } else { " and " },
                if ttbr1_disabled { "" } else { "TTBR1" }
            );
        };

        // If translation is enabled at all, we may need to print some warnings depending on
        // whether or not either of the TTBRs are enabled for translation. If they are, it implies
        // that we have actual translation tables somewhere in physical memory (at the location
        // specified by the TTBR), and those translation tables had better already be in memory
        // which was reserved, and both unavailable to the physical page allocator, as well as to
        // user mode (from the perspective of creating physical VMOs).
        if sctlr.m() != 0 {
            // Now figure out which of the two TTBRs (if any) are enabled.
            if cbar.cbar_type() == CbarType::S2Translation {
                // Stage 2 translation has only one TTBR, and from what we can tell, translation
                // table walking cannot be turned off. TTBR0 is always valid for S2-only context
                // banks.
                //
                // Fill out the cached TTBR info for the benefit of someone bringing up a new
                // platform who is interested in dumping the configuration using the kernel
                // console.
                self.ttbrs[0].enabled = true;
                match self.addr_mode {
                    AddrMode::Mode64Bit => {
                        let tcr = s2cbr::Tcr64Bit::read_from(&self.cb_base);
                        self.ttbrs[0].granule_size_bits = self.decode_granule_size_bits(tcr.tg0());
                        self.decode_ttbr_regions(tcr.t0sz(), 0);
                    }
                    AddrMode::Ext32Bit => {
                        let tcr = s2cbr::TcrExt32Bit::read_from(&self.cb_base);
                        self.ttbrs[0].granule_size_bits = 12; // Extended 32-bit always uses 4KB.
                        // Stage-2 AArch32 `SMMU_CBn_TCR.T0SZ` (`[3:0]`, IHI 0062D.c section 17.3.8)
                        // is a 4-bit signed two's-complement offset (`-8..=7`) giving region size
                        // `2^(32 - T0SZ)` (`25..=40` bits), and stage-2 banks have no `TTBR1`.
                        let signed_t0sz = tcr.signed_t0sz();
                        self.ttbrs[0].first_valid_addr = 0;
                        self.ttbrs[0].last_valid_addr = (1u64 << ((32 - signed_t0sz) as u32)) - 1;
                    }
                    AddrMode::Mode32Bit | AddrMode::Invalid => {
                        dprintf!(
                            INFO,
                            "{} : WARNING - bad addressing mode ({}) in adopted stage-2 only \
                             context bank ({})\n",
                            smmu.name(),
                            self.addr_mode as u32,
                            self.cb_ndx
                        );
                    }
                }

                self.ttbrs[0].ttbr_paddr = s2cbr::Ttbr0::read_from(&self.cb_base).base_addr_value();
            } else {
                // All other CBAR types may perform stage 1 translation, depending on the SCTLR::M
                // and TCR::EPD[01] bits.
                match self.addr_mode {
                    AddrMode::Mode64Bit => {
                        let tcr = Tcr64Bit::read_from(&self.cb_base);
                        assert_ttbrs_disabled(self.cb_ndx, tcr.epd0() != 0, tcr.epd1() != 0);

                        self.ttbrs[0].enabled = tcr.epd0() == 0;
                        self.ttbrs[1].enabled = tcr.epd1() == 0;

                        // `TG0` and `TG1` are only meaningful when their respective `TTBR` is in
                        // use (`TG1`'s reset value is a reserved encoding): do not warn about a
                        // field nobody programmed.
                        self.ttbrs[0].granule_size_bits = if self.ttbrs[0].enabled {
                            self.decode_granule_size_bits(tcr.tg0())
                        } else {
                            0
                        };
                        self.ttbrs[1].granule_size_bits = if self.ttbrs[1].enabled {
                            self.decode_tg1_granule_size_bits(tcr.tg1())
                        } else {
                            0
                        };

                        self.decode_ttbr_regions(tcr.t0sz(), tcr.t1sz());

                        self.ttbrs[0].ttbr_paddr =
                            Ttbr0_64Bit::read_from(&self.cb_base).base_addr_value();
                        self.ttbrs[1].ttbr_paddr =
                            Ttbr1_64Bit::read_from(&self.cb_base).base_addr_value();
                    }
                    AddrMode::Ext32Bit => {
                        let tcr = TcrExt32Bit::read_from(&self.cb_base);
                        assert_ttbrs_disabled(self.cb_ndx, tcr.epd0() != 0, tcr.epd1() != 0);

                        self.ttbrs[0].enabled = tcr.epd0() == 0;
                        self.ttbrs[1].enabled = tcr.epd1() == 0;

                        self.ttbrs[0].granule_size_bits = 12; // Extended 32-bit always uses 4KB.
                        self.ttbrs[1].granule_size_bits = 12;

                        self.decode_ttbr_regions(tcr.t0sz(), tcr.t1sz());

                        self.ttbrs[0].ttbr_paddr =
                            Ttbr0Ext32Bit::read_from(&self.cb_base).base_addr_value();
                        self.ttbrs[1].ttbr_paddr =
                            Ttbr1Ext32Bit::read_from(&self.cb_base).base_addr_value();
                    }
                    AddrMode::Mode32Bit => {
                        let tcr = Tcr32Bit::read_from(&self.cb_base);
                        assert_ttbrs_disabled(self.cb_ndx, tcr.pd0() != 0, tcr.pd1() != 0);

                        self.ttbrs[0].enabled = tcr.pd0() == 0;
                        self.ttbrs[1].enabled = tcr.pd1() == 0;

                        self.ttbrs[0].granule_size_bits = 12; // 32-bit always uses 4KB.
                        self.ttbrs[1].granule_size_bits = 12;

                        self.decode_ttbr_regions(tcr.t0sz(), 0);

                        self.ttbrs[0].ttbr_paddr =
                            Ttbr0_32Bit::read_from(&self.cb_base).base_addr_value() as u64;
                        self.ttbrs[1].ttbr_paddr =
                            Ttbr1_32Bit::read_from(&self.cb_base).base_addr_value() as u64;
                    }
                    AddrMode::Invalid => {
                        dprintf!(
                            INFO,
                            "{} : WARNING - bad addressing mode ({}) in adopted stage-1 context \
                             bank ({})\n",
                            smmu.name(),
                            self.addr_mode as u32,
                            self.cb_ndx
                        );
                    }
                }
            }

            for (i, ttbr) in self.ttbrs.iter().enumerate() {
                if ttbr.enabled {
                    dprintf!(
                        INFO,
                        "{} : WARNING - Translation enabled and TTBR{} valid in adopted context \
                         bank ({}).\n",
                        smmu.name(),
                        i,
                        self.cb_ndx
                    );
                    dprintf!(
                        INFO,
                        "{} : WARNING - Make sure that PTE pages starting at TTBR{} paddr 0x{:x} \
                         are reserved.\n",
                        smmu.name(),
                        i,
                        ttbr.ttbr_paddr
                    );
                }
            }
        }

        self.mode = BtiMode::Adopted;
        Ok(())
    }

    /// Disables an `Adopted` context bank and transitions it directly to `Shutdown` during test
    /// teardown.
    ///
    /// Normal operation never transitions an `Adopted` bank (`set_mode` asserts against it), so
    /// tests that adopt a bootloader bank (including Stage-2 or Ext32Bit banks) use this helper to
    /// exercise `disable_regs` and cleanly release the bank before `Drop`.
    #[cfg(any(ktest, not(is_kernel)))]
    pub(crate) fn release_adopted_for_test(&mut self) {
        assert_eq!(self.mode, BtiMode::Adopted);
        Self::disable_regs(self.gr1_base, self.cb_base, self.cb_ndx, self.pa_size, self.t0sz);
        for ttbr in &mut self.ttbrs {
            ttbr.enabled = false;
        }
        self.addr_mode = AddrMode::Mode64Bit;
        self.gr1_base = SmmuMmio::null();
        self.cb_base = SmmuMmio::null();
        self.ttbrs[0].ttbr_paddr = 0;
        self.mode = BtiMode::Shutdown;
    }
}
