// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The SMMUv3 event queue: the in-memory queue into which the hardware records faults and
//! configuration errors (Arm IHI 0070H.a sections 3.5 and 7.2-7.4).
//!
//! [`EventQueue`] is a plain structure which the [`SmmuV3`](super::smmu::SmmuV3) embeds behind its
//! `irq_lock` spinlock. Unlike every other structure the driver shares with the SMMU, this one
//! is written by the hardware and read by the CPU.

use core::sync::atomic::Ordering;

use zx_status::Status;

use super::registers::page1::{EventqCons, EventqProd};
use super::registers::{EventqBase, SmmuMmio};
use super::structures::{EVENT_BYTES, EVENT_DWORDS, EventRecord, page_dwords, zero_and_clean_page};
use crate::arm_smmu::common::PAGE_SIZE_USIZE;
use crate::arm_smmu::common::env::{SmmuEnv, SmmuPage};
use crate::arm_smmu::common::vmsav8_64::assert_table_page_addressable;

/// The largest event queue the driver uses: `2^7` records of 32 bytes fill one 4 KiB page.
pub const EVENTQ_MAX_LOG2SIZE: u32 = 7;

const _: () = assert!((1usize << EVENTQ_MAX_LOG2SIZE) * EVENT_BYTES == PAGE_SIZE_USIZE);

/// The driver's side of the SMMUv3 event queue.
///
/// # Teardown
///
/// Once [`EventQueue::program`] has exposed the queue's page to the hardware and
/// `SMMU_CR0.EVENTQEN` has been enabled, the owner must ensure the queue is disabled (or the SMMU
/// hardware is powered off) before dropping `EventQueue`, because `Drop` zeroes and frees the
/// backing page back to the PMM.
pub struct EventQueue {
    page0: SmmuMmio,
    page1: SmmuMmio,
    page: Option<SmmuPage>,
    log2size: u32,
    /// Whether the SMMU's accesses are coherent with the CPU caches (`SMMU_IDR0.COHACC`). If
    /// not, the CPU's cached copy of a record must be discarded before the record is read.
    coherent: bool,
    /// Shadow of `SMMU_EVENTQ_CONS.RD`, including the wrap bit.
    cons: u32,
    /// The overflow flag last acknowledged (`SMMU_EVENTQ_CONS.OVACKFLG`).
    ovackflg: u32,
    /// Set when the SMMU has reported that records were lost, until `take_overflow` is called.
    overflowed: bool,
}

// SAFETY: `SmmuMmio` is `Send`; the only `!Send` field is `page: Option<SmmuPage>` (wrapping
// `NonNull<VmPage>`). `EventQueue` owns that page exclusively, only reads its immutable physical
// address, and frees it in `Drop`, with no thread-affine state.
unsafe impl Send for EventQueue {}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl EventQueue {
    /// Constructs an event queue with no memory. [`EventQueue::init`] makes it usable.
    pub const fn new() -> Self {
        Self {
            page0: SmmuMmio::null(),
            page1: SmmuMmio::null(),
            page: None,
            log2size: 0,
            coherent: false,
            cons: 0,
            ovackflg: 0,
            overflowed: false,
        }
    }

    /// Allocates and zeroes the queue's page.
    ///
    /// `hw_log2size` is `SMMU_IDR1.EVENTQS`. Does not touch the hardware; see
    /// [`EventQueue::program`].
    pub(in crate::arm_smmu) fn init(
        &mut self,
        page0: SmmuMmio,
        page1: SmmuMmio,
        hw_log2size: u32,
        coherent: bool,
    ) -> Result<(), Status> {
        assert!(self.page.is_none());
        let page = SmmuEnv::alloc_page(0)?;
        assert_table_page_addressable(page.paddr());
        let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
        // The `dsb sy` which ends the cache clean inside `zero_and_clean_page` is relied on,
        // though not alone. The SMMU writes this page once the queue is enabled, and a zeroed
        // line written back after that would wipe out a record. `SmmuV3::init` also publishes
        // commands, with their own barrier, before it enables the queue.
        //
        // SAFETY: `vaddr` is the physmap address of the page just allocated, which nothing else
        // references.
        unsafe {
            zero_and_clean_page(vaddr);
        }
        self.page0 = page0;
        self.page1 = page1;
        self.page = Some(page);
        self.log2size = hw_log2size.min(EVENTQ_MAX_LOG2SIZE);
        self.coherent = coherent;
        self.cons = 0;
        self.ovackflg = 0;
        self.overflowed = false;
        Ok(())
    }

    /// Returns `true` once [`EventQueue::init`] has succeeded.
    #[inline]
    pub fn is_initialized(&self) -> bool {
        self.page.is_some()
    }

    /// Returns the queue's size as a power of two number of records.
    #[inline]
    pub fn log2size(&self) -> u32 {
        self.log2size
    }

    /// Returns the physical address of the queue's page (`0` before `init`).
    #[inline]
    pub fn paddr(&self) -> u64 {
        self.page.map_or(0, |p| p.paddr())
    }

