// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! A copy in memory of every SMMUv2 register which holds state.
//!
//! An SMMUv2's configuration is its registers: which streams it matches, where each goes, and
//! how each context bank translates. Some of it the driver does not choose but inherits from
//! whatever a bootloader or firmware left: memory attribute overrides in `SMMU_sCR0`, the
//! IMPLEMENTATION DEFINED `SMMU_sACR` and `ACTLR` (inherited verbatim except MMU-500 `CACHE_LOCK`
//! / `CPRE` clears; see README "The register shadow"), and every register of a context bank which was adopted from a bootloader. None of it survives the SMMU
//! losing power, and what was inherited cannot be worked out again afterwards.
//!
//! So [`RegShadow`] keeps the last value of each such register, and it, not the hardware, is
//! what the driver reads:
//!
//! - **A write** goes to the shadow, and then to the hardware if the hardware is in use.
//! - **A read** is answered from the shadow. The one exception is the first read of a register
//!   which has never been written: that goes to the hardware, and what comes back is kept. This
//!   is where the inherited fields come from. [`RegShadow::fill_all`] reads whatever is left,
//!   when the hardware is about to lose power.
//!
//! The shadow covers the stream match register groups and context banks the boot data gave the
//! driver, and no others ([`RegShadow::set_limits`]).
//!
//! The driver's register code does not know any of this. It reads and writes through
//! [`SmmuMmio`] handles as it always did; the handles of an `SmmuV2` carry a hook which does the
//! above. A read-modify-write in the driver is thereby a
//! modification of the shadow followed by a write of the whole register, and never depends on
//! what the hardware would have read back as.
//!
//! Registers which hold no state to keep (fault status and syndromes, TLB maintenance, address
//! translation operations, the ID registers) are not shadowed. They go to the hardware while it
//! is in use.
//!
//! # While the hardware is not in use
//!
//! Each stream match register group, each context bank, and the global registers have a "live"
//! flag. While it is clear, nothing reaches the hardware through a hooked handle: a write
//! changes the shadow only (or, for a register which is not shadowed, is dropped), and a read of
//! a register which is not shadowed returns zero, which reads as "idle" or "nothing to report"
//! wherever the driver asks. The flags are all set from the start; `SmmuV2::prepare_power_off`
//! clears them and `SmmuV2::reinit_after_power_on` sets them again, each as the shadow of what
//! it speaks for is written back to the hardware.
//!
//! # Who may touch what
//!
//! The shadow of a group or bank has one writer at a time, as its registers always had: the BTI
//! which holds it, under the BTI's lock, or the `SmmuV2` under `SmmuV2::lock` while nobody holds
//! it. Its live flag is read under the same lock, and a power transition takes that lock to
//! change it: each BTI's in turn for what the BTI holds, never all flags at once.
//!
//! One path has no such lock to hold, and uses `SmmuV2::irq_lock` instead: the global fault
//! interrupt handler, for the global fault registers. (A context bank's fault is read by the
//! fault worker under the lock of the BTI which holds the bank; a bank which no BTI holds is
//! not touched.) It goes by `SmmuV2::irq_live`, which a power transition changes under
//! `irq_lock` together with the flag of the global registers and the flags of the banks no BTI
//! holds. So whoever finds a flag set, under the lock which goes with it, may use the hardware
//! until it releases that lock.
//!
//! The values are atomics only so that they can be written through a shared reference; nothing
//! relies on them for synchronization.

use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};

use kalloc::prelude::*;
use regio::{Offset, RwUnsafe};
use zx_status::Status;

use crate::arm_smmu::common::SmmuEnv;
use crate::arm_smmu::common::mmio::{HookRead, MmioHookOps, SmmuMmio};
use crate::arm_smmu::v2::registers::gr1::{Cba2r, Cba2rVa64, Cbar, CbarType};
use crate::arm_smmu::v2::registers::s1cbr::{Fsr, Sctlr, Tcr64Bit};

/// The most stream match register groups, and the most context banks, an instance can have.
pub const MAX_SHADOWED: usize = 128;

/// Hook `space` of Global Register Space 0.
pub const SPACE_GR0: u32 = 0;
/// Hook `space` of Global Register Space 1.
pub const SPACE_GR1: u32 = 1;
/// Hook `space` of context bank 0. Bank `n` is `SPACE_CB0 + n`.
pub const SPACE_CB0: u32 = 2;

// Global Register Space 0.
const GR0_CR0: usize = 0x00;
const GR0_CR2: usize = 0x08;
const GR0_ACR: usize = 0x10;
const GR0_SMR: usize = 0x800;
const GR0_S2CR: usize = 0xc00;
// Global Register Space 1.
const GR1_CBAR: usize = 0x000;
const GR1_CBFRSYNRA: usize = 0x400;
const GR1_CBA2R: usize = 0x800;
// A context bank's fault status, fault address and fault syndrome registers.
const CB_FSR: usize = 0x58;
const CB_FAR: usize = 0x60;
const CB_FSYNR0: usize = 0x68;
const CB_IPAFAR: usize = 0x70;
// `SMMU_S2CRn` with `TYPE == 0b10`: a matching transaction faults.
const S2CR_TYPE_FAULT: u32 = 0b10 << 16;
// The span of each of the per-index register arrays above.
const INDEXED_SPAN: usize = MAX_SHADOWED * 4;

