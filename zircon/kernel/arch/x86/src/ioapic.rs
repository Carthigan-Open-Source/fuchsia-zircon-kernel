// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::apic::{
    ApicInterruptDeliveryMode, ApicInterruptDstMode, GsiRange, IoApicDescriptor, IoApicIsaOverride,
    NUM_ISA_IRQS,
};
use crate::arch_rs::x86::interrupts::{X86_INT_PLATFORM_BASE, X86_INT_PLATFORM_MAX};
#[cfg(console_enabled)]
use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
use crate::dev_interrupt::{InterruptPolarity, InterruptTriggerMode};
use crate::ksync_kernel::TrackedSpinlock;
use crate::vm::arch_vm_aspace::{ArchMmuFlags, CachePolicy};
use crate::vm::vm_aspace::{Commit, VmAspace};
#[allow(unused_imports)]
use core::ffi::c_int;
use core::fmt::Write;
use core::pin::Pin;
use debug::ltrace::KernelConsoleWriter;
use debug::ltracef;
use fbl::NameArray;
use kalloc::Box;
use kalloc::prelude::*;
use ksync::{KMutex, guarded, lock};
use lazy_init::LazyInit;
use zx_status::Status;

const LOCAL_TRACE: u32 = 0;

// IO APIC register offsets
const IO_APIC_REG_VER: u8 = 0x01;

// The minimum address space required past the base address
const IO_APIC_WINDOW_SIZE: usize = 0x44;

// Reg select offsets in MMIO bank
const IO_APIC_REGSEL: regio::Offset<u32, regio::RwSafe> = regio::Offset::new(0x00);
const IO_APIC_WIN: regio::Offset<u32, regio::RwSafe> = regio::Offset::new(0x10);
/// Direct EOI register (write-only, supported on IO-APIC version >= 0x20).
const IO_APIC_EOI: regio::Offset<u32, regio::WoUnsafe> = regio::Offset::new(0x40);

/// Minimum IO-APIC version supporting the direct EOI register at offset 0x40.
const IO_APIC_VER_EOI_MIN: u8 = 0x20;

/// Valid IO-APIC interrupt vector range per the Intel IO-APIC specification (`0x10..=0xfe`).
const IO_APIC_VECTOR_MIN: u8 = 0x10;
const IO_APIC_VECTOR_MAX: u8 = 0xfe;

// Technically this can be larger, but the spec as of the 100-Series doesn't
// guarantee where the additional redirections will be.
const IO_APIC_NUM_REDIRECTIONS: usize = 120;
zr::static_assert!(
    IO_APIC_NUM_REDIRECTIONS > 0 && 0x10 + 2 * (IO_APIC_NUM_REDIRECTIONS - 1) < u8::MAX as usize
);

const IO_APIC_RTE_LOW_MASKED: u32 = 1 << 16;
const IO_APIC_RTE_LOW_TRIGGER_MODE: u32 = 1 << 15;
const IO_APIC_RTE_LOW_REMOTE_IRR: u32 = 1 << 14;
const IO_APIC_RTE_LOW_DELIVERY_STATUS: u32 = 1 << 12;
const IO_APIC_RTE_LOW_DELIVERY_MODE_SHIFT: u32 = 8;
const IO_APIC_RTE_LOW_DELIVERY_MODE_MASK: u32 = 0x7 << IO_APIC_RTE_LOW_DELIVERY_MODE_SHIFT;
const IO_APIC_RTE_LOW_VECTOR_MASK: u32 = 0xff;
/// Read-only hardware status bits in the low 32 bits of an RTE.
const IO_APIC_RTE_LOW_RO_MASK: u32 = IO_APIC_RTE_LOW_DELIVERY_STATUS | IO_APIC_RTE_LOW_REMOTE_IRR;

const IO_APIC_RTE_MASKED: u64 = IO_APIC_RTE_LOW_MASKED as u64;

/// Maximum polls waiting for an in-flight IO-APIC delivery (Delivery Status bit 12) to complete
/// while holding the IO-APIC spinlock.
const MAX_DELIVERY_STATUS_POLLS: usize = 1024;

#[derive(Debug)]
/// Struct for tracking all we need to know about each IO APIC
struct IoApic {
    desc: IoApicDescriptor,
    version: u8,
    /// The index of the last redirection entry
    max_redirection_entry: u8,
    bank: IoApicBank,
}

/// A bank over an IOAPIC's MMIO window.
///
/// Safety invariant:
///
/// - `bank` covers a 4-byte aligned IOAPIC MMIO window of `IO_APIC_WINDOW_SIZE` bytes mapped
///   with read/write uncached-device permissions that is never unmapped.
/// - Accesses to `IO_APIC_REGSEL` (`0x00`) and `IO_APIC_WIN` (`0x10`) never trap and writing any
///   `u32` value to them is sound.
/// - When `has_eoi` is `true`, the IOAPIC implements the direct EOI register at `IO_APIC_EOI`
///   (`0x40`, version >= `IO_APIC_VER_EOI_MIN`), writes to `IO_APIC_EOI` never trap, and writing
///   a `u32` with reserved bits 31:8 cleared (`vector as u32`) is sound.
#[derive(Clone, Copy, Debug)]
struct IoApicBank {
    bank: regio::MmioBank<u32>,
    has_eoi: bool,
}

impl IoApicBank {
    /// Probes an IOAPIC at `vaddr` by reading `IO_APIC_REG_VER` and returns the initialized bank
    /// (with `has_eoi` derived from the reported version) along with the raw version register
    /// value.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `[vaddr, vaddr + IO_APIC_WINDOW_SIZE)` is a 4-byte aligned IOAPIC MMIO window mapped
    ///   with read/write uncached-device permissions that is never unmapped.
    /// - Accesses to `IO_APIC_REGSEL` (`0x00`) and `IO_APIC_WIN` (`0x10`) never trap and writing
    ///   any `u32` value to either is sound.
    /// - No concurrent accesses to this IOAPIC's `IO_APIC_REGSEL` or `IO_APIC_WIN` occur during
    ///   the probe (so the indirect `IO_APIC_REG_VER` read cannot observe another register).
    /// - If the hardware reports version >= `IO_APIC_VER_EOI_MIN` in `IO_APIC_REG_VER`, the
    ///   IOAPIC implements `IO_APIC_EOI` (`0x40`), writes to `IO_APIC_EOI` never trap, and
    ///   writing a `u32` with reserved bits 31:8 cleared (`vector as u32`) is sound.
    unsafe fn probe(vaddr: usize) -> (Self, u32) {
        // SAFETY: The caller guarantees that `[vaddr, vaddr + IO_APIC_WINDOW_SIZE)` is permanently
        // mapped MMIO (satisfying `MmioBank::new`).
        let mut bank = Self {
            bank: unsafe { regio::MmioBank::new(vaddr, IO_APIC_WINDOW_SIZE) },
            has_eoi: false,
        };
        let ver = bank.read_reg(IO_APIC_REG_VER);
        // Safety invariant: By `probe`'s `# Safety` bullets 3-4, `IoApicBank::read_reg`'s
        // `# Safety-usable invariant` (reading `IO_APIC_REG_VER` with no concurrent accesses), and
        // `io_apic_ver_version`'s `# Safety-usable invariant` (extracting version bits 7:0),
        // `has_eoi` is `true` only when the hardware reports version >= `IO_APIC_VER_EOI_MIN` and
        // soundly implements `IO_APIC_EOI`.
        bank.has_eoi = io_apic_ver_version(ver) >= IO_APIC_VER_EOI_MIN;
        (bank, ver)
    }

    /// Returns the base virtual address of this IOAPIC's MMIO window.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns the exact `vaddr` passed to [`IoApicBank::probe`] (the base of the permanently
    /// mapped `IO_APIC_WINDOW_SIZE` MMIO window established by [`IoApicBank`]'s safety invariant).
    fn base(&self) -> usize {
        self.bank.base()
    }
}

impl IoApic {
    fn bank(&self) -> &IoApicBank {
        &self.bank
    }
}

