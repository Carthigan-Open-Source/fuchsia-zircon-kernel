// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The SMMUv3 command queue: the one channel through which configuration and TLB invalidations
//! reach the hardware (Arm IHI 0070H.a section 3.5 and chapter 4).
//!
//! [`CommandQueue`] is a plain structure. The [`SmmuV3`](super::smmu::SmmuV3) embeds one behind its
//! `cmdq_lock` mutex and holds that lock for a whole batch of commands including the wait for
//! the batch's `CMD_SYNC`. With one producer at a time, a batch has completed exactly when the
//! queue is empty, so there is no per-waiter bookkeeping.
//!
//! Commands are only ever issued from thread context with no spinlock held, which is what lets
//! the wait give up the CPU when the hardware is slow (see `utils::poll_until`).

use core::sync::atomic::{AtomicU64, Ordering};

use zx_status::Status;

use super::registers::{CmdqBase, CmdqCons, CmdqProd, Gerror, GerrorN, SmmuMmio};
use super::structures::{
    CMD_DWORDS, Cmd, clean_dwords, page_dwords, store_dw, zero_and_clean_page,
};
use super::utils::poll_until;
use crate::arm_smmu::common::env::{HwStructKind, SmmuEnv, SmmuPage};
use crate::arm_smmu::common::vmsav8_64::assert_table_page_addressable;
use crate::arm_smmu::common::{PAGE_SHIFT, PAGE_SIZE_USIZE};

/// The largest command queue the driver uses: `2^8` entries of 16 bytes fill one 4 KiB page.
pub const CMDQ_MAX_LOG2SIZE: u32 = 8;

const _: () = assert!((1usize << CMDQ_MAX_LOG2SIZE) * CMD_DWORDS * 8 == PAGE_SIZE_USIZE);
const _: () = assert!(PAGE_SHIFT == 12);

/// A command queue error reported by the hardware in `SMMU_GERROR.CMDQ_ERR`. The SMMU stops
/// consuming commands when it raises one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdqError {
    /// The error code from `SMMU_CMDQ_CONS.ERR` (`CMDQ_ERR_ILL`, `CMDQ_ERR_ABT`, ...). Zero if
    /// `timed_out`.
    pub code: u32,
    /// The SMMU reported no error, but did not consume the commands within
    /// `common::utils::POLL_TIMEOUT_NS`.
    pub timed_out: bool,
    /// The consumer index, which the SMMU leaves at the offending command.
    pub cons: u32,
    /// The offending command, as the driver wrote it.
    pub cmd: Cmd,
}

/// The driver's side of the SMMUv3 command queue.
///
/// # Teardown
///
/// Once [`CommandQueue::program`] has exposed the queue's page to the hardware and
/// `SMMU_CR0.CMDQEN` has been enabled, the owner must ensure the queue is disabled (or the SMMU
/// hardware is powered off) before dropping `CommandQueue`, because `Drop` zeroes and frees the
/// backing page back to the PMM.
pub struct CommandQueue {
    page0: SmmuMmio,
    page: Option<SmmuPage>,
    log2size: u32,
    /// Shadow of `SMMU_CMDQ_PROD.WR`: the index of the next entry to write, including the wrap
    /// bit above the index bits.
    prod: u32,
    /// The value last written to `SMMU_CMDQ_PROD`. Entries in `[published, prod)` are written but
    /// not yet visible to the SMMU.
    published: u32,
    /// Most recent value observed in `SMMU_CMDQ_CONS.RD`, used to avoid polling MMIO on every push
    /// while cached ring space remains.
    last_cons: u32,
}

// SAFETY: `SmmuMmio` is `Send`; the only `!Send` field is `page: Option<SmmuPage>` (wrapping
// `NonNull<VmPage>`). `CommandQueue` owns that page exclusively, only reads its immutable physical
// address, and frees it in `Drop`, with no thread-affine state.
unsafe impl Send for CommandQueue {}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandQueue {
    /// Constructs a command queue with no memory. [`CommandQueue::init`] makes it usable.
    pub const fn new() -> Self {
        Self {
            page0: SmmuMmio::null(),
            page: None,
            log2size: 0,
            prod: 0,
            published: 0,
            last_cons: 0,
        }
    }