/// A shadowed register of a context bank, in the order [`RegShadow`] writes them back.
///
/// `CBA2R` and `CBAR` come first: they say what kind of bank it is, and so what its other
/// registers mean. `SCTLR` comes last: it holds the bank's enables. (The two first are in Global
/// Register Space 1, and are counted with the bank they configure.)
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BankReg {
    /// `SMMU_CBA2Rn`.
    Cba2r = 0,
    /// `SMMU_CBARn`.
    Cbar = 1,
    /// `SMMU_CBn_TCR2`.
    Tcr2 = 2,
    /// `SMMU_CBn_TCR`.
    Tcr = 3,
    /// `SMMU_CBn_TTBR0` (64-bit).
    Ttbr0 = 4,
    /// `SMMU_CBn_TTBR1` (64-bit).
    Ttbr1 = 5,
    /// `SMMU_CBn_MAIR0` or `PRRR`.
    Mair0 = 6,
    /// `SMMU_CBn_MAIR1` or `NMRR`.
    Mair1 = 7,
    /// `SMMU_CBn_CONTEXTIDR`.
    Contextidr = 8,
    /// `SMMU_CBn_ACTLR`.
    Actlr = 9,
    /// `SMMU_CBn_SCTLR`.
    Sctlr = 10,
}

/// Every [`BankReg`], in the order they are written back.
pub const BANK_REGS: [BankReg; 11] = [
    BankReg::Cba2r,
    BankReg::Cbar,
    BankReg::Tcr2,
    BankReg::Tcr,
    BankReg::Ttbr0,
    BankReg::Ttbr1,
    BankReg::Mair0,
    BankReg::Mair1,
    BankReg::Contextidr,
    BankReg::Actlr,
    BankReg::Sctlr,
];

impl BankReg {
    // The register's offset within its page, and whether that page is the bank's own (as
    // opposed to Global Register Space 1, where the offset is that of entry 0).
    const fn place(self) -> (usize, bool) {
        match self {
            Self::Cba2r => (GR1_CBA2R, false),
            Self::Cbar => (GR1_CBAR, false),
            Self::Sctlr => (0x00, true),
            Self::Actlr => (0x04, true),
            Self::Tcr2 => (0x10, true),
            Self::Ttbr0 => (0x20, true),
            Self::Ttbr1 => (0x28, true),
            Self::Tcr => (0x30, true),
            Self::Contextidr => (0x34, true),
            Self::Mair0 => (0x38, true),
            Self::Mair1 => (0x3c, true),
        }
    }

    const fn is_64bit(self) -> bool {
        matches!(self, Self::Ttbr0 | Self::Ttbr1)
    }

    /// Returns whether this register exists only on Stage-1 context banks (Reserved/unimplemented
    /// on `CbarType::S2Translation` banks).
    const fn is_stage1_only(self) -> bool {
        matches!(self, Self::Tcr2 | Self::Ttbr1 | Self::Contextidr | Self::Mair0 | Self::Mair1)
    }

    // Returns the register at `offset` of a bank's page, and whether `offset` is that of the
    // upper half of a 64-bit register.
    const fn from_cb_offset(offset: usize) -> Option<(Self, bool)> {
        Some(match offset {
            0x00 => (Self::Sctlr, false),
            0x04 => (Self::Actlr, false),
            0x10 => (Self::Tcr2, false),
            0x20 => (Self::Ttbr0, false),
            0x24 => (Self::Ttbr0, true),
            0x28 => (Self::Ttbr1, false),
            0x2c => (Self::Ttbr1, true),
            0x30 => (Self::Tcr, false),
            0x34 => (Self::Contextidr, false),
            0x38 => (Self::Mair0, false),
            0x3c => (Self::Mair1, false),
            _ => return None,
        })
    }
}

/// A shadowed global register.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalReg {
    /// `SMMU_sCR0`.
    Cr0 = 0,
    /// `SMMU_sCR2`.
    Cr2 = 1,
    /// `SMMU_sACR`.
    Acr = 2,
}

impl GlobalReg {
    const fn offset(self) -> usize {
        match self {
            Self::Cr0 => GR0_CR0,
            Self::Cr2 => GR0_CR2,
            Self::Acr => GR0_ACR,
        }
    }
}

/// A shadowed register of a stream match register group.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmrgReg {
    /// `SMMU_SMRn`.
    Smr = 0,
    /// `SMMU_S2CRn`.
    S2cr = 1,
}

// Which part of a shadowed register an access covers. Only `TTBRn` is 64 bits wide, and the
// 32-bit translation table formats access its halves separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Whole,
    Low,
    High,
}

// Which shadowed register, if any, an access is to, and whose live flag governs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Global(GlobalReg),
    Smrg(usize, SmrgReg),
    Bank(usize, BankReg, Part),
    // Not shadowed; governed by the global flag, or by that of the given bank.
    OtherGlobal,
    OtherBank(usize),
}

// Classifies an access by where it is, ignoring how many groups and banks the shadow covers
// (`RegShadow::target` applies that).
const fn classify(space: u32, offset: usize, width: usize) -> Target {
    match space {
        SPACE_GR0 => {
            if offset == GR0_CR0 {
                Target::Global(GlobalReg::Cr0)
            } else if offset == GR0_CR2 {
                Target::Global(GlobalReg::Cr2)
            } else if offset == GR0_ACR {
                Target::Global(GlobalReg::Acr)
            } else if offset >= GR0_SMR && offset < GR0_SMR + INDEXED_SPAN {
                Target::Smrg((offset - GR0_SMR) / 4, SmrgReg::Smr)
            } else if offset >= GR0_S2CR && offset < GR0_S2CR + INDEXED_SPAN {
                Target::Smrg((offset - GR0_S2CR) / 4, SmrgReg::S2cr)
            } else {
                Target::OtherGlobal
            }
        }
        SPACE_GR1 => {
            if offset < GR1_CBAR + INDEXED_SPAN {
                Target::Bank((offset - GR1_CBAR) / 4, BankReg::Cbar, Part::Whole)
            } else if offset >= GR1_CBFRSYNRA && offset < GR1_CBFRSYNRA + INDEXED_SPAN {
                Target::OtherBank((offset - GR1_CBFRSYNRA) / 4)
            } else if offset >= GR1_CBA2R && offset < GR1_CBA2R + INDEXED_SPAN {
                Target::Bank((offset - GR1_CBA2R) / 4, BankReg::Cba2r, Part::Whole)
            } else {
                Target::OtherGlobal
            }
        }
        _ => {
            let bank = (space - SPACE_CB0) as usize;
            if bank >= MAX_SHADOWED {
                return Target::OtherGlobal;
            }
            match BankReg::from_cb_offset(offset) {
                Some((reg, upper_half)) => {
                    let part = if !reg.is_64bit() || width == 8 {
                        debug_assert!(!upper_half);
                        Part::Whole
                    } else if upper_half {
                        Part::High
                    } else {
                        Part::Low
                    };
                    Target::Bank(bank, reg, part)
                }
                None => Target::OtherBank(bank),
            }
        }
    }
}