#[guarded]
struct IoApicState {
    /// Track all IO APICs in the system
    io_apics: Box<[IoApic]>,
    /// The first 16 global IRQs are identity mapped to the legacy ISA IRQs unless
    /// we are told otherwise.  This tracks the actual mapping.
    isa_overrides: [IoApicIsaOverride; NUM_ISA_IRQS],

    #[mutex]
    lock: KMutex<TrackedSpinlock>,
}

static IO_APIC_STATE: LazyInit<IoApicState> = LazyInit::uninit();

const fn io_apic_reg_rte(idx: u8) -> u8 {
    assert!((idx as usize) < IO_APIC_NUM_REDIRECTIONS);
    0x10 + 2 * idx
}

fn io_apic_ver_max_redir_entry(v: u32) -> u8 {
    ((v >> 16) & 0xff) as u8
}

/// Extracts the 8-bit hardware version field (bits 7:0) from an `IO_APIC_REG_VER` value.
///
/// # Safety-usable invariant
///
/// Returns bits 7:0 of `v` unmodified.
fn io_apic_ver_version(v: u32) -> u8 {
    (v & 0xff) as u8
}

fn io_apic_rte_dst(v: u8) -> u64 {
    (v as u64) << 56
}

fn io_apic_rte_trigger_mode(tm: InterruptTriggerMode) -> u64 {
    (tm as u64) << 15
}

fn io_apic_rte_polarity(p: InterruptPolarity) -> u64 {
    (p as u64) << 13
}

fn io_apic_rte_dst_mode(dm: ApicInterruptDstMode) -> u64 {
    (dm as u64) << 11
}

fn io_apic_rte_delivery_mode(dm: ApicInterruptDeliveryMode) -> u64 {
    ((dm as u64) & 0x7) << 8
}

fn io_apic_rte_vector(x: u8) -> u64 {
    (x as u64) & 0xff
}

fn io_apic_rte_get_polarity(r: u64) -> InterruptPolarity {
    if ((r >> 13) & 0x1) != 0 { InterruptPolarity::Low } else { InterruptPolarity::High }
}

fn io_apic_rte_get_trigger_mode(r: u64) -> InterruptTriggerMode {
    if ((r >> 15) & 0x1) != 0 { InterruptTriggerMode::Level } else { InterruptTriggerMode::Edge }
}

fn io_apic_rte_get_vector(r: u64) -> u8 {
    (r & 0xFF) as u8
}

const fn is_vectored_delivery_mode(del_mode: u8) -> bool {
    del_mode == ApicInterruptDeliveryMode::Fixed as u8
        || del_mode == ApicInterruptDeliveryMode::LowestPri as u8
}

fn is_valid_platform_vector(vector: u8) -> bool {
    (X86_INT_PLATFORM_BASE.0..=X86_INT_PLATFORM_MAX.0).contains(&vector)
}

fn is_valid_io_apic_vector(vector: u8) -> bool {
    (IO_APIC_VECTOR_MIN..=IO_APIC_VECTOR_MAX).contains(&vector)
}

trait IoApicRegisters {
    fn supports_eoi(&self) -> bool;
    fn read_reg(&self, reg: u8) -> u32;
    fn write_reg(&self, reg: u8, val: u32);
    fn write_eoi(&self, vector: u8);
}

impl IoApicRegisters for IoApicBank {
    fn supports_eoi(&self) -> bool {
        self.has_eoi
    }

    /// Reads indirect IO-APIC register `reg` by writing `IO_APIC_REGSEL` and reading `IO_APIC_WIN`.
    ///
    /// # Safety-usable invariant
    ///
    /// When serialized with respect to other accesses to this IO-APIC's `IO_APIC_REGSEL` and
    /// `IO_APIC_WIN`, returns the hardware register value at indirect index `reg`.
    fn read_reg(&self, reg: u8) -> u32 {
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_REGSEL` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.bank.at(IO_APIC_REGSEL) }.write(reg as u32);
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_WIN` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.bank.at(IO_APIC_WIN) }.read()
    }

    fn write_reg(&self, reg: u8, val: u32) {
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_REGSEL` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.bank.at(IO_APIC_REGSEL) }.write(reg as u32);
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_WIN` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.bank.at(IO_APIC_WIN) }.write(val);
    }

    fn write_eoi(&self, vector: u8) {
        assert!(self.has_eoi, "IO-APIC direct EOI requires version >= 0x20");
        // SAFETY: By the safety invariant of `IoApicBank` and the `self.has_eoi` check above,
        // `IO_APIC_EOI` (`0x40`, 4 bytes) is implemented on this IOAPIC (version >=
        // `IO_APIC_VER_EOI_MIN`) within the permanently mapped read/write `IO_APIC_WINDOW_SIZE`
        // (`0x44`) MMIO window and writes to it never trap (satisfying `MmioBank::at`).
        let eoi = unsafe { self.bank.at(IO_APIC_EOI) };
        // SAFETY: By the safety invariant of `IoApicBank` and the `self.has_eoi` check above,
        // writing a `u32` with reserved bits 31:8 cleared to `IO_APIC_EOI` is sound, and
        // `vector as u32` has bits 31:8 cleared (satisfying `regio::Register::write` on
        // `WoUnsafe`).
        unsafe { eoi.write(vector as u32) };
    }
}

fn irq_reg_id(io_apic: &IoApic, global_irq: u32) -> u8 {
    assert!(global_irq >= io_apic.desc.global_irq_base);
    let offset = global_irq - io_apic.desc.global_irq_base;
    assert!(offset <= io_apic.max_redirection_entry as u32);
    io_apic_reg_rte(offset as u8)
}

fn read_redirection_entry(io_apic: &IoApic, global_irq: u32) -> u64 {
    let bank = io_apic.bank();
    let reg_id = irq_reg_id(io_apic, global_irq);
    let mut result: u64 = 0;
    result |= bank.read_reg(reg_id) as u64;
    result |= (bank.read_reg(reg_id + 1) as u64) << 32;
    result
}

fn write_redirection_entry_regs<R: IoApicRegisters>(regs: &R, reg_id: u8, value: u64) {
    let low = (value as u32) & !IO_APIC_RTE_LOW_RO_MASK;
    let high = (value >> 32) as u32;
    // Write the masked low dword first so an interrupt cannot fire with mixed old/new dwords
    // while updating the high dword, then unmask last if requested.
    regs.write_reg(reg_id, low | IO_APIC_RTE_LOW_MASKED);
    regs.write_reg(reg_id + 1, high);
    if (low & IO_APIC_RTE_LOW_MASKED) == 0 {
        regs.write_reg(reg_id, low);
    }
}

/// Masks `reg_id` if not already masked, drains any in-flight IO-APIC delivery, and clears a
/// set `Remote IRR` bit while the entry's existing vector is still programmed.
///
/// Leaves the hardware RTE masked on return and may temporarily change the hardware trigger mode
/// (to level before direct EOI, or to edge on the fallback path); callers must subsequently write
/// their desired final RTE.
#[inline]
fn clear_remote_irr_locked<R: IoApicRegisters>(regs: &R, reg_id: u8, low: u32) {
    // Fast path: already masked with no in-flight delivery and Remote IRR clear.
    if (low & (IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_RO_MASK)) == IO_APIC_RTE_LOW_MASKED {
        return;
    }
    clear_remote_irr_slow_locked(regs, reg_id, low);
}