    /// Allocates and zeroes the queue's page.
    ///
    /// `page0` is the SMMU's register Page 0, and `hw_log2size` is `SMMU_IDR1.CMDQS`, the
    /// largest queue the hardware supports. Does not touch the hardware; see
    /// [`CommandQueue::program`].
    pub(in crate::arm_smmu) fn init(
        &mut self,
        page0: SmmuMmio,
        hw_log2size: u32,
    ) -> Result<(), Status> {
        assert!(self.page.is_none());
        // Reject a 1-entry queue so we do not serialize every single command through a
        // publish-and-poll round-trip.
        if hw_log2size == 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        let page = SmmuEnv::alloc_page(0)?;
        assert_table_page_addressable(page.paddr());
        let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
        // SAFETY: `vaddr` is the physmap address of the page just allocated, which nothing else
        // references.
        unsafe {
            zero_and_clean_page(vaddr);
        }
        self.page0 = page0;
        self.page = Some(page);
        self.log2size = hw_log2size.min(CMDQ_MAX_LOG2SIZE);
        self.prod = 0;
        self.published = 0;
        self.last_cons = 0;
        Ok(())
    }

    /// Returns `true` once [`CommandQueue::init`] has succeeded.
    #[inline]
    pub fn is_initialized(&self) -> bool {
        self.page.is_some()
    }

    /// Returns the queue's size as a power of two number of entries.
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
    /// The caller must have `SMMU_CR0.CMDQEN == 0`: the base and producer registers may only be
    /// changed while the queue is disabled. Once enabled, the caller must ensure the queue is
    /// disabled (or the SMMU powered off) before dropping `self`.
    pub fn program(&mut self) {
        debug_assert!(self.is_initialized());
        let mut base = CmdqBase::from_value(0);
        base.set_ra(1).set_addr(self.paddr() >> 5).set_log2size(self.log2size as u64);
        base.write_to(&self.page0);
        self.prod = 0;
        self.published = 0;
        self.last_cons = 0;
        CmdqProd::from_value(0).write_to(&self.page0);
        CmdqCons::from_value(0).write_to(&self.page0);
    }

    #[inline]
    fn entries(&self) -> u32 {
        1 << self.log2size
    }

    /// Masks an index to `log2size + 1` bits: the entry index plus the wrap bit.
    #[inline]
    fn wrap(&self, index: u32) -> u32 {
        index & ((self.entries() << 1) - 1)
    }

    #[inline]
    fn is_full(&self, cons: u32) -> bool {
        (self.prod ^ cons) == self.entries()
    }

    fn entry(&self, index: u32) -> &[AtomicU64] {
        let page = self.page.expect("command queue is initialized");
        // SAFETY: The page is allocated for as long as `self.page` holds it.
        let dwords = unsafe { page_dwords(SmmuEnv::paddr_to_physmap(page.paddr())) };
        let start = ((index & (self.entries() - 1)) as usize) * CMD_DWORDS;
        &dwords[start..start + CMD_DWORDS]
    }

    fn read_entry(&self, index: u32) -> Cmd {
        let entry = self.entry(index);
        Cmd {
            dw0: entry[0].load(Ordering::Relaxed).into(),
            dw1: entry[1].load(Ordering::Relaxed).into(),
        }
    }

    /// Reads the consumer index, failing if the SMMU has stopped on a command error.
    fn poll_cons(&mut self) -> Result<u32, CmdqError> {
        let cons = CmdqCons::read_from(&self.page0);
        let active = Gerror::read_from(&self.page0).reg_value()
            ^ GerrorN::read_from(&self.page0).reg_value();
        if Gerror::from_value(active).cmdq_err() != 0 {
            // Re-read: `ERR` and `RD` are only stable once the error is active.
            let cons = CmdqCons::read_from(&self.page0);
            self.last_cons = cons.rd();
            return Err(CmdqError {
                code: cons.err(),
                timed_out: false,
                cons: cons.rd(),
                cmd: self.read_entry(cons.rd()),
            });
        }
        self.last_cons = cons.rd();
        Ok(cons.rd())
    }