struct Bank {
    live: AtomicBool,
    // One bit per `BankReg`: the shadow holds a value. For `TTBR0` and `TTBR1` that bit is for
    // the low half, and `TTBR0_HIGH_KNOWN` and `TTBR1_HIGH_KNOWN` are for the high halves.
    filled: AtomicU16,
    regs32: [AtomicU32; BANK_REGS.len()],
    ttbr: [AtomicU64; 2],
}

struct Smrg {
    live: AtomicBool,
    // One bit per `SmrgReg`.
    filled: AtomicU16,
    regs: [AtomicU32; 2],
}

const _: () = assert!(BANK_REGS.len() + 2 <= u16::BITS as usize);
const TTBR0_HIGH_KNOWN: u16 = 1 << BANK_REGS.len();
const TTBR1_HIGH_KNOWN: u16 = 1 << (BANK_REGS.len() + 1);

/// The hook functions for an [`SmmuMmio`] handle whose context is a [`RegShadow`].
///
/// A `static`, not a `const`: it has to have one address, because [`RegShadow::in_use`] tells
/// this shadow's handles by it.
static SHADOW_OPS: MmioHookOps = MmioHookOps {
    read: RegShadow::hook_read,
    record: RegShadow::hook_record,
    write: RegShadow::hook_write,
};

/// See the module documentation.
pub struct RegShadow {
    // How many stream match register groups and context banks the shadow covers: those the
    // boot data gave this driver. See `RegShadow::set_limits`.
    num_smrgs: AtomicU32,
    num_cbs: AtomicU32,
    global_live: AtomicBool,
    global_filled: AtomicU16,
    globals: [AtomicU32; 3],
    smrgs: [Smrg; MAX_SHADOWED],
    banks: [Bank; MAX_SHADOWED],
}

// The orderings below are all `Relaxed`: see "Who may touch what" in the module documentation.
const ORD: Ordering = Ordering::Relaxed;

impl RegShadow {
    /// Allocates a shadow which holds no value yet, for hardware which is in use.
    pub fn new_boxed() -> Result<kalloc::Box<Self>, Status> {
        let zeroed = kalloc::Box::<Self>::try_new_zeroed().map_err(|_| Status::NO_MEMORY)?;
        // SAFETY: Every field is an atomic integer or boolean, or an array of them, for which
        // all zeroes is a valid value: nothing filled, nothing live.
        let boxed = unsafe { zeroed.assume_init() };
        boxed.set_all_live(true);
        Ok(boxed)
    }

    /// Returns `mmio`, a handle for the register page `space`, with this shadow's hook.
    ///
    /// # Safety
    ///
    /// - `self` must remain live at a stable memory address for as long as the returned
    ///   [`SmmuMmio`] handle (or any copy or sub-bank derived from it) may be read, written, or
    ///   passed to [`RegShadow::in_use`] or [`RegShadow::smrg_in_use`].
    /// - No `&mut RegShadow` reference to `self` may be created while any returned, copied, or
    ///   sub-bank handle is in use.
    pub(in crate::arm_smmu) unsafe fn hooked(&self, mmio: SmmuMmio, space: u32) -> SmmuMmio {
        // SAFETY: Guaranteed by the caller, and `RegShadow` is `Sync`.
        unsafe { mmio.with_hook(core::ptr::from_ref(self).cast(), space, &SHADOW_OPS) }
    }

    /// Returns whether the hardware behind `mmio`, a handle for one of an instance's register
    /// pages, is in use, which is to say whether an access through `mmio.raw()` is allowed. For
    /// a context bank's page that is the bank's own flag; otherwise the global one. A handle
    /// without this hook is always in use.
    pub(in crate::arm_smmu) fn in_use(mmio: &SmmuMmio) -> bool {
        let Some((ctx, space)) = mmio.hook_of(&SHADOW_OPS) else {
            return true;
        };
        // SAFETY: `ctx` is the `RegShadow` given to `hooked`, which outlives the handle.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.live(if space >= SPACE_CB0 { this.target(space, 0, 4) } else { Target::OtherGlobal })
    }

    /// Returns whether stream match register group `smrg_ndx` behind `gr0` (`SPACE_GR0`) is in
    /// use, i.e. whether accesses to `SMRn` / `S2CRn` reach hardware rather than only the shadow.
    /// A handle without this hook is always in use.
    pub(in crate::arm_smmu) fn smrg_in_use(gr0: &SmmuMmio, smrg_ndx: u32) -> bool {
        let Some((ctx, space)) = gr0.hook_of(&SHADOW_OPS) else {
            return true;
        };
        // SAFETY: `ctx` is the `RegShadow` given to `hooked`, which outlives the handle.
        let this = unsafe { &*ctx.cast::<Self>() };
        debug_assert_eq!(space, SPACE_GR0);
        debug_assert!(smrg_ndx < this.num_smrgs());
        this.live(this.target(space, GR0_SMR + (smrg_ndx as usize) * 4, 4))
    }