#[cold]
#[inline(never)]
fn clear_remote_irr_slow_locked<R: IoApicRegisters>(regs: &R, reg_id: u8, mut low: u32) {
    let write_masked = |val: u32| {
        regs.write_reg(reg_id, (val & !IO_APIC_RTE_LOW_RO_MASK) | IO_APIC_RTE_LOW_MASKED);
        regs.read_reg(reg_id)
    };

    // Mask the RTE first (preserving its current vector and trigger mode) and flush the posted
    // MMIO write with a readback so no new deliveries can start before inspecting status bits.
    if (low & IO_APIC_RTE_LOW_MASKED) == 0 {
        low = write_masked(low);
    }

    // Drain any already-latched delivery so `Remote IRR` reflects its final hardware state.
    for _ in 0..MAX_DELIVERY_STATUS_POLLS {
        if (low & IO_APIC_RTE_LOW_DELIVERY_STATUS) == 0 {
            break;
        }
        core::hint::cold_path();
        libarch::r#yield();
        low = regs.read_reg(reg_id);
    }

    if (low & IO_APIC_RTE_LOW_REMOTE_IRR) == 0 {
        return;
    }

    core::hint::cold_path();
    let old_vector = (low & IO_APIC_RTE_LOW_VECTOR_MASK) as u8;
    let old_del_mode =
        ((low & IO_APIC_RTE_LOW_DELIVERY_MODE_MASK) >> IO_APIC_RTE_LOW_DELIVERY_MODE_SHIFT) as u8;
    // Only Fixed and LowestPri entries use the vector byte and allow level-triggered delivery.
    // Writing `IO_APIC_EOI` only matches entries on this IO-APIC and never signals a Local APIC,
    // so allow any valid IO-APIC vector (`0x10..=0xfe`, including firmware vectors outside the
    // platform range) while letting non-vectored modes and out-of-range vectors take the
    // edge-toggle fallback.
    if regs.supports_eoi()
        && is_vectored_delivery_mode(old_del_mode)
        && is_valid_io_apic_vector(old_vector)
    {
        // Explicit EOI only clears Remote IRR for entries configured as level-triggered.
        if (low & IO_APIC_RTE_LOW_TRIGGER_MODE) == 0 {
            let _ = write_masked(low | IO_APIC_RTE_LOW_TRIGGER_MODE);
        }
        regs.write_eoi(old_vector);
        low = regs.read_reg(reg_id);
        if (low & IO_APIC_RTE_LOW_REMOTE_IRR) == 0 {
            return;
        }
    }

    // Fallback for IO-APIC versions < 0x20 (which lack the EOI register), non-vectored delivery
    // modes, invalid IO-APIC vectors, or controllers where the EOI write did not clear Remote IRR:
    // temporarily set trigger mode to edge while masked and flush with a readback to reset
    // Remote IRR.
    let _ = write_masked(low & !IO_APIC_RTE_LOW_TRIGGER_MODE);
}

fn mask_irq_locked<R: IoApicRegisters>(regs: &R, reg_id: u8, mask: bool) {
    let mut low = regs.read_reg(reg_id) & !IO_APIC_RTE_LOW_RO_MASK;
    if mask {
        if (low & IO_APIC_RTE_LOW_MASKED) != 0 {
            // The UC MMIO read above already flushed any prior posted write and confirmed the RTE
            // is masked in hardware.
            return;
        }
        low |= IO_APIC_RTE_LOW_MASKED;
        regs.write_reg(reg_id, low);
        // Read back to flush the posted MMIO write so masking has taken effect in hardware.
        let _ = regs.read_reg(reg_id);
    } else {
        // If we are unmasking, we had better have been assigned a valid vector.
        let vector = (low & IO_APIC_RTE_LOW_VECTOR_MASK) as u8;
        debug_assert!(is_valid_platform_vector(vector));
        low &= !IO_APIC_RTE_LOW_MASKED;
        regs.write_reg(reg_id, low);
    }
}

#[allow(clippy::too_many_arguments)]
fn configure_irq_locked<R: IoApicRegisters>(
    regs: &R,
    reg_id: u8,
    trig_mode: InterruptTriggerMode,
    polarity: InterruptPolarity,
    del_mode: ApicInterruptDeliveryMode,
    mut mask: bool,
    dst_mode: ApicInterruptDstMode,
    dst: u8,
    vector: u8,
) {
    // If we are configuring an invalid vector, force the IRQ to be masked.
    if is_vectored_delivery_mode(del_mode as u8) && !is_valid_platform_vector(vector) {
        mask = true;
    }

    let low = regs.read_reg(reg_id);
    clear_remote_irr_locked(regs, reg_id, low);

    let mut reg: u64 = 0;
    reg |= io_apic_rte_trigger_mode(trig_mode);
    reg |= io_apic_rte_polarity(polarity);
    reg |= io_apic_rte_delivery_mode(del_mode);
    reg |= io_apic_rte_dst_mode(dst_mode);
    reg |= io_apic_rte_dst(dst);
    reg |= io_apic_rte_vector(vector);
    if mask {
        reg |= IO_APIC_RTE_MASKED;
    }

    write_redirection_entry_regs(regs, reg_id, reg);
}

fn configure_irq_vector_locked<R: IoApicRegisters>(regs: &R, reg_id: u8, vector: u8) {
    let orig_low = regs.read_reg(reg_id);
    let old_vector = (orig_low & IO_APIC_RTE_LOW_VECTOR_MASK) as u8;
    let is_valid_vector = is_valid_platform_vector(vector);

    // Bitwise `|` avoids jump-threading two copies of the cold slow-path call.
    if (old_vector != vector) | !is_valid_vector {
        // Changing or clearing the vector while a level-triggered interrupt is in flight or has
        // Remote IRR set would cause the subsequent LAPIC EOI broadcast for `old_vector` to
        // miss this RTE, wedging Remote IRR at 1. Clear Remote IRR before reprogramming.
        clear_remote_irr_locked(regs, reg_id, orig_low);
    }

    let mut new_low = orig_low & !(IO_APIC_RTE_LOW_VECTOR_MASK | IO_APIC_RTE_LOW_RO_MASK);
    // If we are configuring an invalid vector, automatically mask the IRQ.
    if !is_valid_vector {
        new_low |= IO_APIC_RTE_LOW_MASKED;
    }
    new_low |= vector as u32;
    regs.write_reg(reg_id, new_low);
}

fn resolve_global_irq_no_panic(irq: u32) -> Option<&'static IoApic> {
    for apic in IO_APIC_STATE.io_apics.iter() {
        let start = apic.desc.global_irq_base;
        let end = start + apic.max_redirection_entry as u32;
        if start <= irq && irq <= end {
            return Some(apic);
        }
    }
    None
}

#[cold]
#[inline(never)]
fn panic_unresolved_irq(irq: u32) -> ! {
    // Treat this as fatal, since dealing with an unmapped IRQ is a bug.
    panic!("Could not resolve global IRQ: {}", irq);
}

fn resolve_global_irq(irq: u32) -> &'static IoApic {
    if let Some(io_apic) = resolve_global_irq_no_panic(irq) {
        io_apic
    } else {
        panic_unresolved_irq(irq);
    }
}

/// Masks and flushes all redirection entries `0..=max_redirection_entry`, then clears any
/// in-flight deliveries and Remote IRR left set by firmware and resets each entry to masked-zero.
///
/// The caller must serialize access to `regs` (for example during single-threaded early boot).
/// All unmasked pins are masked and flushed before any `IO_APIC_EOI` write because direct EOI
/// clears Remote IRR on every matching level-triggered entry in the IO-APIC; an unmasked, asserted
/// later pin sharing the same firmware vector could otherwise fire again before being masked.
fn reset_redirection_entries_locked<R: IoApicRegisters>(regs: &R, max_redirection_entry: u8) {
    for j in 0..=max_redirection_entry {
        mask_irq_locked(regs, io_apic_reg_rte(j), true);
    }

    for j in 0..=max_redirection_entry {
        let reg_id = io_apic_reg_rte(j);
        let low = regs.read_reg(reg_id);
        clear_remote_irr_locked(regs, reg_id, low);
        write_redirection_entry_regs(regs, reg_id, IO_APIC_RTE_MASKED);
    }
}

