// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! [`StreamGroup`]: a BTI's claim on the stream table entries of its StreamIDs.
//!
//! This is the SMMUv3 counterpart of SMMUv2's `StreamMatchRegGroup`. Where that object owns a
//! pair of stream matching registers, a `StreamGroup` owns the right to write doubleword 0 of
//! one stream table entry per StreamID. The entries themselves live in pages owned by the
//! [`StreamTable`](super::stream_table::StreamTable), which outlive every `StreamGroup`.
//!
//! A `StreamGroup` only writes memory. Making a change take effect is up to its owner, which
//! must issue the commands from [`StreamGroup::cfgi_cmds`] and a `CMD_SYNC`.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use fbl::{Recyclable, UniquePtr};
use kalloc::prelude::*;
use kalloc::{AllocError, Box};
use zx_status::Status;

use super::stream_table::StreamTable;
use super::structures::{CFG_STRUCT_BYTES, CfgStruct, Cmd, SteConfig, SteDw0, store_dw};
use super::utils::StreamIdSet;
use crate::arm_smmu::common::PAGE_SIZE_USIZE;
use crate::arm_smmu::common::env::{HwStructKind, SmmuEnv};

/// A BTI's stream table entries.
#[derive(Recyclable)]
pub struct StreamGroup {
    stream_ids: StreamIdSet,
    // One entry pointer per StreamID of `stream_ids`, in iteration order.
    entries: Box<[Option<NonNull<CfgStruct>>]>,
    // What every entry currently holds in doubleword 0.
    current: SteDw0,
    // How many StreamID bits the table the hardware is given covers. An entry beyond them is
    // ours, in memory, and nothing the hardware ever reads.
    sid_bits: u32,
}

// SAFETY: The only `!Send` field is `entries`, whose `NonNull<CfgStruct>` elements point into
// kernel physmap leaf pages of `StreamTable` with no thread affinity. `create_and_lockdown`'s
// safety contract guarantees that `StreamTable` outlives `self` and that `self` is the sole writer
// to its disjoint entries, so transferring ownership across threads is sound.
unsafe impl Send for StreamGroup {}

impl Drop for StreamGroup {
    #[inline]
    fn drop(&mut self) {
        // Entries are handed back in the resting state.
        debug_assert!(self.current == SteDw0::quiet_abort());
    }
}

impl StreamGroup {
    /// Claims the stream table entries of `stream_ids`, all of which are left in the resting
    /// (abort) state.
    ///
    /// The caller must already have called [`StreamTable::ensure_leaf`] for every StreamID (fails
    /// with `BAD_STATE` otherwise).
    ///
    /// # Safety
    ///
    /// - `table` must outlive the returned `StreamGroup` (so the leaf pages holding its entries
    ///   remain mapped and valid for the entire lifetime of the `StreamGroup`).
    /// - No other live `StreamGroup` may claim an intersecting StreamID set, and all mutations to
    ///   `ste[0]` of the claimed entries must be externally serialized while `table` is live.
    ///   (`StreamTable::finalize` may concurrently update the disjoint `AtomicU64` `ste[1]` while
    ///   the SMMU hardware is disabled.)
    pub(crate) unsafe fn create_and_lockdown(
        table: &StreamTable,
        stream_ids: StreamIdSet,
    ) -> Result<UniquePtr<Self>, Status> {
        let mut entries =
            Box::<[Option<NonNull<CfgStruct>>]>::try_new_default_slice(stream_ids.num_streams())
                .map_err(|_| Status::NO_MEMORY)?;
        for (slot, sid) in entries.iter_mut().zip(stream_ids.iter()) {
            let ste = table.ste(sid).ok_or(Status::BAD_STATE)?;
            // An unclaimed entry is always at rest.
            // SAFETY: `ste` points into a leaf of `table`, which is live.
            debug_assert!(
                unsafe { ste.as_ref() }[0].load(Ordering::Relaxed)
                    == SteDw0::quiet_abort().reg_value()
            );
            *slot = Some(ste);
        }
        UniquePtr::try_new(Self {
            stream_ids,
            entries,
            current: SteDw0::quiet_abort(),
            sid_bits: table.sid_bits(),
        })
        .map_err(|AllocError| Status::NO_MEMORY)
    }