    /// Says how many stream match register groups and context banks the shadow covers.
    ///
    /// Policy: groups and banks beyond the counts the boot data gives this driver belong to
    /// whoever limited them (a hypervisor, or Secure firmware). The driver never reads or
    /// writes their registers except to print them (`k smmuv2 dumpregs`), does not keep them,
    /// and does not put them back after a power cycle. An access to one of them through a
    /// hooked handle is passed to the hardware untouched while the hardware is in use.
    pub fn set_limits(&self, num_smrgs: u32, num_cbs: u32) {
        self.num_smrgs.store(num_smrgs.min(MAX_SHADOWED as u32), ORD);
        self.num_cbs.store(num_cbs.min(MAX_SHADOWED as u32), ORD);
    }

    /// Returns the number of stream match register groups the shadow covers.
    #[inline]
    pub fn num_smrgs(&self) -> u32 {
        self.num_smrgs.load(ORD)
    }

    /// Returns the number of context banks the shadow covers.
    #[inline]
    pub fn num_cbs(&self) -> u32 {
        self.num_cbs.load(ORD)
    }

    fn target(&self, space: u32, offset: usize, width: usize) -> Target {
        match classify(space, offset, width) {
            Target::Smrg(ndx, _) if ndx >= self.num_smrgs() as usize => Target::OtherGlobal,
            Target::Bank(ndx, _, _) | Target::OtherBank(ndx) if ndx >= self.num_cbs() as usize => {
                Target::OtherGlobal
            }
            target => target,
        }
    }

    fn slot32(&self, target: Target) -> Option<(&AtomicU32, &AtomicU16, u16)> {
        match target {
            Target::Global(reg) => {
                Some((&self.globals[reg as usize], &self.global_filled, 1 << (reg as usize)))
            }
            Target::Smrg(ndx, reg) => {
                let smrg = &self.smrgs[ndx];
                Some((&smrg.regs[reg as usize], &smrg.filled, 1 << (reg as usize)))
            }
            Target::Bank(ndx, reg, _) if !reg.is_64bit() => {
                let bank = &self.banks[ndx];
                Some((&bank.regs32[reg as usize], &bank.filled, 1 << (reg as usize)))
            }
            _ => None,
        }
    }

    // For a `TTBRn` access: the slot, the bank's "known" bits, and which of those bits the
    // access covers.
    fn slot64(&self, target: Target) -> Option<(&AtomicU64, &AtomicU16, u16, Part)> {
        match target {
            Target::Bank(ndx, reg, part) if reg.is_64bit() => {
                let bank = &self.banks[ndx];
                let (which, high) = if reg == BankReg::Ttbr0 {
                    (0, TTBR0_HIGH_KNOWN)
                } else {
                    (1, TTBR1_HIGH_KNOWN)
                };
                let low = 1 << (reg as usize);
                let bits = match part {
                    Part::Whole => low | high,
                    Part::Low => low,
                    Part::High => high,
                };
                Some((&bank.ttbr[which], &bank.filled, bits, part))
            }
            _ => None,
        }
    }

    fn live(&self, target: Target) -> bool {
        match target {
            Target::Global(_) | Target::OtherGlobal => self.global_live.load(ORD),
            Target::Smrg(ndx, _) => self.smrgs[ndx].live.load(ORD),
            Target::Bank(ndx, _, _) | Target::OtherBank(ndx) => self.banks[ndx].live.load(ORD),
        }
    }

    // Returns the shadowed value of what the access covers, and whether all of it is known.
    fn load(&self, target: Target) -> Option<(u64, bool)> {
        if let Some((val, filled, bits, part)) = self.slot64(target) {
            let known = (filled.load(ORD) & bits) == bits;
            let v = val.load(ORD);
            let v = match part {
                Part::Whole => v,
                Part::Low => v & 0xffff_ffff,
                Part::High => v >> 32,
            };
            return Some((v, known));
        }
        let (val, filled, bit) = self.slot32(target)?;
        let known = (filled.load(ORD) & bit) != 0;
        Some((u64::from(val.load(ORD)), known))
    }

    fn store(&self, target: Target, new: u64) -> bool {
        if let Some((val, filled, bits, part)) = self.slot64(target) {
            let old = val.load(ORD);
            let v = match part {
                Part::Whole => new,
                Part::Low => (old & !0xffff_ffff) | (new & 0xffff_ffff),
                Part::High => (old & 0xffff_ffff) | (new << 32),
            };
            val.store(v, ORD);
            filled.fetch_or(bits, ORD);
            return true;
        }
        let Some((val, filled, bit)) = self.slot32(target) else {
            return false;
        };
        val.store(new as u32, ORD);
        filled.fetch_or(bit, ORD);
        true
    }