    /// Writes the queue's base, size and (zero) indices to the hardware.
    ///
    /// The caller must have `SMMU_CR0.EVENTQEN == 0`: the base and producer registers may only
    /// be changed while the queue is disabled. Once enabled, the caller must ensure the queue is
    /// disabled (or the SMMU powered off) before dropping `self`.
    pub fn program(&mut self) {
        debug_assert!(self.is_initialized());
        let mut base = EventqBase::from_value(0);
        base.set_wa(1).set_addr(self.paddr() >> 5).set_log2size(self.log2size as u64);
        base.write_to(&self.page0);
        self.cons = 0;
        self.ovackflg = 0;
        self.overflowed = false;
        EventqProd::from_value(0).write_to(&self.page1);
        EventqCons::from_value(0).write_to(&self.page1);
    }

    #[inline]
    fn entries(&self) -> u32 {
        1 << self.log2size
    }

    /// Removes up to `out.len()` oldest records using a single `SMMU_EVENTQ_PROD` read, returning
    /// the number of records written into `out`.
    ///
    /// The SMMU is not told that the records have been consumed until [`EventQueue::commit`].
    pub fn pop_batch(&mut self, out: &mut [EventRecord]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let Some(page) = self.page else {
            return 0;
        };
        let prod = EventqProd::read_from(&self.page1);
        if prod.ovflg() != self.ovackflg {
            // The SMMU dropped records because the queue was full. `commit` acknowledges it.
            self.overflowed = true;
            self.ovackflg = prod.ovflg();
        }
        let entries = self.entries();
        let wrap_mask = (entries << 1) - 1;
        let idx_mask = entries - 1;
        let prod_wr = prod.wr() & wrap_mask;
        let avail = (prod_wr.wrapping_sub(self.cons) & wrap_mask).min(entries) as usize;
        let count = avail.min(out.len());
        if count == 0 {
            return 0;
        }

        let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
        // Order the Device-nGnRnE read of `SMMU_EVENTQ_PROD` before both `dc ivac` on the
        // non-coherent path and the Normal-memory event record loads on the coherent path
        // (`dmb sy` on arm64).
        SmmuEnv::device_memory_barrier();
        if !self.coherent {
            let first_idx = (self.cons & idx_mask) as usize;
            let first_run = count.min((entries as usize) - first_idx);
            let second_run = count - first_run;
            // SAFETY: Both ranges lie within our dedicated 4 KiB event queue page, which the CPU
            // never stores to after `init` cleaned it, so no uncleaned CPU writes share any cache
            // line with them.
            unsafe {
                SmmuEnv::invalidate_dcache_range(
                    vaddr + first_idx * EVENT_BYTES,
                    first_run * EVENT_BYTES,
                );
                if second_run != 0 {
                    SmmuEnv::invalidate_dcache_range(vaddr, second_run * EVENT_BYTES);
                }
            }
        }
        // SAFETY: The page is allocated for as long as `self.page` holds it.
        let dwords = unsafe { page_dwords(vaddr) };
        for slot in &mut out[..count] {
            let index = (self.cons & idx_mask) as usize;
            let mut record = EventRecord::default();
            for (i, dw) in record.dw.iter_mut().enumerate() {
                *dw = dwords[index * EVENT_DWORDS + i].load(Ordering::Relaxed);
            }
            *slot = record;
            self.cons = (self.cons + 1) & wrap_mask;
        }
        count
    }

    /// Removes and returns the oldest record, or `None` if the queue is empty.
    ///
    /// The SMMU is not told that the record has been consumed until [`EventQueue::commit`].
    pub fn pop(&mut self) -> Option<EventRecord> {
        let mut record = EventRecord::default();
        (self.pop_batch(core::slice::from_mut(&mut record)) == 1).then_some(record)
    }

    /// Returns the number of records the SMMU has written and [`EventQueue::pop`] has not yet
    /// returned, from one read of the producer index.
    pub fn waiting(&self) -> u32 {
        if !self.is_initialized() {
            return 0;
        }
        let prod = EventqProd::read_from(&self.page1);
        prod.wr().wrapping_sub(self.cons) & ((self.entries() << 1) - 1)
    }

    /// Tells the SMMU which records have been consumed, and acknowledges any overflow.
    pub fn commit(&mut self) {
        // Ensure all Normal-memory reads of consumed event records complete before advancing
        // `SMMU_EVENTQ_CONS` across the full system domain (`dmb sy` on arm64).
        SmmuEnv::device_memory_barrier();
        let mut cons = EventqCons::from_value(0);
        cons.set_rd(self.cons).set_ovackflg(self.ovackflg);
        cons.write_to(&self.page1);
    }

    /// Returns whether the SMMU has reported lost records since the last call.
    #[inline]
    pub fn take_overflow(&mut self) -> bool {
        core::mem::take(&mut self.overflowed)
    }
}

impl Drop for EventQueue {
    fn drop(&mut self) {
        if let Some(page) = self.page.take() {
            let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
            // SAFETY: The page is ours, and the owner disabled the queue in the hardware before
            // dropping us, so nothing else accesses it. Pages go back to the PMM zeroed.
            unsafe {
                zero_and_clean_page(vaddr);
                SmmuEnv::free_page(page);
            }
        }
    }
}