/// Initializes all system IO-APICs and ISA interrupt source overrides from ACPI MADT descriptors.
///
/// # Panics
///
/// Panics if allocating the IO-APIC slice or mapping an IO-APIC MMIO page fails, if any
/// `desc.paddr` is not 4-byte aligned or its `0x44`-byte (`IO_APIC_WINDOW_SIZE`) window crosses
/// a page boundary, or if any override has `isa_irq >= NUM_ISA_IRQS`.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - This function is called at most once during single-threaded early boot before secondary CPUs
///   are brought up and before any other code accesses `IO_APIC_STATE` or the IO-APIC hardware
///   (including `IO_APIC_REGSEL` and `IO_APIC_WIN`).
/// - For each `desc` in `io_apic_descs`, the entire containing physical page
///   `[desc.paddr & !page::MASK, (desc.paddr & !page::MASK) + page::SIZE)` is, and remains for
///   the lifetime of the kernel (without being repurposed or mapped with a conflicting cache
///   policy), an MMIO region appropriate for uncached-device read/write mapping.
/// - Each `desc.paddr` is the base of a real IO-APIC whose `IO_APIC_REGSEL` (`0x00`) and
///   `IO_APIC_WIN` (`0x10`) registers never trap and soundly accept any `u32` write, and whose
///   `IO_APIC_EOI` (`0x40`) register (when `IO_APIC_REG_VER` (`0x01`) reports version >=
///   `IO_APIC_VER_EOI_MIN` (`0x20`)) is implemented, never traps, and soundly accepts any `u32`
///   write with reserved bits 31:8 cleared.
pub unsafe fn apic_io_init(io_apic_descs: &[IoApicDescriptor], overrides: &[IoApicIsaOverride]) {
    let mut box_uninit = Box::<[IoApic]>::try_new_uninit_slice(io_apic_descs.len())
        .expect("Failed to allocate io_apics array");

    // Allocate windows to their control pages
    for (i, desc) in io_apic_descs.iter().enumerate() {
        let paddr = desc.paddr;
        let mut vaddr_page_base: usize = 0;
        let paddr_page_base = paddr & !page::MASK;

        // An IO APIC base must be 4-byte aligned and cannot cross a page boundary.
        assert!(paddr.is_multiple_of(core::mem::align_of::<u32>()));
        assert!(paddr - paddr_page_base <= page::SIZE - IO_APIC_WINDOW_SIZE);

        // Check if a previous IO APIC shared the same page as this one so we can re-use the mapping.
        let mut found_existing = false;
        for j in 0..i {
            // SAFETY: Every prior iteration `0..i` unconditionally initialized `box_uninit[j]`
            // via `MaybeUninit::write`, and `j < i`.
            let prev = unsafe { box_uninit[j].assume_init_ref() };
            if (prev.desc.paddr & !page::MASK) == paddr_page_base {
                // The vaddr stored in `bank` is to the MMIO base, round it back down to the
                // page base.
                vaddr_page_base = prev.bank.base() & !page::MASK;
                found_existing = true;
                break;
            }
        }

        // If we did not find a previous mapping, create one.
        if !found_existing {
            // Make sure that user mode cannot ever gain access to these registers using
            // zx_vmo_alloc_physical and the root resource.
            crate::root_resource_filter::root_resource_filter_add_deny_region(
                paddr_page_base,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO,
            );

            let kernel_aspace = VmAspace::kernel_aspace();

            // SAFETY: By the caller's `# Safety` contract, the containing physical page
            // `[paddr_page_base, paddr_page_base + page::SIZE)` is an IO-APIC MMIO page
            // appropriate for uncached-device read/write mapping (consistent with all other
            // mappings of that page), so creating this mapping is sound.
            vaddr_page_base = unsafe {
                kernel_aspace
                    .alloc_physical(
                        &const { NameArray::from_bytes(b"ioapic") },
                        page::SIZE,
                        None,
                        page::SHIFT as u8,
                        crate::kernel::types::PAddr(paddr_page_base),
                        Commit::No,
                        ArchMmuFlags {
                            cache: CachePolicy::UncachedDevice,
                            read: true,
                            write: true,
                            ..Default::default()
                        },
                    )
                    .expect("Failed to allocate physical memory for ioapic")
            };
        }

        // Offset from the base of the mapped in page to the actual IO APIC base.
        let final_vaddr = vaddr_page_base + (paddr - paddr_page_base);

        // SAFETY: `paddr` is asserted 4-byte aligned and page-contained above, and
        // `vaddr_page_base` is the page-aligned base of the read/write uncached-device page mapped
        // above (or reused from a prior IOAPIC on the same physical page via `IoApicBank::base`'s
        // `# Safety-usable invariant`), which is never unmapped; thus `final_vaddr` is the 4-byte
        // aligned base of this IOAPIC's `IO_APIC_WINDOW_SIZE` MMIO window. By the caller's
        // `# Safety` contract, this runs single-threaded during early boot (no concurrent
        // `IO_APIC_REGSEL`/`IO_APIC_WIN` accesses), accesses to `IO_APIC_REGSEL`/`IO_APIC_WIN`
        // never trap and writing any `u32` to either is sound, and on version >=
        // `IO_APIC_VER_EOI_MIN`, `IO_APIC_EOI` (`0x40`) is implemented, writes never trap, and
        // writing `vector as u32` (bits 31:8 == 0) is sound.
        let (bank, ver) = unsafe { IoApicBank::probe(final_vaddr) };
        let version = io_apic_ver_version(ver);
        let mut max_redirection_entry = io_apic_ver_max_redir_entry(ver);

        ltracef!(
            "Found an IO APIC at phys {:#x}, virt {:#x}: ver {:08x}\n",
            paddr,
            final_vaddr,
            ver
        );

        if max_redirection_entry > (IO_APIC_NUM_REDIRECTIONS - 1) as u8 {
            ltracef!("IO APIC supports more redirections than kernel: {:08x}\n", ver);
            max_redirection_entry = (IO_APIC_NUM_REDIRECTIONS - 1) as u8;
        }

        box_uninit[i].write(IoApic { desc: desc.clone(), version, max_redirection_entry, bank });

        // Cleanout the redirection entries, clearing any Remote IRR left set by firmware.
        reset_redirection_entries_locked(&bank, max_redirection_entry);
    }

    // SAFETY: All elements in `box_uninit` have been initialized.
    let io_apics_slice = unsafe { box_uninit.assume_init() };
    let mut isa_overrides = [const {
        IoApicIsaOverride {
            isa_irq: 0,
            remapped: false,
            tm: InterruptTriggerMode::Edge,
            pol: InterruptPolarity::High,
            global_irq: 0,
        }
    }; NUM_ISA_IRQS];

    // Process ISA IRQ overrides.
    for o in overrides {
        let isa_irq = o.isa_irq as usize;
        assert!(isa_irq < NUM_ISA_IRQS);
        isa_overrides[isa_irq] = o.clone();
        ltracef!("ISA IRQ override for ISA IRQ {}, mapping to {}\n", isa_irq, o.global_irq);
    }

    // SAFETY: By the caller's `# Safety` contract, this function is called at most once during
    // single-threaded early boot before any other code accesses `IO_APIC_STATE`.
    let _ = unsafe {
        Pin::static_ref(&IO_APIC_STATE).init_pin(pin_init::pin_init!(IoApicState {
            io_apics: io_apics_slice,
            isa_overrides: isa_overrides,
            lock <- KMutex::init(),
        }))
    };
}

pub fn apic_io_is_valid_irq(global_irq: u32) -> bool {
    resolve_global_irq_no_panic(global_irq).is_some()
}

pub fn apic_io_mask_irq(global_irq: u32, mask: bool) {
    let io_apic = resolve_global_irq(global_irq);
    let reg_id = irq_reg_id(io_apic, global_irq);
    lock!(let _guard = IO_APIC_STATE.lock_lock());
    mask_irq_locked(io_apic.bank(), reg_id, mask);
}

#[allow(clippy::too_many_arguments)]
pub fn apic_io_configure_irq(
    global_irq: u32,
    trig_mode: InterruptTriggerMode,
    polarity: InterruptPolarity,
    del_mode: ApicInterruptDeliveryMode,
    mask: bool,
    dst_mode: ApicInterruptDstMode,
    dst: u8,
    vector: u8,
) {
    let io_apic = resolve_global_irq(global_irq);
    let reg_id = irq_reg_id(io_apic, global_irq);

    lock!(let _guard = IO_APIC_STATE.lock_lock());
    configure_irq_locked(
        io_apic.bank(),
        reg_id,
        trig_mode,
        polarity,
        del_mode,
        mask,
        dst_mode,
        dst,
        vector,
    );
}