    // Records a hardware read-back value only for part(s) of `target` not yet filled (preserving
    // any already-known half of a 64-bit `TTBRn` register), and returns the authoritative value
    // for the requested part (or `new` when unshadowed). Callers must hold the lock that owns
    // `target` (see `# Who may touch what`).
    fn store_if_unfilled(&self, target: Target, new: u64) -> u64 {
        if let Some((val, filled, bits, part)) = self.slot64(target) {
            let known = filled.load(ORD);
            let old = val.load(ORD);
            let v = if (known & bits) == bits {
                old
            } else {
                let low_bit = bits & !(TTBR0_HIGH_KNOWN | TTBR1_HIGH_KNOWN);
                let high_bit = bits & (TTBR0_HIGH_KNOWN | TTBR1_HIGH_KNOWN);
                let merged = match part {
                    Part::Whole => {
                        let lo = if (known & low_bit) != 0 {
                            old & 0xffff_ffff
                        } else {
                            new & 0xffff_ffff
                        };
                        let hi = if (known & high_bit) != 0 {
                            old & !0xffff_ffff
                        } else {
                            new & !0xffff_ffff
                        };
                        hi | lo
                    }
                    Part::Low => (old & !0xffff_ffff) | (new & 0xffff_ffff),
                    Part::High => (old & 0xffff_ffff) | (new << 32),
                };
                val.store(merged, ORD);
                filled.fetch_or(bits, ORD);
                merged
            };
            return match part {
                Part::Whole => v,
                Part::Low => v & 0xffff_ffff,
                Part::High => v >> 32,
            };
        }
        let Some((val, filled, bit)) = self.slot32(target) else {
            return new;
        };
        if (filled.load(ORD) & bit) == 0 {
            val.store(new as u32, ORD);
            filled.fetch_or(bit, ORD);
            u64::from(new as u32)
        } else {
            u64::from(val.load(ORD))
        }
    }

    /// Hook callback for [`MmioHookOps::read`].
    ///
    /// # Safety
    /// `ctx` must be a valid pointer to a live [`RegShadow`] with no concurrent `&mut RegShadow`
    /// references, as guaranteed by [`RegShadow::hooked`].
    unsafe fn hook_read(ctx: *const (), space: u32, offset: usize, width: usize) -> HookRead {
        // SAFETY: `ctx` is the `RegShadow` given to `hooked`, which outlives the handle.
        let this = unsafe { &*ctx.cast::<Self>() };
        let target = this.target(space, offset, width);
        // Nothing accesses a 32-bit register 64 bits at a time.
        debug_assert!(width == 4 || this.slot32(target).is_none());
        match this.load(target) {
            Some((val, true)) => HookRead::Value(val),
            // Never written and never read: what the hardware holds is what a bootloader or
            // firmware left, and is the value to keep.
            Some((_, false)) if this.live(target) => HookRead::HardwareThenRecord,
            // The same, of hardware which has never been looked at. There is nothing to
            // inherit from yet.
            Some((val, false)) => HookRead::Value(val),
            None if this.live(target) => HookRead::Hardware,
            // Not shadowed, and no hardware to ask: status which reads as nothing to report.
            None => HookRead::Value(0),
        }
    }

    /// Hook callback for [`MmioHookOps::record`].
    ///
    /// # Safety
    /// `ctx` must be a valid pointer to a live [`RegShadow`] with no concurrent `&mut RegShadow`
    /// references, as guaranteed by [`RegShadow::hooked`].
    unsafe fn hook_record(
        ctx: *const (),
        space: u32,
        offset: usize,
        width: usize,
        val: u64,
    ) -> u64 {
        // SAFETY: As for `hook_read`.
        let this = unsafe { &*ctx.cast::<Self>() };
        this.store_if_unfilled(this.target(space, offset, width), val)
    }

    /// Hook callback for [`MmioHookOps::write`].
    ///
    /// # Safety
    /// `ctx` must be a valid pointer to a live [`RegShadow`] with no concurrent `&mut RegShadow`
    /// references, as guaranteed by [`RegShadow::hooked`].
    unsafe fn hook_write(
        ctx: *const (),
        space: u32,
        offset: usize,
        width: usize,
        val: u64,
    ) -> bool {
        // SAFETY: As for `hook_read`.
        let this = unsafe { &*ctx.cast::<Self>() };
        let target = this.target(space, offset, width);
        this.store(target, val);
        this.live(target)
    }

    /// Sets every live flag. For an instance which nothing else can see yet (`SmmuV2::init`)
    /// only: once it is published, each flag is changed under the lock of whoever owns the
    /// registers it speaks for, one at a time.
    pub fn set_all_live(&self, live: bool) {
        self.global_live.store(live, ORD);
        for smrg in self.smrgs.iter() {
            smrg.live.store(live, ORD);
        }
        for bank in self.banks.iter() {
            bank.live.store(live, ORD);
        }
    }

    /// Returns whether the global registers are in use.
    #[inline]
    pub fn global_live(&self) -> bool {
        self.global_live.load(ORD)
    }

    /// Sets whether the global registers are in use.
    #[inline]
    pub fn set_global_live(&self, live: bool) {
        self.global_live.store(live, ORD);
    }

    /// Sets whether stream match register group `ndx` is in use.
    #[inline]
    pub fn set_smrg_live(&self, ndx: u32, live: bool) {
        self.smrgs[ndx as usize].live.store(live, ORD);
    }

    /// Sets whether context bank `ndx` is in use.
    #[inline]
    pub fn set_bank_live(&self, ndx: u32, live: bool) {
        self.banks[ndx as usize].live.store(live, ORD);
    }

    /// Returns whether context bank `ndx` is in use.
    #[inline]
    pub fn bank_live(&self, ndx: u32) -> bool {
        self.banks[ndx as usize].live.load(ORD)
    }

    /// Returns the shadowed value of a global register, if there is one.
    pub fn global(&self, reg: GlobalReg) -> Option<u32> {
        ((self.global_filled.load(ORD) & (1 << (reg as usize))) != 0)
            .then(|| self.globals[reg as usize].load(ORD))
    }

    /// Returns the shadowed value of a register of stream match register group `ndx`, if there
    /// is one.
    pub fn smrg(&self, ndx: u32, reg: SmrgReg) -> Option<u32> {
        if ndx >= self.num_smrgs() {
            return None;
        }
        let smrg = &self.smrgs[ndx as usize];
        ((smrg.filled.load(ORD) & (1 << (reg as usize))) != 0)
            .then(|| smrg.regs[reg as usize].load(ORD))
    }

