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
use crate::vm::arch_vm_aspace::{
    ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_UNCACHED_DEVICE,
};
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

// Technically this can be larger, but the spec as of the 100-Series doesn't
// guarantee where the additional redirections will be.
const IO_APIC_NUM_REDIRECTIONS: usize = 120;
zr::static_assert!(
    IO_APIC_NUM_REDIRECTIONS > 0 && 0x10 + 2 * (IO_APIC_NUM_REDIRECTIONS - 1) < u8::MAX as usize
);

const IO_APIC_RTE_MASKED: u64 = 1 << 16;
const IO_APIC_RTE_MASK: u64 = 0xff;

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
/// - `self.0` covers a 4-byte aligned IOAPIC MMIO window of `IO_APIC_WINDOW_SIZE` bytes mapped
///   with read/write uncached-device permissions that is never unmapped.
/// - Accesses to `IO_APIC_REGSEL` (`0x00`) and `IO_APIC_WIN` (`0x10`) never trap and writing any
///   `u32` value to them is sound.
#[derive(Clone, Copy, Debug)]
struct IoApicBank(regio::MmioBank<u32>);

impl IoApicBank {
    /// Creates a bank over an IOAPIC MMIO window at `vaddr`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `[vaddr, vaddr + IO_APIC_WINDOW_SIZE)` is a 4-byte aligned IOAPIC MMIO window mapped
    ///   with read/write uncached-device permissions that is never unmapped.
    /// - Accesses to `IO_APIC_REGSEL` (`0x00`) and `IO_APIC_WIN` (`0x10`) never trap and writing
    ///   any `u32` value to either is sound.
    unsafe fn new(vaddr: usize) -> Self {
        // SAFETY: The caller guarantees that `[vaddr, vaddr + IO_APIC_WINDOW_SIZE)` is permanently
        // mapped MMIO (satisfying `MmioBank::new`).
        Self(unsafe { regio::MmioBank::new(vaddr, IO_APIC_WINDOW_SIZE) })
    }

    /// Returns the base virtual address of this IOAPIC's MMIO window.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns the `vaddr` passed to [`IoApicBank::new`], which lies within the permanently mapped
    /// read/write uncached-device MMIO page established by [`IoApicBank`]'s safety invariant.
    fn base(&self) -> usize {
        self.0.base()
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

trait IoApicRegisters {
    fn read_reg(&self, reg: u8) -> u32;
    fn write_reg(&self, reg: u8, val: u32);
}

impl IoApicRegisters for IoApicBank {
    fn read_reg(&self, reg: u8) -> u32 {
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_REGSEL` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.0.at(IO_APIC_REGSEL) }.write(reg as u32);
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_WIN` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.0.at(IO_APIC_WIN) }.read()
    }

    fn write_reg(&self, reg: u8, val: u32) {
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_REGSEL` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.0.at(IO_APIC_REGSEL) }.write(reg as u32);
        // SAFETY: By the safety invariant of `IoApicBank`, `IO_APIC_WIN` lies within the
        // permanently mapped read/write `IO_APIC_WINDOW_SIZE` MMIO window, accesses never trap,
        // and writing any `u32` value is sound (satisfying `MmioBank::at`).
        unsafe { self.0.at(IO_APIC_WIN) }.write(val);
    }
}

fn irq_reg_id(io_apic: &IoApic, global_irq: u32) -> u8 {
    assert!(global_irq >= io_apic.desc.global_irq_base);
    let offset = global_irq - io_apic.desc.global_irq_base;
    assert!(offset <= io_apic.max_redirection_entry as u32);
    io_apic_reg_rte(offset as u8)
}

fn read_redirection_entry_regs<R: IoApicRegisters>(regs: &R, reg_id: u8) -> u64 {
    let mut result: u64 = 0;
    result |= regs.read_reg(reg_id) as u64;
    result |= (regs.read_reg(reg_id + 1) as u64) << 32;
    result
}

fn read_redirection_entry(io_apic: &IoApic, global_irq: u32) -> u64 {
    let reg_id = irq_reg_id(io_apic, global_irq);
    read_redirection_entry_regs(io_apic.bank(), reg_id)
}

fn write_redirection_entry_regs<R: IoApicRegisters>(regs: &R, reg_id: u8, value: u64) {
    regs.write_reg(reg_id, value as u32);
    regs.write_reg(reg_id + 1, (value >> 32) as u32);
}

fn mask_irq_locked<R: IoApicRegisters>(regs: &R, reg_id: u8, mask: bool) {
    let mut reg = read_redirection_entry_regs(regs, reg_id);
    if mask {
        reg |= IO_APIC_RTE_MASKED;
    } else {
        // If we are unmasking, we had better have been assigned a valid vector.
        debug_assert!(is_valid_platform_vector(io_apic_rte_get_vector(reg)));
        reg &= !IO_APIC_RTE_MASKED;
    }
    write_redirection_entry_regs(regs, reg_id, reg);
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
    let mut reg = read_redirection_entry_regs(regs, reg_id);

    // If we are configuring an invalid vector, automatically mask the IRQ.
    if !is_valid_platform_vector(io_apic_rte_get_vector(reg)) {
        reg |= IO_APIC_RTE_MASKED;
    }

    reg &= !IO_APIC_RTE_MASK;
    reg |= io_apic_rte_vector(vector);
    write_redirection_entry_regs(regs, reg_id, reg);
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

/// Resets redirection entries `0..=max_redirection_entry` to masked-zero.
///
/// The caller must serialize access to `regs` (for example during single-threaded early boot).
fn reset_redirection_entries_locked<R: IoApicRegisters>(regs: &R, max_redirection_entry: u8) {
    for j in 0..=max_redirection_entry {
        write_redirection_entry_regs(regs, io_apic_reg_rte(j), IO_APIC_RTE_MASKED);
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
///   `IO_APIC_WIN` (`0x10`) registers never trap and soundly accept any `u32` write.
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
                        ARCH_MMU_FLAG_PERM_READ
                            | ARCH_MMU_FLAG_PERM_WRITE
                            | ARCH_MMU_FLAG_UNCACHED_DEVICE,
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
        // `# Safety` contract, accesses to `IO_APIC_REGSEL`/`IO_APIC_WIN` never trap and writing
        // any `u32` to either is sound.
        let bank = unsafe { IoApicBank::new(final_vaddr) };
        let ver = bank.read_reg(IO_APIC_REG_VER);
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

        // Cleanout the redirection entries.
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
            let pending_str = if (reg & (1 << 12)) != 0 { "pending" } else { "" };
            let rirr_str = if (reg & (1 << 14)) != 0 { "RIRR" } else { "" };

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