pub fn apic_io_fetch_irq_config(
    global_irq: u32,
) -> Result<(InterruptTriggerMode, InterruptPolarity), Status> {
    let io_apic = resolve_global_irq_no_panic(global_irq).ok_or(Status::INVALID_ARGS)?;

    lock!(let _guard = IO_APIC_STATE.lock_lock());
    let reg = read_redirection_entry(io_apic, global_irq);

    Ok((io_apic_rte_get_trigger_mode(reg), io_apic_rte_get_polarity(reg)))
}

pub fn apic_io_configure_irq_vector(global_irq: u32, vector: u8) {
    let io_apic = resolve_global_irq(global_irq);
    let reg_id = irq_reg_id(io_apic, global_irq);

    lock!(let _guard = IO_APIC_STATE.lock_lock());
    configure_irq_vector_locked(io_apic.bank(), reg_id, vector);
}

pub fn apic_io_fetch_irq_vector(global_irq: u32) -> u8 {
    let io_apic = resolve_global_irq(global_irq);

    lock!(let _guard = IO_APIC_STATE.lock_lock());
    let reg = read_redirection_entry(io_apic, global_irq);
    io_apic_rte_get_vector(reg)
}

/// For ISA configuration, we don't need to specify the trigger mode
/// and polarity since we initialize these to match the ISA bus or
/// any overrides we've been told about.
pub fn apic_io_configure_isa_irq(
    isa_irq: u8,
    del_mode: ApicInterruptDeliveryMode,
    mask: bool,
    dst_mode: ApicInterruptDstMode,
    dst: u8,
    vector: u8,
) {
    assert!(isa_irq < NUM_ISA_IRQS as u8);

    let mut global_irq = isa_irq as u32;
    let mut trig_mode = InterruptTriggerMode::Edge;
    let mut polarity = InterruptPolarity::High;
    if IO_APIC_STATE.isa_overrides[isa_irq as usize].remapped {
        global_irq = IO_APIC_STATE.isa_overrides[isa_irq as usize].global_irq;
        trig_mode = IO_APIC_STATE.isa_overrides[isa_irq as usize].tm;
        polarity = IO_APIC_STATE.isa_overrides[isa_irq as usize].pol;
    }

    apic_io_configure_irq(global_irq, trig_mode, polarity, del_mode, mask, dst_mode, dst, vector);
}

// Convert a legacy ISA IRQ number into a global IRQ number.
pub fn apic_io_isa_to_global(isa_irq: u8) -> u32 {
    // It is a programming bug for this to be invoked with an invalid value.
    assert!(isa_irq < NUM_ISA_IRQS as u8);

    if IO_APIC_STATE.isa_overrides[isa_irq as usize].remapped {
        IO_APIC_STATE.isa_overrides[isa_irq as usize].global_irq
    } else {
        isa_irq as u32
    }
}

/// Returns the [min, max) range representing the (assumed) contiguous range of
/// global system interrupts provided to us by ACPI.
pub fn apic_io_get_gsi_range() -> GsiRange {
    assert!(!IO_APIC_STATE.io_apics.is_empty());

    let mut range = GsiRange { start: u32::MAX, end: 0 };

    // If we could be certain the MADT tables were always in increasing order this
    // could be a constant time operation, but since no such guarantee exists we
    // need to walk the descriptors.
    for apic in IO_APIC_STATE.io_apics.iter() {
        range.start = core::cmp::min(range.start, apic.desc.global_irq_base);
        // max_redirection_entry is the offset of the last entry, not the number of entries.
        range.end = core::cmp::max(
            range.end,
            apic.desc.global_irq_base + apic.max_redirection_entry as u32 + 1,
        );
    }

    range
}

fn apic_io_debug_nolock() {
    let mut w = KernelConsoleWriter;
    for (i, apic) in IO_APIC_STATE.io_apics.iter().enumerate() {
        let _ = writeln!(w, "IO APIC idx {}:", i);
        let _ = writeln!(w, "  id: {:08x}", apic.desc.apic_id);
        let _ = writeln!(w, "  version: {:08x}", apic.version);
        let _ = writeln!(w, "  entries: {:08x}", apic.max_redirection_entry as u32 + 1);

        for j in 0..=apic.max_redirection_entry {
            let global_irq = apic.desc.global_irq_base + j as u32;
            let reg = read_redirection_entry(apic, global_irq);

            let dest_mode_str = if (reg & (1 << 11)) != 0 { "l" } else { "p" };
            let dest = (reg >> 56) as u8;
            let masked_str = if (reg & IO_APIC_RTE_MASKED) != 0 { "masked" } else { "unmasked" };
            let trig_mode_str = io_apic_rte_get_trigger_mode(reg).string();
            let polarity_str = io_apic_rte_get_polarity(reg).string();
            let delivery_mode = ((reg >> 8) & 0x7) as u8;
            let vector = reg as u8;
            let pending_str =
                if ((reg as u32) & IO_APIC_RTE_LOW_DELIVERY_STATUS) != 0 { "pending" } else { "" };
            let rirr_str =
                if ((reg as u32) & IO_APIC_RTE_LOW_REMOTE_IRR) != 0 { "RIRR" } else { "" };

            let _ = writeln!(
                w,
                "    {:4}: dst: {} {:02x}, {}, {}, {}, dm {:x}, vec {:2x}, {} {}",
                global_irq,
                dest_mode_str,
                dest,
                masked_str,
                trig_mode_str,
                polarity_str,
                delivery_mode,
                vector,
                pending_str,
                rirr_str
            );
        }
    }
    let _ = writeln!(w, "ISA Overrides:");
    for o in IO_APIC_STATE.isa_overrides.iter() {
        if o.remapped {
            let _ = writeln!(w, "  isa_irq {} global_irq {}", o.isa_irq, o.global_irq);
        }
    }
}

pub(super) fn apic_io_debug() {
    lock!(IO_APIC_STATE.lock_lock());
    apic_io_debug_nolock();
}

#[cfg(console_enabled)]
unsafe extern "C" fn cmd_ioapic(_argc: c_int, _argv: *const CmdArgs, _flags: u32) -> c_int {
    apic_io_debug();
    zx_status::sys::ZX_OK
}

#[cfg(console_enabled)]
static_command!(
    CMD_IO_DEBUG,
    c"ioapic".as_ptr(),
    c"Print IO APIC descriptor information".as_ptr(),
    cmd_ioapic,
    CMD_AVAIL_NORMAL
);

/// IO-APIC unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "x86_ioapic")]
mod ioapic_tests {
    use super::{
        ApicInterruptDeliveryMode, ApicInterruptDstMode, IO_APIC_RTE_LOW_DELIVERY_MODE_SHIFT,
        IO_APIC_RTE_LOW_DELIVERY_STATUS, IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_REMOTE_IRR,
        IO_APIC_RTE_LOW_RO_MASK, IO_APIC_RTE_LOW_TRIGGER_MODE, IO_APIC_RTE_LOW_VECTOR_MASK,
        IO_APIC_VER_EOI_MIN, InterruptPolarity, InterruptTriggerMode, IoApicRegisters,
        MAX_DELIVERY_STATUS_POLLS, configure_irq_locked, configure_irq_vector_locked,
        io_apic_reg_rte, mask_irq_locked, reset_redirection_entries_locked,
    };
    use core::cell::RefCell;
    use unittest::{expect_eq, expect_false, expect_ge, expect_le, expect_true, subtest};

    const TEST_IRQ_PIN: u8 = 8;
    const TEST_REG_ID: u8 = io_apic_reg_rte(TEST_IRQ_PIN);
    const TEST_VECTOR: u8 = 0x28;
    const ALT_TEST_VECTOR: u8 = 0x30;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum RegOp {
        Read(u8),
        Write(u8, u32),
        Eoi(u8),
    }

    struct FakeState {
        version: u8,
        low: u32,
        high: u32,
        remote_irr: bool,
        delivery_polls_remaining: u32,
        set_remote_irr_on_delivery_done: bool,
        ignore_eoi: bool,
        eoi_writes: [u8; 8],
        eoi_count: usize,
        ops: [Option<RegOp>; 32],
        op_count: usize,
        read_count: usize,
    }