    /// Returns the shadowed value of a register of context bank `ndx`, if there is one.
    pub fn bank(&self, ndx: u32, reg: BankReg) -> Option<u64> {
        if ndx >= self.num_cbs() {
            return None;
        }
        let bank = &self.banks[ndx as usize];
        let need = match reg {
            BankReg::Ttbr0 => (1 << (reg as usize)) | TTBR0_HIGH_KNOWN,
            BankReg::Ttbr1 => (1 << (reg as usize)) | TTBR1_HIGH_KNOWN,
            _ => 1 << (reg as usize),
        };
        ((bank.filled.load(ORD) & need) == need).then(|| match reg {
            BankReg::Ttbr0 => bank.ttbr[0].load(ORD),
            BankReg::Ttbr1 => bank.ttbr[1].load(ORD),
            _ => u64::from(bank.regs32[reg as usize].load(ORD)),
        })
    }

    /// Writes `SMR = 0` (no stream matches) and an `S2CR` of type "fault" to stream match
    /// register group `ndx` of the hardware. The shadow is not changed.
    pub(in crate::arm_smmu) fn hw_invalidate_smrg(gr0: &SmmuMmio, ndx: u32) {
        let gr0 = gr0.raw();
        let at = (ndx as usize) * 4;
        // `SMR` first: once it is invalid, nothing uses the `S2CR`.
        gr0.write32(Offset::<u32, RwUnsafe>::new(GR0_SMR + at), 0);
        gr0.write32(Offset::<u32, RwUnsafe>::new(GR0_S2CR + at), S2CR_TYPE_FAULT);
    }

    /// Writes the shadowed `S2CR` and then `SMR` of stream match register group `ndx` to the
    /// hardware. A register the shadow has no value for is written as the invalid, faulting
    /// value [`RegShadow::hw_invalidate_smrg`] writes.
    pub(in crate::arm_smmu) fn hw_replay_smrg(&self, gr0: &SmmuMmio, ndx: u32) {
        let gr0 = gr0.raw();
        let at = (ndx as usize) * 4;
        // `S2CR` first: `SMR` is what makes the group match, and what it matches must be routed
        // where the shadow says by then.
        gr0.write32(
            Offset::<u32, RwUnsafe>::new(GR0_S2CR + at),
            self.smrg(ndx, SmrgReg::S2cr).unwrap_or(S2CR_TYPE_FAULT),
        );
        gr0.write32(
            Offset::<u32, RwUnsafe>::new(GR0_SMR + at),
            self.smrg(ndx, SmrgReg::Smr).unwrap_or(0),
        );
    }

    /// Writes every shadowed register of context bank `ndx` to the hardware, `SCTLR` (which
    /// holds the bank's enables) last, and clears the bank's fault status before that.
    /// `cb` is the bank's own page. A register the shadow has no value for is not written, and
    /// Stage-1-only registers are skipped when `CBAR.TYPE == CbarType::S2Translation`.
    pub(in crate::arm_smmu) fn hw_replay_bank(&self, gr1: &SmmuMmio, cb: &SmmuMmio, ndx: u32) {
        let (gr1, cb) = (gr1.raw(), cb.raw());
        let is_stage2 = self
            .bank(ndx, BankReg::Cbar)
            .is_some_and(|v| Cbar::from_value(v as u32).cbar_type() == CbarType::S2Translation);
        for reg in BANK_REGS {
            if is_stage2 && reg.is_stage1_only() {
                continue;
            }
            let Some(val) = self.bank(ndx, reg) else {
                continue;
            };
            if reg == BankReg::Sctlr {
                // Whatever the fault status and syndrome registers came up holding is not a
                // fault. The syndrome is zeroed, as the fault handler leaves it; the status
                // bits are cleared by writing ones to them.
                gr1.write32(Offset::<u32, RwUnsafe>::new(GR1_CBFRSYNRA + (ndx as usize) * 4), 0);
                cb.write64(Offset::<u64, RwUnsafe>::new(CB_FAR), 0);
                cb.write32(Offset::<u32, RwUnsafe>::new(CB_FSYNR0), 0);
                if is_stage2 {
                    cb.write64(Offset::<u64, RwUnsafe>::new(CB_IPAFAR), 0);
                }
                cb.write32(Offset::<u32, RwUnsafe>::new(CB_FSR), Fsr::CLEAR_ALL);
            }
            match reg.place() {
                (offset, false) => gr1
                    .write32(Offset::<u32, RwUnsafe>::new(offset + (ndx as usize) * 4), val as u32),
                (offset, true) if reg.is_64bit() => {
                    cb.write64(Offset::<u64, RwUnsafe>::new(offset), val);
                }
                (offset, true) => cb.write32(Offset::<u32, RwUnsafe>::new(offset), val as u32),
            }
        }
    }

