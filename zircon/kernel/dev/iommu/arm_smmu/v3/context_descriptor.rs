// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! [`ContextDescriptor`]: a BTI's claim on one slot of the context descriptor pool.
//!
//! This is the SMMUv3 counterpart of SMMUv2's `ContextBank`: it holds the stage 1 translation
//! configuration of one BTI. Where a context bank is a page of registers, a context descriptor
//! is 64 bytes of memory in the [`ContextTable`](super::context_table::ContextTable), which
//! outlives every `ContextDescriptor`.
//!
//! A `ContextDescriptor` only writes memory. Its owner decides when the hardware can reach it
//! (by pointing stream table entries at it) and issues the invalidation commands.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use fbl::{Recyclable, UniquePtr};
use kalloc::AllocError;
use zx_status::Status;

use super::context_table::{ContextTable, MAX_CONTEXTS};
use super::structures::{
    CD_MAIR0_NORMAL_WB, CdDw0, CdDw1, CdDw3, CfgStruct, clean_dwords, store_dw,
};
use crate::arm_smmu::common::env::HwStructKind;
use crate::arm_smmu::common::utils::BtiMode;
use crate::arm_smmu::common::{DEFAULT_TCR_T0SZ, DEFAULT_TTBR0_ADDR_SPACE_SZ, DeviceAspace};

/// Fixed upper byte ORed with the slot index to form the ASID when 16-bit ASIDs are supported.
/// The same marker as SMMUv2's context banks use, so the two are recognizable in a dump.
pub const UPPER_ASID_BITS: u16 = 0x5a00;

/// One slot of the context descriptor pool, held by a BTI.
#[derive(Recyclable)]
pub struct ContextDescriptor {
    ctx_ndx: u32,
    asid: u16,
    // `CD.IPS`: the output address size.
    ips: u32,
    cd: NonNull<CfgStruct>,
    cd_paddr: u64,
    mode: BtiMode,
    // Physical address of the stage 1 root table, or zero if no address space is attached.
    root_paddr: u64,
}

// SAFETY: The only `!Send` field is `cd: NonNull<CfgStruct>`, which points into a kernel physmap
// page of `ContextTable` with no thread affinity. `create_and_lockdown`'s safety contract
// guarantees that `ContextTable` outlives `self` and that `self` is the sole writer to this slot,
// so transferring ownership across threads is sound.
unsafe impl Send for ContextDescriptor {}

impl Drop for ContextDescriptor {
    #[inline]
    fn drop(&mut self) {
        // The slot is handed back invalid.
        debug_assert!(self.mode == BtiMode::Shutdown);
    }
}

impl ContextDescriptor {
    /// Default `CD.T0SZ` value (`16`) configuring a 48-bit device address space.
    pub const DEFAULT_T0SZ: u32 = DEFAULT_TCR_T0SZ;

    /// Returns the ASID used by the context descriptor in slot `ctx_ndx`.
    ///
    /// Slots map one to one onto ASIDs, so there is no separate ASID allocator. With 8-bit
    /// ASIDs the slot index is the ASID; [`MAX_CONTEXTS`] fits.
    #[inline]
    pub const fn asid_for_ctx_ndx(ctx_ndx: u32, asid16: bool) -> u16 {
        const _: () = assert!(MAX_CONTEXTS <= 256);
        debug_assert!(ctx_ndx < MAX_CONTEXTS);
        if asid16 { UPPER_ASID_BITS | (ctx_ndx as u16) } else { ctx_ndx as u16 }
    }

    /// Claims slot `ctx_ndx` of `table`, which is left invalid.
    ///
    /// `asid16` is `SMMU_IDR0.ASID16` and `ips` is the output address size to configure (an
    /// `SMMU_IDR5.OAS` encoding).
    ///
    /// # Safety
    ///
    /// - `table` must outlive the returned `ContextDescriptor` (so its backing page remains mapped
    ///   and valid for the entire lifetime of the `ContextDescriptor`).
    /// - `ctx_ndx` must not be claimed by any other live `ContextDescriptor`, and all mutations to
    ///   the slot must be externally serialized while `table` is live.
    pub(crate) unsafe fn create_and_lockdown(
        table: &ContextTable,
        ctx_ndx: u32,
        asid16: bool,
        ips: u32,
    ) -> Result<UniquePtr<Self>, Status> {
        let (cd, cd_paddr) = table.slot(ctx_ndx).ok_or(Status::INVALID_ARGS)?;
        // A free slot is always all zeroes.
        // SAFETY: `cd` points into `table`, which is live.
        debug_assert!(unsafe { cd.as_ref() }.iter().all(|dw| dw.load(Ordering::Relaxed) == 0));
        UniquePtr::try_new(Self {
            ctx_ndx,
            asid: Self::asid_for_ctx_ndx(ctx_ndx, asid16),
            ips,
            cd,
            cd_paddr,
            mode: BtiMode::Shutdown,
            root_paddr: 0,
        })
        .map_err(|AllocError| Status::NO_MEMORY)
    }

    /// Replaces what was assumed about the hardware when this slot was claimed, for an SMMU
    /// which could not be looked at then, by what it turned out to be. If the descriptor is
    /// valid, it is rewritten to match.
    ///
    /// The SMMU must be disabled and must never have read this descriptor: nothing is
    /// invalidated, and no TLB entry can be tagged with the ASID which is given up.
    pub fn set_hw_caps(&mut self, asid16: bool, ips: u32) {
        let asid = Self::asid_for_ctx_ndx(self.ctx_ndx, asid16);
        if asid == self.asid && ips == self.ips {
            return;
        }
        self.asid = asid;
        self.ips = ips;
        if self.mode == BtiMode::Translation || self.mode == BtiMode::Fault {
            let record = self.mode == BtiMode::Translation;
            let dw0 = CdDw0::stage1(self.asid, self.ips, Self::DEFAULT_T0SZ, record);
            let cd = self.dwords();
            store_dw(&cd[0], HwStructKind::ContextDesc, dw0.reg_value());
            // Not relied on for its `dsb sy`: the hardware is disabled, and is only enabled
            // again by a register write which has a barrier of its own before it.
            clean_dwords(&cd[..1]);
        }
    }