    struct FakeIoApicRegs {
        state: RefCell<FakeState>,
    }

    impl FakeIoApicRegs {
        fn new(version: u8, low: u32, high: u32, remote_irr: bool) -> Self {
            Self {
                state: RefCell::new(FakeState {
                    version,
                    low: low & !IO_APIC_RTE_LOW_RO_MASK,
                    high,
                    remote_irr,
                    delivery_polls_remaining: 0,
                    set_remote_irr_on_delivery_done: false,
                    ignore_eoi: false,
                    eoi_writes: [0; 8],
                    eoi_count: 0,
                    ops: [None; 32],
                    op_count: 0,
                    read_count: 0,
                }),
            }
        }
    }

    impl FakeState {
        fn record(&mut self, op: RegOp) {
            if self.op_count < self.ops.len() {
                self.ops[self.op_count] = Some(op);
                self.op_count += 1;
            }
        }
    }

    impl IoApicRegisters for FakeIoApicRegs {
        fn supports_eoi(&self) -> bool {
            self.state.borrow().version >= IO_APIC_VER_EOI_MIN
        }

        fn read_reg(&self, reg: u8) -> u32 {
            let mut state = self.state.borrow_mut();
            state.read_count += 1;
            state.record(RegOp::Read(reg));
            if reg == TEST_REG_ID {
                let mut val = state.low & !IO_APIC_RTE_LOW_RO_MASK;
                if state.delivery_polls_remaining > 0 {
                    val |= IO_APIC_RTE_LOW_DELIVERY_STATUS;
                    if state.delivery_polls_remaining != u32::MAX {
                        state.delivery_polls_remaining -= 1;
                        if state.delivery_polls_remaining == 0
                            && state.set_remote_irr_on_delivery_done
                        {
                            state.remote_irr = true;
                        }
                    }
                }
                if state.remote_irr {
                    val |= IO_APIC_RTE_LOW_REMOTE_IRR;
                }
                val
            } else {
                state.high
            }
        }

        fn write_reg(&self, reg: u8, val: u32) {
            let mut state = self.state.borrow_mut();
            state.record(RegOp::Write(reg, val));
            if reg == TEST_REG_ID {
                // Hardware RO bits (Delivery Status, Remote IRR) ignore direct RTE writes.
                state.low = val & !IO_APIC_RTE_LOW_RO_MASK;
                if (val & IO_APIC_RTE_LOW_TRIGGER_MODE) == 0 {
                    // Switching to edge-triggered mode resets Remote IRR.
                    state.remote_irr = false;
                }
            } else {
                state.high = val;
            }
        }

        fn write_eoi(&self, vector: u8) {
            let mut state = self.state.borrow_mut();
            state.record(RegOp::Eoi(vector));
            let eoi_idx = state.eoi_count;
            if eoi_idx < state.eoi_writes.len() {
                state.eoi_writes[eoi_idx] = vector;
                state.eoi_count = eoi_idx + 1;
            }
            // Per Intel IO-APIC spec, EOI only clears Remote IRR when trigger mode is Level and
            // the RTE vector matches the EOI vector.
            if !state.ignore_eoi
                && (state.low & IO_APIC_RTE_LOW_TRIGGER_MODE) != 0
                && (state.low & IO_APIC_RTE_LOW_VECTOR_MASK) as u8 == vector
            {
                state.remote_irr = false;
            }
        }
    }

    /// Verify Remote IRR clears via EOI, legacy edge toggle, and EOI fallback.
    #[test]
    fn test_configure_irq_vector_clears_remote_irr_level_modes() {
        let cases = [
            ("eoi_register_v20", IO_APIC_VER_EOI_MIN, false, 1usize),
            ("legacy_edge_toggle_v11", 0x11, false, 0usize),
            ("eoi_ineffective_fallback", IO_APIC_VER_EOI_MIN, true, 1usize),
        ];
        let check = subtest!(|version: u8, ignore_eoi: bool, expected_eoi_count: usize| {
            let initial_low =
                IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
            let fake = FakeIoApicRegs::new(version, initial_low, 0, true);
            fake.state.borrow_mut().ignore_eoi = ignore_eoi;

            configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

            let state = fake.state.borrow();
            expect_false!(state.remote_irr);
            expect_eq!(state.eoi_count, expected_eoi_count);
            if expected_eoi_count > 0 {
                expect_eq!(state.eoi_writes[0], TEST_VECTOR);
            }
            // Preserves Level trigger mode while clearing vector and keeping masked.
            expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
            expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
            expect_eq!(state.low & IO_APIC_RTE_LOW_TRIGGER_MODE, IO_APIC_RTE_LOW_TRIGGER_MODE);
        });
        for (name, version, ignore_eoi, expected_eoi_count) in cases {
            expect_true!(check(version, ignore_eoi, expected_eoi_count), name);
        }
    }