    /// Makes every written entry visible to the SMMU.
    fn publish(&mut self) {
        if self.published == self.prod {
            return;
        }
        // Each entry was cleaned to the point of coherency as it was written, and so was every
        // structure the commands are about. On arm64 each of those cleans ended with a
        // `dsb sy`, which makes this barrier redundant today. It is kept so that the order
        // "stores in memory, then the register write which exposes them" does not depend on
        // how the clean is implemented, or on there being a clean at all.
        SmmuEnv::device_memory_barrier();
        let mut prod = CmdqProd::from_value(0);
        prod.set_wr(self.prod);
        prod.write_to(&self.page0);
        self.published = self.prod;
    }

    /// Polls until `done(self, cons)` is true of the consumer index, failing if the SMMU reports
    /// a command error or does not get there in time.
    fn wait_for_cons(&mut self, done: impl Fn(&Self, u32) -> bool) -> Result<(), CmdqError> {
        let mut error = None;
        let reached = poll_until(|| match self.poll_cons() {
            Ok(cons) => done(self, cons),
            Err(err) => {
                error = Some(err);
                true
            }
        });
        if let Some(err) = error {
            return Err(err);
        }
        if !reached {
            let cons = CmdqCons::read_from(&self.page0).rd();
            self.last_cons = cons;
            return Err(CmdqError { code: 0, timed_out: true, cons, cmd: self.read_entry(cons) });
        }
        Ok(())
    }

    fn push(&mut self, cmd: Cmd) -> Result<(), CmdqError> {
        // Only poll `SMMU_CMDQ_CONS` when the cached consumer index indicates the ring is full.
        // Nothing is consumed until it is published, so publish first before waiting.
        if self.is_full(self.last_cons) && {
            let cons = self.poll_cons()?;
            self.is_full(cons)
        } {
            // The hardware is told of everything written so far before the wait starts.
            self.publish();
            self.wait_for_cons(|this, cons| !this.is_full(cons))?;
        }
        let entry = self.entry(self.prod);
        store_dw(&entry[0], HwStructKind::Command, cmd.dw0.reg_value());
        store_dw(&entry[1], HwStructKind::Command, cmd.dw1.reg_value());
        // Not relied on for its `dsb sy`: `publish` has a barrier of its own before the
        // register write which lets the hardware read this entry.
        clean_dwords(entry);
        self.prod = self.wrap(self.prod + 1);
        Ok(())
    }

    /// Issues `cmds` in order and, if `sync` is set, a `CMD_SYNC` after them, then waits for
    /// the SMMU to have consumed them all.
    ///
    /// With `sync` clear the commands are made visible to the SMMU but may not have taken
    /// effect on return.
    ///
    /// The caller must have `SMMU_CR0.CMDQEN == 1`, and must be able to block (thread context, no
    /// spinlock held). Returns an error if the SMMU reports a command queue error, in which case
    /// it will have stopped consuming commands, or if it does not consume them in time.
    pub fn issue<I: IntoIterator<Item = Cmd>>(
        &mut self,
        cmds: I,
        sync: bool,
    ) -> Result<(), CmdqError> {
        debug_assert!(self.is_initialized());
        for cmd in cmds {
            self.push(cmd)?;
        }
        if sync {
            self.push(Cmd::sync())?;
        }
        self.publish();
        if sync {
            // The wait, and its time limit, start here: after `publish` has told the hardware
            // of the whole batch, however long writing it into the queue took.
            //
            // This queue has one producer at a time, so the `CMD_SYNC` has been consumed, and
            // with it everything before it has taken effect, once the queue is empty.
            self.wait_for_cons(|this, cons| cons == this.prod)?;
        }
        Ok(())
    }
}

impl Drop for CommandQueue {
    fn drop(&mut self) {
        if let Some(page) = self.page.take() {
            let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
            // SAFETY: The page is ours, and the owner disabled the queue in the hardware before
            // dropping us, so nothing else reads it. Pages go back to the PMM zeroed.
            unsafe {
                zero_and_clean_page(vaddr);
                SmmuEnv::free_page(page);
            }
        }
    }
}