    /// Stops translation table walks and fault interrupts in the hardware of context bank `ndx`
    /// without turning off stage-1 translation (`SCTLR.M` stays set on a translating stage-1
    /// bank, with `TCR.EPD0 = 1` and `EPD1 = 1`), so an in-flight transaction that matched a
    /// stream match register just before `hw_invalidate_smrg` faults rather than bypassing stage 1
    /// (`IHI 0062D.c` section 16.2). Follow with `TLBIASID` + `TLBSYNC` (or `TLBGSYNC`) and then
    /// [`Self::hw_disable_bank`] once in-flight transactions have completed. The shadow is not
    /// changed.
    pub(in crate::arm_smmu) fn hw_stop_bank_walks(&self, cb: &SmmuMmio, ndx: u32) {
        let cb_raw = cb.raw();
        let Some(sctlr_val) = self.bank(ndx, BankReg::Sctlr) else {
            return;
        };
        let sctlr = Sctlr::from_value(sctlr_val as u32);
        if sctlr.m() == 0 {
            if sctlr.cfie() != 0 {
                let mut stopped = sctlr;
                stopped.set_cfie(0).write_to(&cb_raw);
            }
            return;
        }
        let is_s1 = self
            .bank(ndx, BankReg::Cbar)
            .is_some_and(|v| Cbar::from_value(v as u32).cbar_type() != CbarType::S2Translation);
        let is_va64 = self
            .bank(ndx, BankReg::Cba2r)
            .is_some_and(|v| Cba2r::from_value(v as u32).va64() == Cba2rVa64::Va64);
        if is_s1
            && is_va64
            && let Some(tcr_val) = self.bank(ndx, BankReg::Tcr)
        {
            Tcr64Bit::from_value(tcr_val as u32).set_epd0(1).set_epd1(1).write_to(&cb_raw);
        }
        let mut stopped = sctlr;
        stopped.set_cfie(0).write_to(&cb_raw);
        SmmuEnv::device_memory_barrier();
    }

    /// Writes `SCTLR = 0` to the hardware of the context bank whose page is `cb`: translation
    /// and its fault interrupt off, so that the hardware reads nothing through the bank's
    /// translation table base. The shadow is not changed.
    pub(in crate::arm_smmu) fn hw_disable_bank(cb: &SmmuMmio) {
        cb.raw().write32(Offset::<u32, RwUnsafe>::new(BankReg::Sctlr.place().0), 0);
    }

    /// Reads `ACTLR` of context bank `ndx` from the hardware, and returns the shadow's value
    /// and the hardware's if they differ. For a log line, and nothing else: `ACTLR` is
    /// IMPLEMENTATION DEFINED, and need not read as written.
    pub(in crate::arm_smmu) fn hw_actlr_difference(
        &self,
        cb: &SmmuMmio,
        ndx: u32,
    ) -> Option<(u32, u32)> {
        let want = self.bank(ndx, BankReg::Actlr)? as u32;
        let has = cb.raw().read32(Offset::<u32, RwUnsafe>::new(BankReg::Actlr.place().0));
        (want != has).then_some((want, has))
    }

    /// Writes the shadowed value of global register `reg` to the hardware, with the bits of
    /// `clear` cleared. Does nothing if the shadow has no value for it.
    pub(in crate::arm_smmu) fn hw_replay_global(&self, gr0: &SmmuMmio, reg: GlobalReg, clear: u32) {
        if let Some(val) = self.global(reg) {
            gr0.raw().write32(Offset::<u32, RwUnsafe>::new(reg.offset()), val & !clear);
        }
    }

    /// Reads every shadowed global register (`sCR0`, `sCR2`, `sACR`) that the shadow has no value
    /// for yet through `gr0`. Caller must hold `SmmuV2::lock`.
    pub(in crate::arm_smmu) fn fill_global(&self, gr0: &SmmuMmio) {
        for reg in [GlobalReg::Cr0, GlobalReg::Cr2, GlobalReg::Acr] {
            let _ = gr0.read32(Offset::<u32, RwUnsafe>::new(reg.offset()));
        }
    }

    /// Reads the shadowed registers (`SMR`, `S2CR`) of stream match register group `ndx` that the
    /// shadow has no value for yet through `gr0`. Caller must hold the owner's lock (`bti.lock`
    /// for an owned SMRG, or `SmmuV2::lock` for an unowned SMRG).
    pub(in crate::arm_smmu) fn fill_smrg(&self, gr0: &SmmuMmio, ndx: u32) {
        let at = (ndx as usize) * 4;
        let _ = gr0.read32(Offset::<u32, RwUnsafe>::new(GR0_SMR + at));
        let _ = gr0.read32(Offset::<u32, RwUnsafe>::new(GR0_S2CR + at));
    }

    /// Reads the shadowed registers of context bank `ndx` that the shadow has no value for yet
    /// through `gr1` and `cb`, skipping Stage-1-only registers when `CBAR.TYPE ==
    /// CbarType::S2Translation`. Caller must hold the owner's lock (`bti.lock` for an owned bank,
    /// or `SmmuV2::lock` for an unowned bank).
    pub(in crate::arm_smmu) fn fill_bank(&self, gr1: &SmmuMmio, cb: &SmmuMmio, ndx: u32) {
        let mut is_stage2 = false;
        for reg in BANK_REGS {
            if is_stage2 && reg.is_stage1_only() {
                continue;
            }
            match reg.place() {
                (offset, false) => {
                    let val = gr1.read32(Offset::<u32, RwUnsafe>::new(offset + (ndx as usize) * 4));
                    if reg == BankReg::Cbar
                        && Cbar::from_value(val).cbar_type() == CbarType::S2Translation
                    {
                        is_stage2 = true;
                    }
                }
                (offset, true) if reg.is_64bit() => {
                    let _ = cb.read64(Offset::<u64, RwUnsafe>::new(offset));
                }
                (offset, true) => {
                    let _ = cb.read32(Offset::<u32, RwUnsafe>::new(offset));
                }
            }
        }
    }

    /// Reads, through `gr0`, `gr1` and the context bank handle `cb(n)`, every register the
    /// shadow covers and has no value for yet, so that it has one for each.
    ///
    /// Callers must hold `SmmuV2::lock` and synchronize with active BTI locks so no BTI
    /// concurrently mutates the SMRGs or context banks being filled.
    #[cfg(any(ktest, not(is_kernel)))]
    pub(in crate::arm_smmu) fn fill_all(
        &self,
        gr0: &SmmuMmio,
        gr1: &SmmuMmio,
        cb: impl Fn(u32) -> SmmuMmio,
    ) {
        self.fill_global(gr0);
        for ndx in 0..self.num_smrgs() {
            self.fill_smrg(gr0, ndx);
        }
        for ndx in 0..self.num_cbs() {
            let bank = cb(ndx);
            self.fill_bank(gr1, &bank, ndx);
        }
    }