    /// Returns the index of this context descriptor's slot.
    #[inline]
    pub fn ctx_ndx(&self) -> u32 {
        self.ctx_ndx
    }

    /// Returns the ASID tagging this context's TLB entries.
    #[inline]
    pub fn asid(&self) -> u16 {
        self.asid
    }

    /// Returns the physical address of the context descriptor, as stored in
    /// `STE.S1ContextPtr`.
    #[inline]
    pub fn cd_paddr(&self) -> u64 {
        self.cd_paddr
    }

    /// Returns the mode last set with [`ContextDescriptor::set_mode`].
    #[inline]
    pub fn mode(&self) -> BtiMode {
        self.mode
    }

    /// Returns the size of the device address space this context translates.
    #[inline]
    pub fn aspace_size(&self) -> u64 {
        DEFAULT_TTBR0_ADDR_SPACE_SZ
    }

    #[inline]
    fn dwords(&self) -> &CfgStruct {
        // SAFETY: The slot is in the `ContextTable` of the `SmmuV3` our owner keeps alive, and we
        // are its only writer.
        unsafe { self.cd.as_ref() }
    }

    /// Returns the current doubleword 0 of the context descriptor.
    #[inline]
    pub fn current_dw0(&self) -> CdDw0 {
        self.dwords()[0].load(Ordering::Relaxed).into()
    }

    /// Records `aspace`'s root translation table as the one this context translates through.
    ///
    /// Must be called before the first [`ContextDescriptor::set_mode`], while the context
    /// descriptor is invalid and so cannot have been fetched.
    pub(crate) fn attach_aspace(&mut self, aspace: &DeviceAspace) {
        debug_assert!(self.mode == BtiMode::Shutdown);
        debug_assert_eq!(self.root_paddr, 0);
        self.root_paddr = aspace.root_tt_paddr();
    }

    /// Sets what the context descriptor holds for BTI mode `target_mode`.
    ///
    /// - `Translation`: valid; faults are recorded in the event queue.
    /// - `Fault`: as `Translation`, but faults are no longer recorded. Translation itself is
    ///   unchanged: in fault mode a BTI's leaked mappings have been removed from its tables,
    ///   and its other mappings keep working, as in SMMUv2.
    /// - `Shutdown`: invalid, all zeroes.
    ///
    /// The first transition out of `Shutdown` writes the whole descriptor, so the caller must
    /// not yet have pointed any stream table entry at it. Between `Translation` and `Fault`,
    /// only doubleword 0 changes, by a single store, and the caller must then invalidate the
    /// hardware's cached copy. For `Shutdown`, the caller must first have made the descriptor
    /// unreachable and completed the invalidation of every stream table entry which pointed at
    /// it.
    pub fn set_mode(&mut self, target_mode: BtiMode) {
        if target_mode == self.mode {
            return;
        }
        let cd = self.dwords();
        match target_mode {
            BtiMode::Translation | BtiMode::Fault => {
                assert_ne!(self.root_paddr, 0);
                let record = target_mode == BtiMode::Translation;
                let dw0 = CdDw0::stage1(self.asid, self.ips, Self::DEFAULT_T0SZ, record);
                if self.mode == BtiMode::Shutdown {
                    // Not yet reachable: fill in everything else, then doubleword 0 with its
                    // valid bit.
                    let mut dw3 = CdDw3::from_value(0);
                    dw3.set_mair0(CD_MAIR0_NORMAL_WB);
                    store_dw(
                        &cd[1],
                        HwStructKind::ContextDesc,
                        CdDw1::for_root(self.root_paddr).reg_value(),
                    );
                    store_dw(&cd[3], HwStructKind::ContextDesc, dw3.reg_value());
                    store_dw(&cd[0], HwStructKind::ContextDesc, dw0.reg_value());
                    // The `dsb sy` which ends this clean is relied on. The caller's next step
                    // is to store a stream table entry which points here, and the hardware may
                    // fetch through that entry as soon as it is in memory, before any command
                    // is issued. The whole descriptor must be in memory by then.
                    clean_dwords(cd);
                } else {
                    store_dw(&cd[0], HwStructKind::ContextDesc, dw0.reg_value());
                    // Not relied on for its `dsb sy`: the caller invalidates the hardware's
                    // copy next, and `CommandQueue::publish` has a barrier of its own.
                    clean_dwords(&cd[..1]);
                }
            }
            BtiMode::Shutdown => {
                // Already unreachable from any STE, so all non-zero doublewords (including the
                // valid bit) can be zeroed with relaxed stores before `clean_dwords(cd)`
                // publishes them with `dsb sy`.
                for dw in cd.iter() {
                    if dw.load(Ordering::Relaxed) != 0 {
                        store_dw(dw, HwStructKind::ContextDesc, 0);
                    }
                }
                clean_dwords(cd);
                self.root_paddr = 0;
            }
            BtiMode::Bypass | BtiMode::Adopted | BtiMode::Invalid => {
                panic!("a context descriptor has no {:?} mode", target_mode);
            }
        }
        self.mode = target_mode;
    }

    /// Forces the bookkeeping mode without touching memory.
    #[cfg(any(ktest, not(is_kernel)))]
    pub(crate) fn force_mode_for_test(&mut self, mode: BtiMode) {
        self.mode = mode;
    }
}