    /// Verify Remote IRR on an Edge-configured RTE switches to Level before writing EOI.
    #[test]
    fn test_configure_irq_vector_clears_remote_irr_on_edge_rte_via_eoi() {
        let initial_low = IO_APIC_RTE_LOW_MASKED | (TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

        let state = fake.state.borrow();
        expect_false!(state.remote_irr);
        expect_eq!(state.eoi_count, 1usize);
        expect_eq!(state.eoi_writes[0], TEST_VECTOR);
        // Must temporarily switch to Level (while masked) and flush before writing EOI.
        expect_true!(
            state.ops[1]
                == Some(RegOp::Write(
                    TEST_REG_ID,
                    initial_low | IO_APIC_RTE_LOW_TRIGGER_MODE | IO_APIC_RTE_LOW_MASKED,
                ))
        );
        expect_true!(state.ops[2] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(state.ops[3] == Some(RegOp::Eoi(TEST_VECTOR)));
        // Final state preserves Edge trigger mode while clearing vector and keeping masked.
        expect_eq!(state.low & IO_APIC_RTE_LOW_TRIGGER_MODE, 0u32);
        expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
        expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
    }

    /// Verify configuring an invalid vector masks an unmasked entry before clearing Remote IRR.
    #[test]
    fn test_configure_irq_vector_masks_unmasked_invalid_vector() {
        // Start UNMASKED with a valid vector and Remote IRR set.
        let initial_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

        let state = fake.state.borrow();
        expect_false!(state.remote_irr);
        expect_eq!(state.eoi_count, 1usize);
        expect_eq!(state.eoi_writes[0], TEST_VECTOR);
        // Must mask the entry when installing invalid vector 0.
        expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
        expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
        // First write must mask while preserving the old vector so EOI still matches.
        expect_true!(
            state.ops[1] == Some(RegOp::Write(TEST_REG_ID, initial_low | IO_APIC_RTE_LOW_MASKED))
        );
    }

    /// Verify switching to another valid vector clears Remote IRR and stays unmasked.
    #[test]
    fn test_configure_irq_vector_switches_to_valid_vector() {
        let initial_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let expected_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (ALT_TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_vector_locked(&fake, TEST_REG_ID, ALT_TEST_VECTOR);

        let state = fake.state.borrow();
        expect_false!(state.remote_irr);
        expect_eq!(state.eoi_count, 1usize);
        expect_eq!(state.eoi_writes[0], TEST_VECTOR);
        expect_eq!(state.low, expected_low);
        // Must mask with the old vector, flush, emit EOI, read back, then unmask the new vector.
        expect_eq!(state.op_count, 6usize);
        expect_true!(state.ops[0] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(
            state.ops[1] == Some(RegOp::Write(TEST_REG_ID, initial_low | IO_APIC_RTE_LOW_MASKED))
        );
        expect_true!(state.ops[2] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(state.ops[3] == Some(RegOp::Eoi(TEST_VECTOR)));
        expect_true!(state.ops[4] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(state.ops[5] == Some(RegOp::Write(TEST_REG_ID, expected_low)));
    }

    /// Verify rewriting the same valid vector skips EOI and leaves Remote IRR untouched.
    #[test]
    fn test_configure_irq_vector_same_valid_vector_skips_eoi() {
        let initial_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_vector_locked(&fake, TEST_REG_ID, TEST_VECTOR);

        let state = fake.state.borrow();
        expect_eq!(state.eoi_count, 0usize);
        expect_true!(state.remote_irr);
        expect_eq!(state.low, initial_low);
        expect_eq!(state.op_count, 2usize);
        expect_true!(state.ops[0] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(state.ops[1] == Some(RegOp::Write(TEST_REG_ID, initial_low)));
    }

    /// Verify rewriting invalid vector 0 to 0 still clears stuck Remote IRR via edge fallback.
    #[test]
    fn test_configure_irq_vector_same_invalid_vector_clears_remote_irr() {
        let initial_low = IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE;
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

        let state = fake.state.borrow();
        expect_false!(state.remote_irr);
        // Must not emit EOI for invalid vector 0; uses masked edge-toggle fallback instead.
        expect_eq!(state.eoi_count, 0usize);
        expect_eq!(state.low, initial_low);
    }

    /// Verify direct EOI covers valid IO-APIC vectors (0x10..=0xfe) and skips out-of-range ones.
    #[test]
    fn test_clear_remote_irr_eoi_vector_range() {
        let cases = [
            ("vector_zero", 0x00u8, 0usize),
            ("vector_0f", 0x0fu8, 0usize),
            ("firmware_low_min_10", 0x10u8, 1usize),
            ("firmware_low_max_1f", 0x1fu8, 1usize),
            ("firmware_high_min_f0", 0xf0u8, 1usize),
            ("firmware_high_max_fe", 0xfeu8, 1usize),
            ("vector_ff", 0xffu8, 0usize),
        ];
        let check = subtest!(|old_vector: u8, expected_eoi_count: usize| {
            let initial_low =
                IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE | (old_vector as u32);
            let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

            configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

            let state = fake.state.borrow();
            expect_false!(state.remote_irr);
            expect_eq!(state.eoi_count, expected_eoi_count);
            if expected_eoi_count > 0 {
                expect_eq!(state.eoi_writes[0], old_vector);
            }
            expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
            expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
        });
        for (name, old_vector, expected_eoi_count) in cases {
            expect_true!(check(old_vector, expected_eoi_count), name);
        }
    }

    /// Verify Delivery Status is drained before checking and clearing Remote IRR.
    #[test]
    fn test_configure_irq_vector_drains_delivery_status_before_eoi() {
        let initial_low =
            IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, false);
        {
            let mut state = fake.state.borrow_mut();
            state.delivery_polls_remaining = 3;
            state.set_remote_irr_on_delivery_done = true;
        }

        configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

        let state = fake.state.borrow();
        expect_eq!(state.delivery_polls_remaining, 0u32);
        expect_false!(state.remote_irr);
        expect_eq!(state.eoi_count, 1usize);
        expect_eq!(state.eoi_writes[0], TEST_VECTOR);
        expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
    }

    /// Verify polling Delivery Status is bounded if hardware leaves it stuck set.
    #[test]
    fn test_configure_irq_vector_bounded_delivery_status_poll() {
        let initial_low =
            IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, false);
        fake.state.borrow_mut().delivery_polls_remaining = u32::MAX;

        configure_irq_vector_locked(&fake, TEST_REG_ID, 0);

        let state = fake.state.borrow();
        expect_ge!(state.read_count, MAX_DELIVERY_STATUS_POLLS);
        expect_le!(state.read_count, MAX_DELIVERY_STATUS_POLLS + 4);
        expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, 0u32);
        expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
    }

    /// Verify configure_irq clears stuck Remote IRR without writing invalid vector 0 to EOI.
    #[test]
    fn test_configure_irq_clears_stuck_remote_irr_with_zero_vector() {
        // Simulates an RTE already having vector 0 with Remote IRR stuck set.
        let initial_low = IO_APIC_RTE_LOW_MASKED | IO_APIC_RTE_LOW_TRIGGER_MODE;
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

        configure_irq_locked(
            &fake,
            TEST_REG_ID,
            InterruptTriggerMode::Level,
            InterruptPolarity::High,
            ApicInterruptDeliveryMode::Fixed,
            true,
            ApicInterruptDstMode::Physical,
            0x03,
            0,
        );

        let state = fake.state.borrow();
        expect_false!(state.remote_irr);
        // Must not write invalid vector 0 to the EOI register; uses Edge toggle fallback instead.
        expect_eq!(state.eoi_count, 0usize);
        expect_eq!(state.low & IO_APIC_RTE_LOW_TRIGGER_MODE, IO_APIC_RTE_LOW_TRIGGER_MODE);
        expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
        expect_eq!(state.high, 0x03u32 << 24);
    }

    /// Verify unmasking an RTE writes the high destination dword before unmasking the low dword.
    #[test]
    fn test_configure_irq_unmask_writes_high_before_unmasking() {
        let initial_low = IO_APIC_RTE_LOW_MASKED | (TEST_VECTOR as u32);
        let stale_high = 0xAAu32 << 24;
        let new_high = 0x05u32 << 24;
        let expected_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (ALT_TEST_VECTOR as u32);
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, stale_high, false);

        configure_irq_locked(
            &fake,
            TEST_REG_ID,
            InterruptTriggerMode::Level,
            InterruptPolarity::High,
            ApicInterruptDeliveryMode::Fixed,
            false,
            ApicInterruptDstMode::Physical,
            0x05,
            ALT_TEST_VECTOR,
        );

        let state = fake.state.borrow();
        // Expected sequence: Read(low), Write(low | MASKED), Write(high), Write(unmasked low).
        expect_eq!(state.op_count, 4usize);
        expect_true!(state.ops[0] == Some(RegOp::Read(TEST_REG_ID)));
        expect_true!(
            state.ops[1] == Some(RegOp::Write(TEST_REG_ID, expected_low | IO_APIC_RTE_LOW_MASKED))
        );
        expect_true!(state.ops[2] == Some(RegOp::Write(TEST_REG_ID + 1, new_high)));
        expect_true!(state.ops[3] == Some(RegOp::Write(TEST_REG_ID, expected_low)));
        expect_eq!(state.high, new_high);
        expect_eq!(state.low, expected_low);
    }

    /// Verify masking flushes posted writes, short-circuits if masked, and preserves high dword.
    #[test]
    fn test_mask_irq_flushes_write_and_preserves_high_dword() {
        let initial_low = IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let initial_high = 0x07u32 << 24;
        let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, initial_high, false);

        mask_irq_locked(&fake, TEST_REG_ID, true);
        {
            let state = fake.state.borrow();
            expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
            expect_eq!(state.high, initial_high);
            // Expected sequence: Read(low), Write(low | MASKED), Read(low) flush.
            expect_eq!(state.op_count, 3usize);
            expect_true!(state.ops[0] == Some(RegOp::Read(TEST_REG_ID)));
            expect_true!(
                state.ops[1]
                    == Some(RegOp::Write(TEST_REG_ID, initial_low | IO_APIC_RTE_LOW_MASKED))
            );
            expect_true!(state.ops[2] == Some(RegOp::Read(TEST_REG_ID)));
        }

        // Masking an already-masked RTE should short-circuit after the flushing read.
        mask_irq_locked(&fake, TEST_REG_ID, true);
        {
            let state = fake.state.borrow();
            expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, IO_APIC_RTE_LOW_MASKED);
            expect_eq!(state.op_count, 4usize);
            expect_true!(state.ops[3] == Some(RegOp::Read(TEST_REG_ID)));
        }

        mask_irq_locked(&fake, TEST_REG_ID, false);
        {
            let state = fake.state.borrow();
            expect_eq!(state.low & IO_APIC_RTE_LOW_MASKED, 0u32);
            expect_eq!(state.low & IO_APIC_RTE_LOW_VECTOR_MASK, TEST_VECTOR as u32);
            expect_eq!(state.high, initial_high);
            expect_eq!(state.op_count, 6usize);
        }
    }

    /// Verify direct EOI is gated on Fixed/LowestPri; non-vectored modes take edge fallback.
    #[test]
    fn test_configure_irq_delivery_mode_gates_direct_eoi() {
        let cases = [
            ("nmi_level", ApicInterruptDeliveryMode::NMI as u32, IO_APIC_RTE_LOW_TRIGGER_MODE, 0),
            ("smi_edge", ApicInterruptDeliveryMode::SMI as u32, 0u32, 0),
            (
                "extint_level",
                ApicInterruptDeliveryMode::ExtInt as u32,
                IO_APIC_RTE_LOW_TRIGGER_MODE,
                0,
            ),
            ("reserved_level", 3u32, IO_APIC_RTE_LOW_TRIGGER_MODE, 0),
            (
                "lowest_pri_level",
                ApicInterruptDeliveryMode::LowestPri as u32,
                IO_APIC_RTE_LOW_TRIGGER_MODE,
                1,
            ),
        ];
        let check = subtest!(|del_mode: u32, trigger_bit: u32, expected_eoi_count: usize| {
            let initial_low = IO_APIC_RTE_LOW_MASKED
                | trigger_bit
                | (del_mode << IO_APIC_RTE_LOW_DELIVERY_MODE_SHIFT)
                | (TEST_VECTOR as u32);
            let fake = FakeIoApicRegs::new(IO_APIC_VER_EOI_MIN, initial_low, 0, true);

            configure_irq_locked(
                &fake,
                TEST_REG_ID,
                InterruptTriggerMode::Edge,
                InterruptPolarity::High,
                ApicInterruptDeliveryMode::Fixed,
                true,
                ApicInterruptDstMode::Physical,
                0,
                0,
            );

            let state = fake.state.borrow();
            expect_false!(state.remote_irr);
            expect_eq!(state.eoi_count, expected_eoi_count);
            if expected_eoi_count == 0 {
                // Must clear via masked Edge toggle + flush without ever writing Level or EOI.
                expect_true!(
                    state.ops[1]
                        == Some(RegOp::Write(
                            TEST_REG_ID,
                            initial_low & !IO_APIC_RTE_LOW_TRIGGER_MODE,
                        ))
                );
                expect_true!(state.ops[2] == Some(RegOp::Read(TEST_REG_ID)));
            } else {
                expect_eq!(state.eoi_writes[0], TEST_VECTOR);
            }
            expect_eq!(state.low, IO_APIC_RTE_LOW_MASKED);
        });
        for (name, del_mode, trigger_bit, expected_eoi_count) in cases {
            expect_true!(check(del_mode, trigger_bit, expected_eoi_count), name);
        }
    }

    #[derive(Clone, Copy)]
    struct FakePin {
        low: u32,
        high: u32,
        remote_irr: bool,
        mask_flushed: bool,
        write_count: usize,
    }

    impl FakePin {
        const fn new(low: u32, high: u32, remote_irr: bool) -> Self {
            Self {
                low: low & !IO_APIC_RTE_LOW_RO_MASK,
                high,
                remote_irr,
                mask_flushed: (low & IO_APIC_RTE_LOW_MASKED) != 0,
                write_count: 0,
            }
        }
    }

    struct FakeMultiPinState<const N: usize> {
        pins: [FakePin; N],
        eoi_writes: [u8; N],
        eoi_count: usize,
        eoi_saw_unmasked_or_unflushed: bool,
        unexpected_reg: bool,
    }

    struct FakeMultiPinRegs<const N: usize> {
        state: RefCell<FakeMultiPinState<N>>,
    }

    impl<const N: usize> IoApicRegisters for FakeMultiPinRegs<N> {
        fn supports_eoi(&self) -> bool {
            true
        }

        fn read_reg(&self, reg: u8) -> u32 {
            let mut state = self.state.borrow_mut();
            let Some(rel) = reg.checked_sub(io_apic_reg_rte(0)) else {
                state.unexpected_reg = true;
                return 0;
            };
            let idx = (rel / 2) as usize;
            let Some(pin) = state.pins.get_mut(idx) else {
                state.unexpected_reg = true;
                return 0;
            };
            if rel % 2 != 0 {
                return pin.high;
            }
            if (pin.low & IO_APIC_RTE_LOW_MASKED) != 0 {
                pin.mask_flushed = true;
            }
            let mut val = pin.low;
            if pin.remote_irr {
                val |= IO_APIC_RTE_LOW_REMOTE_IRR;
            }
            val
        }

        fn write_reg(&self, reg: u8, val: u32) {
            let mut state = self.state.borrow_mut();
            let Some(rel) = reg.checked_sub(io_apic_reg_rte(0)) else {
                state.unexpected_reg = true;
                return;
            };
            let idx = (rel / 2) as usize;
            let Some(pin) = state.pins.get_mut(idx) else {
                state.unexpected_reg = true;
                return;
            };
            if rel % 2 != 0 {
                pin.high = val;
                return;
            }
            let was_masked = (pin.low & IO_APIC_RTE_LOW_MASKED) != 0;
            let now_masked = (val & IO_APIC_RTE_LOW_MASKED) != 0;
            if !now_masked || !was_masked {
                pin.mask_flushed = false;
            }
            pin.low = val & !IO_APIC_RTE_LOW_RO_MASK;
            if (val & IO_APIC_RTE_LOW_TRIGGER_MODE) == 0 {
                pin.remote_irr = false;
            }
            pin.write_count += 1;
        }

        fn write_eoi(&self, vector: u8) {
            let mut state = self.state.borrow_mut();
            let eoi_idx = state.eoi_count;
            if eoi_idx < N {
                state.eoi_writes[eoi_idx] = vector;
                state.eoi_count = eoi_idx + 1;
            }
            let mut unmasked_or_unflushed = false;
            for pin in &mut state.pins {
                if (pin.low & IO_APIC_RTE_LOW_MASKED) == 0 || !pin.mask_flushed {
                    unmasked_or_unflushed = true;
                }
                if (pin.low & IO_APIC_RTE_LOW_TRIGGER_MODE) != 0
                    && (pin.low & IO_APIC_RTE_LOW_VECTOR_MASK) as u8 == vector
                {
                    pin.remote_irr = false;
                }
            }
            state.eoi_saw_unmasked_or_unflushed |= unmasked_or_unflushed;
        }
    }

    /// Verify init reset masks and flushes every pin before issuing any EOI across shared vectors.
    #[test]
    fn test_reset_redirection_entries_masks_and_flushes_all_before_eoi() {
        let level_vec = IO_APIC_RTE_LOW_TRIGGER_MODE | (TEST_VECTOR as u32);
        let level_alt = IO_APIC_RTE_LOW_TRIGGER_MODE | (ALT_TEST_VECTOR as u32);
        let fake = FakeMultiPinRegs {
            state: RefCell::new(FakeMultiPinState {
                pins: [
                    FakePin::new(level_vec, 0x11 << 24, true),
                    FakePin::new(IO_APIC_RTE_LOW_MASKED, 0, false),
                    FakePin::new(level_vec, 0x22 << 24, true),
                    FakePin::new(level_alt, 0x33 << 24, true),
                ],
                eoi_writes: [0; 4],
                eoi_count: 0,
                eoi_saw_unmasked_or_unflushed: false,
                unexpected_reg: false,
            }),
        };

        reset_redirection_entries_locked(&fake, 3);

        let state = fake.state.borrow();
        expect_false!(state.unexpected_reg);
        expect_false!(state.eoi_saw_unmasked_or_unflushed);
        // Pin 0's EOI clears pin 2's shared-vector Remote IRR (after pin 2 is masked and flushed).
        expect_eq!(state.eoi_count, 2usize);
        expect_eq!(state.eoi_writes[0], TEST_VECTOR);
        expect_eq!(state.eoi_writes[1], ALT_TEST_VECTOR);
        for pin in &state.pins {
            expect_eq!(pin.low, IO_APIC_RTE_LOW_MASKED);
            expect_eq!(pin.high, 0u32);
            expect_false!(pin.remote_irr);
        }
        // Already-masked pin 1 skips the pass-1 mask write; unmasked pins get mask + reset.
        expect_eq!(state.pins[0].write_count, 2usize);
        expect_eq!(state.pins[1].write_count, 1usize);
        expect_eq!(state.pins[2].write_count, 2usize);
        expect_eq!(state.pins[3].write_count, 2usize);
    }
}