    /// Compares every shadowed global register which has a value with the hardware, read through
    /// `gr0.raw()`. Calls `mismatch` for each differing register and returns whether none did.
    pub(in crate::arm_smmu) fn compare_globals_with_hardware(
        &self,
        gr0: &SmmuMmio,
        mut mismatch: impl FnMut(&str, u32, u64, u64),
    ) -> bool {
        use regio::{Offset, RwUnsafe};
        let gr0 = gr0.raw();
        let mut ok = true;
        for (what, reg) in
            [("sCR0", GlobalReg::Cr0), ("sCR2", GlobalReg::Cr2), ("sACR", GlobalReg::Acr)]
        {
            if let Some(shadow) = self.global(reg) {
                let hw = gr0.read32(Offset::<u32, RwUnsafe>::new(reg.offset()));
                if shadow != hw {
                    mismatch(what, 0, u64::from(shadow), u64::from(hw));
                    ok = false;
                }
            }
        }
        ok
    }

    /// Compares every shadowed register of stream match register group `ndx` which has a value
    /// with the hardware, read through `gr0.raw()`. Calls `mismatch` for each differing register
    /// and returns whether none did.
    pub(in crate::arm_smmu) fn compare_smrg_with_hardware(
        &self,
        gr0: &SmmuMmio,
        ndx: u32,
        mut mismatch: impl FnMut(&str, u32, u64, u64),
    ) -> bool {
        use regio::{Offset, RwUnsafe};
        let gr0 = gr0.raw();
        let at = (ndx as usize) * 4;
        let mut ok = true;
        if let Some(shadow) = self.smrg(ndx, SmrgReg::Smr) {
            let hw = gr0.read32(Offset::<u32, RwUnsafe>::new(GR0_SMR + at));
            if shadow != hw {
                mismatch("SMR", ndx, u64::from(shadow), u64::from(hw));
                ok = false;
            }
        }
        if let Some(shadow) = self.smrg(ndx, SmrgReg::S2cr) {
            let hw = gr0.read32(Offset::<u32, RwUnsafe>::new(GR0_S2CR + at));
            if shadow != hw {
                mismatch("S2CR", ndx, u64::from(shadow), u64::from(hw));
                ok = false;
            }
        }
        ok
    }

    /// Compares every shadowed register of context bank `ndx` which has a value with the hardware,
    /// read through `gr1.raw()` and `cb.raw()`, skipping Stage-1-only registers when
    /// `CBAR.TYPE == CbarType::S2Translation`. Calls `mismatch` for each differing register and
    /// returns whether none did.
    pub(in crate::arm_smmu) fn compare_bank_with_hardware(
        &self,
        gr1: &SmmuMmio,
        cb: &SmmuMmio,
        ndx: u32,
        mut mismatch: impl FnMut(&str, u32, u64, u64),
    ) -> bool {
        let (gr1, bank) = (gr1.raw(), cb.raw());
        let is_stage2 = self
            .bank(ndx, BankReg::Cbar)
            .is_some_and(|v| Cbar::from_value(v as u32).cbar_type() == CbarType::S2Translation);
        let mut ok = true;
        for reg in BANK_REGS {
            if is_stage2 && reg.is_stage1_only() {
                continue;
            }
            let Some(shadow) = self.bank(ndx, reg) else {
                continue;
            };
            let hw = match reg.place() {
                (offset, false) => {
                    u64::from(gr1.read32(Offset::<u32, RwUnsafe>::new(offset + (ndx as usize) * 4)))
                }
                (offset, true) if reg.is_64bit() => {
                    bank.read64(Offset::<u64, RwUnsafe>::new(offset))
                }
                (offset, true) => u64::from(bank.read32(Offset::<u32, RwUnsafe>::new(offset))),
            };
            if shadow != hw {
                mismatch(reg.name(), ndx, shadow, hw);
                ok = false;
            }
        }
        ok
    }

    /// Compares every shadowed register which has a value with the hardware, read through the
    /// handles as for [`RegShadow::fill_all`] but without their hooks. Calls `mismatch` with a
    /// description, the shadowed value and the hardware's for each which differs, and returns
    /// whether none did.
    pub(in crate::arm_smmu) fn compare_with_hardware(
        &self,
        gr0: &SmmuMmio,
        gr1: &SmmuMmio,
        cb: impl Fn(u32) -> SmmuMmio,
        mut mismatch: impl FnMut(&str, u32, u64, u64),
    ) -> bool {
        let mut ok = self.compare_globals_with_hardware(gr0, &mut mismatch);
        for ndx in 0..self.num_smrgs() {
            ok &= self.compare_smrg_with_hardware(gr0, ndx, &mut mismatch);
        }
        for ndx in 0..self.num_cbs() {
            let bank = cb(ndx);
            ok &= self.compare_bank_with_hardware(gr1, &bank, ndx, &mut mismatch);
        }
        ok
    }
}

impl BankReg {
    /// Returns the register's name, for diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cba2r => "CBA2R",
            Self::Tcr2 => "TCR2",
            Self::Tcr => "TCR",
            Self::Ttbr0 => "TTBR0",
            Self::Ttbr1 => "TTBR1",
            Self::Mair0 => "MAIR0",
            Self::Mair1 => "MAIR1",
            Self::Contextidr => "CONTEXTIDR",
            Self::Actlr => "ACTLR",
            Self::Cbar => "CBAR",
            Self::Sctlr => "SCTLR",
        }
    }
}