    /// Tells the group how many StreamID bits its table turned out to cover, for a group made
    /// before the hardware could be looked at (`StreamTable::finalize`).
    #[inline]
    pub fn set_sid_bits(&mut self, sid_bits: u32) {
        self.sid_bits = sid_bits;
    }

    /// Returns the StreamIDs this group claims.
    #[inline]
    pub fn stream_ids(&self) -> StreamIdSet {
        self.stream_ids
    }

    /// Returns the configuration every entry currently holds.
    #[inline]
    pub fn config(&self) -> SteConfig {
        self.current.config()
    }

    /// Returns doubleword 0 as currently written to every entry.
    #[inline]
    pub fn current_dw0(&self) -> SteDw0 {
        self.current
    }

    // Stores `dw0` into every entry and cleans it. Each entry changes by one 64-bit store, so
    // the hardware sees either the old or the new configuration, never a mixture.
    fn write_all(&mut self, dw0: SteDw0) {
        if dw0 == self.current {
            return;
        }
        for ste in self.entries.iter().flatten() {
            // SAFETY: The entry is in a leaf of the `StreamTable` of the `SmmuV3` our owner keeps
            // alive, and we are the only writer to `ste[0]` (disjoint from `StreamTable::finalize`'s
            // atomic `ste[1]` writes while disabled).
            let ste = unsafe { ste.as_ref() };
            store_dw(&ste[0], HwStructKind::StreamEntry, dw0.reg_value());
        }
        // Coalesce cache cleans across contiguous `CfgStruct` runs within the same 4 KiB leaf
        // page so each contiguous run issues a single `clean_dcache_range` / `dsb sy` while
        // staying strictly within this group's owned STEs.
        // Not relied on for its `dsb sy`: our owner invalidates the hardware's copy next, and
        // `CommandQueue::publish` has a barrier of its own.
        let mut run: Option<(usize, usize)> = None;
        for ste in self.entries.iter().flatten() {
            let addr = ste.as_ptr().expose_provenance();
            match run {
                Some((start, last))
                    if addr == last + CFG_STRUCT_BYTES
                        && (addr / PAGE_SIZE_USIZE) == (last / PAGE_SIZE_USIZE) =>
                {
                    run = Some((start, addr));
                }
                Some((start, last)) => {
                    let len = (last - start) + core::mem::size_of::<u64>();
                    // SAFETY: Every STE in `[start, start + len)` is owned by `self` and lives in
                    // the same live 4 KiB leaf page of `StreamTable`.
                    unsafe {
                        SmmuEnv::clean_dcache_range(start, len);
                    }
                    run = Some((addr, addr));
                }
                None => {
                    run = Some((addr, addr));
                }
            }
        }
        if let Some((start, last)) = run {
            let len = (last - start) + core::mem::size_of::<u64>();
            // SAFETY: Every STE in `[start, start + len)` is owned by `self` and lives in the
            // same live 4 KiB leaf page of `StreamTable`.
            unsafe {
                SmmuEnv::clean_dcache_range(start, len);
            }
        }
        self.current = dw0;
    }

    /// Puts every entry in the resting state: transactions are aborted, silently.
    #[inline]
    pub fn disable(&mut self) {
        self.write_all(SteDw0::quiet_abort());
    }

    /// Makes every entry bypass translation.
    #[inline]
    pub fn enable_bypass(&mut self) {
        self.write_all(SteDw0::bypass());
    }

    /// Makes every entry translate through the context descriptor at `cd_paddr`, which must
    /// already be valid and cleaned.
    #[inline]
    pub fn enable_for_context(&mut self, cd_paddr: u64) {
        self.write_all(SteDw0::stage1(cd_paddr));
    }

    /// Returns the commands which invalidate the hardware's cached copy of every entry, and of
    /// every context descriptor cached through them.
    ///
    /// None for a StreamID beyond what the hardware has: it has no copy of such an entry, and
    /// what a command does with a StreamID which is out of range is CONSTRAINED UNPREDICTABLE
    /// (section 4.1.7), a command error among the choices.
    #[inline]
    pub fn cfgi_cmds(&self) -> impl Iterator<Item = Cmd> + use<> {
        let sid_bits = self.sid_bits;
        self.stream_ids
            .iter()
            .filter(move |sid| sid_bits >= 32 || (sid >> sid_bits) == 0)
            .map(|sid| Cmd::cfgi_ste(sid, true))
    }
}
