// Copyright 2017 The Fuchsia Authors
// Copyright (c) 2017, Google Inc. All rights reserved.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Driver for the ARM Generic Interrupt Controller, version 3 (and 4).

mod regs;

use crate::arch_rs::arm64::hypervisor::gic::gicv3::gicv3_hw_interface_register;
use crate::arch_rs::arm64::{
    cpu_num_to_mpidr, device_memory_barrier, isb, thread_memory_barrier, wfi,
};
use crate::arch_rs::cache::arch_clean_cache_range;
use crate::arch_rs::{
    Iframe, InterruptDisableGuard, curr_cpu_num, disable_ints, ints_disabled, max_num_cpus,
};
use crate::dev_interrupt::{INTERRUPT_VALID_KERNEL, MAX_INTERRUPTS, MAX_MSI_IRQS};
use crate::gic_common::{ARM_GIC_SGI_FLAG_NS, GICV3, GICV4, register_sgi_handler};
use crate::kernel::mp::{
    MpIpi, SMP_MAX_CPUS, mbx_generic_irq, mbx_interrupt_irq, mbx_reschedule_irq,
};
use crate::kernel::types::{BOOT_CPU_ID, PAddr, cpu_mask_t, cpu_num_t, cpu_num_to_mask};
use crate::ksync_kernel::TrackedMutex;
use crate::pdev_interrupt::{
    InterruptControllerOps, InterruptHandler, InterruptPolarity, InterruptTriggerMode,
    InterruptVector, MsiBlock, pdev_invoke_int_if_present, register_interrupt_controller,
};
use crate::root_resource_filter::RootResourceFilter;
use crate::vm::arch_vm_aspace::{
    ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_UNCACHED_DEVICE, ArchMmuFlags,
};
use crate::vm::page::VmPageDoublyLinkedList;
use crate::vm::physmap::paddr_to_physmap;
use crate::vm::pmm;
use crate::vm::vm_aspace::{Commit, VmAspace};
use core::ffi::c_void;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use debug::{dprintf, ltrace_entry, ltracef, ltracef_level};
use fbl::NameArray;
use kprint::{kprint, kprintln};
use ksync::{KCell, LockToken, source_tag};
use lazy_init::LazyInit;
use libarch::arm64::MultiprocessorAffinityRegister;
use page;
use pin_init::stack_pin_init;
use pow2_range_allocator::Pow2RangeAllocator;
use regio::{MmioBank, Offset, Readable, Ro, RwSafe, RwUnsafe};
#[cfg(ktest)]
use unittest as _;
use zbi::DcfgArmGicV3Driver;
use zx_status::Status;
use zx_types::ZX_MAX_NAME_LEN;

const LOCAL_TRACE: u32 = 0;

// Layout assertions matching `zbi_dcfg_arm_gic_v3_driver_t` in `abi_type_validator.cc`.
zr::static_assert!(core::mem::size_of::<DcfgArmGicV3Driver>() == 48);
zr::static_assert!(core::mem::align_of::<DcfgArmGicV3Driver>() == 8);

/// Mask of all the affinity fields of an MPIDR value.
///
/// Mirrors `ARM64_MPIDR_MASK` from `zircon/kernel/arch/arm64/include/arch/arm64/mp.h`.
const ARM64_MPIDR_MASK: u64 = MultiprocessorAffinityRegister::AFF3_MASK
    | MultiprocessorAffinityRegister::AFF2_MASK
    | MultiprocessorAffinityRegister::AFF1_MASK
    | MultiprocessorAffinityRegister::AFF0_MASK;

// Base, stride, and configuration of the mapped apertures. Written once during single-threaded
// early/post-VM boot before secondary CPUs start and never mutated afterward, so `Relaxed` loads
// after boot are sufficient.
static GICD_BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
static GICR_BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
static GITS_BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
static GICR_STRIDE: AtomicU64 = AtomicU64::new(0);
static GICR_COUNT: AtomicU64 = AtomicU64::new(0);

/// Upper bound on redistributor frames walked when searching for `GICR_TYPER.Last`, guarding
/// against malformed hardware or emulators that never set `Last`.
const MAX_GICR_FRAMES: u64 = 1024;

static GICD_OFFSET: AtomicU64 = AtomicU64::new(0);
static GICR_OFFSET: AtomicU64 = AtomicU64::new(0);
static GIC_MMIO_PHYS: AtomicU64 = AtomicU64::new(0);
static IPI_BASE: AtomicU32 = AtomicU32::new(0);
static GIC_MAX_INT: AtomicU32 = AtomicU32::new(0);
static MBIS_SUPPORTED: AtomicBool = AtomicBool::new(false);

/// Default unmasked interrupt priority for SGIs, PPIs, SPIs, and LPIs.
///
/// In Non-secure state with `GICD_CTLR.DS == 0`, writing `0xa0` stores `(0xa0 >> 1) | 0x80 = 0xd0`,
/// which uses only mandatory bits `[7:4]`, reads back as `0xa0` across all architectural priority
/// widths (5-8 Secure / 4-7 NS bits, `IHI 0069H` §4.8.7), and is strictly higher priority than
/// `ICC_PMR_EL1 = 0xff` (§4.8.6).
const DEFAULT_IRQ_PRIORITY: u8 = 0xa0;

/// Four copies of [`DEFAULT_IRQ_PRIORITY`] packed for 32-bit `*_IPRIORITYR` writes.
const DEFAULT_IRQ_PRIORITY_WORD: u32 = u32::from_le_bytes([DEFAULT_IRQ_PRIORITY; 4]);

const LPI_BASE: u32 = 8192;
const MAX_LPIS: u32 = 256;
const MAX_ITS_PCI_SLOTS: u32 = 32;
const ITS_TABLE_SIZE: usize = 0x10000; // 64 KiB
const ITS_TABLE_PAGES: usize = ITS_TABLE_SIZE / page::SIZE;
const ITS_TABLE_ALIGN_LOG2: u8 = 16; // 64 KiB alignment

const LPI_PROP_DEFAULT_PRIO: u8 = DEFAULT_IRQ_PRIORITY;
const LPI_PROP_GROUP1: u8 = 1 << 1;
const LPI_PROP_ENABLED: u8 = 1 << 0;

const GITS_CMD_SYNC: u64 = 0x05;
const GITS_CMD_MAPD: u64 = 0x08;
const GITS_CMD_MAPC: u64 = 0x09;
const GITS_CMD_MAPTI: u64 = 0x0a;
const GITS_CMD_INV: u64 = 0x0c;

static GITS_PHYS: AtomicU64 = AtomicU64::new(0);
static ITS_ENABLED: AtomicBool = AtomicBool::new(false);
static LPI_PROP_PA: AtomicUsize = AtomicUsize::new(0);
static LPI_PROP_VA: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static LPI_PEND_PA: [AtomicUsize; SMP_MAX_CPUS] = [const { AtomicUsize::new(0) }; SMP_MAX_CPUS];
static ITS_CMDQ_VA: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static ITS_CPU0_RDBASE: AtomicU64 = AtomicU64::new(0);

/// Each CPU's SGI/PPI enable state (GICR_ISENABLER0), saved by `suspend_cpu` and `shutdown_cpu`
/// and restored by `resume_cpu`.
static SAVED_SGI_PPI_ENABLES: [AtomicU32; SMP_MAX_CPUS] =
    [const { AtomicU32::new(0) }; SMP_MAX_CPUS];

crate::ksync_kernel::declare_singleton_monitored_spinlock!(
    /// Serializes the ITS command queue and LPI configuration table updates.
    GicItsLock
);

/// The ITS command queue write offset and per-LPI mapped flags, guarded by `GicItsLock`.
/// `gic_init_its` takes the lock around each command it issues.
struct ItsState {
    cmdq_cwriter: u64,
    lpi_mapped: [bool; MAX_LPIS as usize],
}

static ITS_STATE: KCell<ItsState, GicItsLock> =
    KCell::new(ItsState { cmdq_cwriter: 0, lpi_mapped: [false; MAX_LPIS as usize] });

crate::ksync_kernel::declare_singleton_spinlock!(
    /// Guards `LPI_HANDLERS`. The IRQ path holds it across the handler call, so replacing a
    /// handler waits for any call of it in flight, as the pdev table does.
    ///
    /// Lock order: `GicLpiHandlerLock` before anything a handler takes (its dispatcher, the
    /// `MsiAllocation`, and `GicItsLock` through `msi_mask_unmask`). It is never taken with
    /// `GicItsLock` held.
    ///
    /// A handler must never call `msi_register_handler` or `msi_free_block`, directly or
    /// indirectly: it would spin on this lock forever.
    GicLpiHandlerLock
);

/// The handler for each LPI, indexed from `LPI_BASE`.
static LPI_HANDLERS: KCell<[InterruptHandler; MAX_LPIS as usize], GicLpiHandlerLock> =
    KCell::new([InterruptHandler::DEFAULT; MAX_LPIS as usize]);

/// The LPI range allocator. Constructed in `arm_gicv3_init_early`; `gic_init_its` sizes it
/// with `init`.
static LPI_ALLOC: LazyInit<Pow2RangeAllocator<TrackedMutex>> = LazyInit::uninit();

/// Explicit vector reservation bitmask for non-kernel SGIs (INTIDs 8-15).
///
/// Userspace interrupt allocation via `zx_interrupt_create` is strictly restricted to vectors set
/// in this bitmask. Currently, only SGI 13 (allocated for hardware doorbells) is permitted.
const GIC_RESERVED_SGIS: u32 = 1 << 13;

/// Returns the bitmask of SGIs (within bits 0..16) reserved for kernel IPIs for a given
/// `ipi_base` (`MpIpi::Generic..=MpIpi::Halt` at `ipi_base`), plus the architectural lower half
/// `0..8`.
const fn kernel_ipi_sgi_mask_for(ipi_base: u32) -> u32 {
    let dynamic_ipis = match 0xfu32.checked_shl(ipi_base) {
        Some(v) => v & 0xffff,
        None => 0,
    };
    0xff | dynamic_ipis
}

/// Returns the bitmask of non-kernel SGIs eligible for userspace reservation for a given
/// `ipi_base`, excluding any kernel IPI vectors.
const fn reserved_user_sgis_for(ipi_base: u32) -> u32 {
    GIC_RESERVED_SGIS & !kernel_ipi_sgi_mask_for(ipi_base)
}

fn kernel_ipi_sgi_mask() -> u32 {
    kernel_ipi_sgi_mask_for(IPI_BASE.load(Ordering::Relaxed))
}

fn reserved_user_sgis() -> u32 {
    reserved_user_sgis_for(IPI_BASE.load(Ordering::Relaxed))
}

/// Computes the exclusive upper bound on valid INTIDs (`32..=1020`) from `GICD_TYPER`.
///
/// Per Arm GICv3 (`IHI 0069H` §2.2.1, §12.8 Table 12-25, and §12.9.38), `ITLinesNumber` (`[4:0]`)
/// encodes up to `32 * (N + 1)` INTIDs, but `1020..=1023` are special INTIDs whose
/// `GICD_IPRIORITYR[255]` (`0x07fc`) and `GICD_IROUTER[1020..=1023]` (`0x7fe0..=0x7ff8`) offsets
/// are RESERVED.
const fn gic_max_int_from_typer(typer: u32) -> u32 {
    let max_int = ((typer & 0x1f) + 1) * 32;
    if max_int < regs::MAX_SPI_INT { max_int } else { regs::MAX_SPI_INT }
}

/// Formats a CPU MPIDR value for `GICD_IROUTER<n>` in specific-PE mode (`IRM == 0`).
///
/// Defensively masks to `ARM64_MPIDR_MASK` (`Aff3..Aff0`) so non-affinity `MPIDR_EL1` bits -
/// `RES1` (bit 31, aliasing `GICD_IROUTER.Interrupt_Routing_Mode`), `U` (bit 30), and `MT`
/// (bit 24) - and `RES0` bits `[63:40]` / `[30:24]` are always zero (`IHI 0069H` §12.9.22).
const fn spi_irouter_value(mpidr: u64) -> u64 {
    mpidr & ARM64_MPIDR_MASK
}

/// Decodes the trigger mode for `vector` from a 32-bit `GICD_ICFGR<n>` or `GICR_ICFGR1` word.
///
/// Per Arm GICv3 (`IHI 0069H` §12.9.10 and §12.11.13), each register holds 16 two-bit fields
/// where bit `[2 * (vector % 16) + 1]` is `1` for edge-triggered and `0` for level-sensitive.
const fn gic_icfgr_trigger_mode(icfgr: u32, vector: u32) -> InterruptTriggerMode {
    let mask = 0x2u32 << ((vector % 16) * 2);
    if (icfgr & mask) != 0 { InterruptTriggerMode::Edge } else { InterruptTriggerMode::Level }
}

/// Computes the `GICD_CTLR` value to disable all group enables (and `E1NWF`/`nASSGIreq`) while
/// preserving `ARE_NS`/`ARE` and `DS`. Clearing `ARE_NS`/`ARE` from 1 to 0 is `UNPREDICTABLE`
/// (`IHI 0069H` §2.3.3 and §12.9.4).
const fn gicd_ctlr_disable_value(current: u32) -> u32 {
    current & (regs::GICD_CTLR_ARE_NS | regs::GICD_CTLR_DS)
}

/// Computes the `GICD_CTLR` value to enable affinity routing (`ARE_NS`/`ARE`) alone with all group
/// enables still cleared, preserving `DS` (`IHI 0069H` §2.3.3 and §12.9.4).
const fn gicd_ctlr_are_value(current: u32) -> u32 {
    gicd_ctlr_disable_value(current) | regs::GICD_CTLR_ARE_NS
}

/// Computes the `GICD_CTLR` value to enable affinity-routed Group 1 interrupts (`EnableGrp1A` /
/// `EnableGrp1`) once `ARE_NS`/`ARE` is already 1, without setting bit 0 (`RES0` when
/// `ARE_NS == 1` in Non-secure `DS == 0`, or `EnableGrp0` in `DS == 1`; `IHI 0069H` §12.9.4).
const fn gicd_ctlr_enable_g1a_value(current: u32) -> u32 {
    gicd_ctlr_are_value(current) | regs::GICD_CTLR_ENABLE_G1A
}

/// Returns whether `GICD_TYPER.MBIS` indicates support for message-based SPIs (`GICD_SETSPI_NSR`).
const fn gicd_typer_has_mbis(typer: u32) -> bool {
    (typer & regs::GICD_TYPER_MBIS) != 0
}

/// Computes the physical address of `GICD_SETSPI_NSR` (`+0x0040` from the Distributor base) when
/// `mbis_supported` is true and the base MMIO address is non-zero and does not overflow.
const fn gicd_setspi_nsr_paddr(
    mbis_supported: bool,
    gic_mmio_phys: u64,
    gicd_offset: u64,
) -> Option<PAddr> {
    if !mbis_supported || gic_mmio_phys == 0 {
        return None;
    }
    let Some(gicd_phys) = gic_mmio_phys.checked_add(gicd_offset) else {
        return None;
    };
    let Some(addr) = gicd_phys.checked_add(regs::GICD_SETSPI_NSR_OFFSET) else {
        return None;
    };
    const { assert!(usize::BITS >= u64::BITS) };
    Some(PAddr(addr as usize))
}

// ============================================================================
// Non-Kernel SGI (Software Generated Interrupt) & Doorbell Mechanics
// ============================================================================
//
// In ARM GICv3 architecture, INTIDs 0-15 are banked per-CPU Software Generated
// Interrupts (SGIs). Zircon partitions these vectors into two domains:
//
// 1. Kernel IPIs (INTIDs 0-7):
//    Reserved exclusively for kernel inter-processor interrupts (Generic,
//    Reschedule, Interrupt, Halt). These vectors can only be registered during
//    early kernel initialization (via `arm_gicv3_init_post_vm` with
//    `INTERRUPT_VALID_KERNEL`) and are strictly prohibited from userspace
//    allocation.
//
// 2. Platform / Hardware Reserved SGIs (INTIDs 8-15):
//    Available for secure-world / platform hardware doorbells. To prevent
//    unauthorized drivers from allocating arbitrary SGIs, Zircon requires
//    explicit vector reservation via `GIC_RESERVED_SGIS`. Only vectors
//    explicitly present in `GIC_RESERVED_SGIS` (specifically SGI 13 for
//    hardware doorbells) are permitted for userspace interrupt creation via
//    `zx_interrupt_create`. All other SGIs (8-12, 14-15) are strictly rejected
//    with `Status::INVALID_ARGS`.
//
// ----------------------------------------------------------------------------
// CPU Delivery & Multi-Core Redistribution Mechanics
// ----------------------------------------------------------------------------
//
// Secure EL1 payloads use non-secure SGIs to signal hardware doorbells to the
// non-secure operating system (Zircon). The hardware delivery path operates
// as follows:
//
// a) Synchronous SMC Execution Context:
//    Secure payloads execute when invoked via a Secure Monitor Call (SMC)
//    instruction or secure interrupt. SMCs issued by non-secure driver threads
//    execute synchronously on the physical core running the calling thread. The
//    CPU takes an exception into EL3 (Secure Monitor), which context-switches
//    directly to Secure EL1 on that identical core.
//
// b) Local Core Targeting via ICC_ASGI1R_EL1:
//    When the secure world completes an operation and needs to notify the host,
//    it formats an SGI descriptor targeting the calling core and writes to
//    `ICC_ASGI1R_EL1` (Alias Software Generated Interrupt Group 1 Register).
//    In ARM GICv3, `ICC_ASGI1R_EL1` allows Secure EL1 to generate a Non-Secure
//    Group 1 interrupt targeted to a specific PE interface.
//
// c) Multi-Core Redistributor Enablement (GICR_ISENABLER0):
//    Because non-secure driver threads in Zircon may be scheduled across any
//    online CPU core, the SMC may originate from any core. In GICv3, SGIs are
//    banked per-core in each CPU's Redistributor (GICR). Therefore, when a
//    driver unmasks an SGI via `zx_interrupt_create()`, `gic_set_enable()`
//    unmasks the SGI in `GICR_ISENABLER0(cpu)` across ALL currently active,
//    awake cores (`SgiState::active_cpus`) under `GicSgiLock` and synchronizes
//    via `GICR_CTLR_RWP`.
//
// d) Secondary Core Boot & Resume Synchronization:
//    `SgiState::enabled_sgis` records all enabled non-kernel SGIs. When CPUs
//    boot, come online via PSCI, or resume from idle suspend, `init_percpu()`
//    reads `enabled_sgis` under `GicSgiLock`, unmasks those SGIs in its local
//    `GICR_ISENABLER0(cpu)` waiting for RWP, and marks the CPU active in
//    `active_cpus`.
//
// e) Core Offlining & Suspend Safety:
//    Before a CPU's redistributor is put to sleep in `shutdown_cpu()` or
//    `suspend_cpu()`, the CPU removes itself from `SgiState::active_cpus` under
//    `GicSgiLock` so concurrent `gic_set_enable()` or `configure()` calls on
//    other CPUs never touch a sleeping redistributor.
// ============================================================================

crate::ksync_kernel::declare_singleton_spinlock!(
    /// Serializes cross-CPU non-kernel SGI enable/configuration updates against per-CPU
    /// redistributor online, offline, and suspend/resume transitions.
    GicSgiLock
);

crate::ksync_kernel::declare_singleton_spinlock!(
    /// Serializes read-modify-write updates to `GICD_ICFGR<n>` in `Gicv3::configure`, where
    /// 16 SPIs share each 32-bit register.
    GicIcfgrLock
);

/// Cross-CPU state for reserved non-kernel SGIs (INTIDs 8-15), guarded by `GicSgiLock`.
struct SgiState {
    /// Bitmask of non-kernel SGIs (bits 8..15) currently enabled by platform/userspace drivers.
    enabled_sgis: u32,
    /// Bitmask of CPUs whose redistributors are currently awake and initialized.
    active_cpus: cpu_mask_t,
}

static SGI_STATE: KCell<SgiState, GicSgiLock> =
    KCell::new(SgiState { enabled_sgis: 0, active_cpus: 0 });

/// A bank over one of the GICv3 register mappings.
///
/// Safety invariant: the bank covers a GIC register mapping (that of the distributor, a
/// redistributor frame, or the ITS), aligned for `Base`, that remains mapped for the lifetime of
/// the kernel, in which accesses to the GIC's registers never trap and any value written to a
/// register modeled as safely writable is sound.
struct GicBank<Base>(MmioBank<Base>);

impl<Base: Copy> GicBank<Base> {
    /// # Safety
    ///
    /// `base` and `size` must describe a mapping satisfying the safety invariant of [`GicBank`].
    unsafe fn new(base: usize, size: usize) -> Self {
        // SAFETY: The caller guarantees that `[base, base + size)` is a GIC register mapping that
        // remains mapped for the lifetime of the kernel.
        Self(unsafe { MmioBank::new(base, size) })
    }
}

/// Returns a bank covering the distributor registers, accessed 32 bits at a time.
fn gicd_bank() -> GicBank<u32> {
    let base = GICD_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 distributor base pointer is null");
    // SAFETY: `GICD_BASE` is mapped in `gic_init` before any register access and the mapping
    // remains valid for the lifetime of the kernel.
    unsafe { GicBank::new(base.expose_provenance(), regs::GICD_REG_SIZE) }
}

/// Returns a bank covering the distributor registers, accessed 64 bits at a time.
fn gicd_bank64() -> GicBank<u64> {
    let base = GICD_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 distributor base pointer is null");
    // SAFETY: As `gicd_bank`. The distributor base is page aligned and therefore suitably
    // aligned for 64 bit accesses.
    unsafe { GicBank::new(base.expose_provenance(), regs::GICD_REG_SIZE) }
}

/// Returns a bank covering the redistributor registers of `cpu`.
fn gicr_bank(cpu: cpu_num_t) -> GicBank<u32> {
    let base = GICR_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 redistributor base pointer is null");
    assert!(cpu < max_num_cpus());
    let stride = GICR_STRIDE.load(Ordering::Relaxed) as usize;
    // SAFETY: `GICR_BASE` is mapped in `gic_init` with room for `max_num_cpus()` strides, and
    // `cpu` is below `max_num_cpus()` (verified by the assertion above). The mapping remains
    // valid for the lifetime of the kernel.
    unsafe { GicBank::new(base.expose_provenance() + stride * cpu as usize, stride) }
}

/// Returns a bank covering the redistributor registers of `cpu`, accessed 64 bits at a time.
fn gicr_bank64(cpu: cpu_num_t) -> GicBank<u64> {
    let base = GICR_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 redistributor base pointer is null");
    assert!(cpu < max_num_cpus());
    let stride = GICR_STRIDE.load(Ordering::Relaxed) as usize;
    // SAFETY: As `gicr_bank`. Each redistributor frame is 64KiB aligned and therefore suitably
    // aligned for 64 bit accesses.
    unsafe { GicBank::new(base.expose_provenance() + stride * cpu as usize, stride) }
}

/// Returns a bank covering the ITS registers, accessed 32 bits at a time.
fn gits_bank() -> GicBank<u32> {
    let base = GITS_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 ITS base pointer is null");
    // SAFETY: `GITS_BASE` is mapped in `gic_init_its` before any ITS register access and the
    // mapping remains valid for the lifetime of the kernel.
    unsafe { GicBank::new(base.expose_provenance(), regs::GITS_REG_SIZE) }
}

/// Returns a bank covering the ITS registers, accessed 64 bits at a time.
fn gits_bank64() -> GicBank<u64> {
    let base = GITS_BASE.load(Ordering::Relaxed);
    assert!(!base.is_null(), "GICv3 ITS base pointer is null");
    // SAFETY: As `gits_bank`. The ITS base is page aligned and therefore suitably aligned for 64
    // bit accesses.
    unsafe { GicBank::new(base.expose_provenance(), regs::GITS_REG_SIZE) }
}

/// Reads a 32 bit register of `bank`.
fn read32(bank: &GicBank<u32>, reg: Offset<u32, RwSafe>) -> u32 {
    // SAFETY: By the safety invariant of `GicBank`, reads of the register that `reg` names never
    // trap. The offset is narrowed to `Ro`, so no claim is made about writes.
    unsafe { bank.0.at(Offset::<u32, Ro>::new(reg.value)) }.read()
}

/// Writes a 32 bit register of `bank`.
fn write32(bank: &GicBank<u32>, reg: Offset<u32, RwSafe>, value: u32) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the register that `reg` names
    // never trap and any written value is sound.
    unsafe { bank.0.at(reg) }.write(value);
}

/// Reads one of the 32 bit distributor registers.
fn gicd_read32(reg: Offset<u32, RwSafe>) -> u32 {
    read32(&gicd_bank(), reg)
}

/// Writes one of the 32 bit distributor registers.
fn gicd_write32(reg: Offset<u32, RwSafe>, value: u32) {
    write32(&gicd_bank(), reg, value)
}

/// Reads one of the 64 bit distributor registers.
fn gicd_read64(reg: Offset<u64, RwSafe>) -> u64 {
    // SAFETY: By the safety invariant of `GicBank`, reads of the distributor register that `reg`
    // names never trap. The offset is narrowed to `Ro`, so no claim is made about writes.
    unsafe { gicd_bank64().0.at(Offset::<u64, Ro>::new(reg.value)) }.read()
}

/// Writes one of the 64 bit distributor registers.
fn gicd_write64(reg: Offset<u64, RwSafe>, value: u64) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the distributor register that
    // `reg` names never trap and any written value is sound.
    unsafe { gicd_bank64().0.at(reg) }.write(value);
}

/// Reads one of the 32 bit redistributor registers of `cpu`.
fn gicr_read32(cpu: cpu_num_t, reg: Offset<u32, RwSafe>) -> u32 {
    read32(&gicr_bank(cpu), reg)
}

/// Writes one of the 32 bit redistributor registers of `cpu`.
fn gicr_write32(cpu: cpu_num_t, reg: Offset<u32, RwSafe>, value: u32) {
    write32(&gicr_bank(cpu), reg, value)
}

/// Reads one of the 64 bit redistributor registers of `cpu`.
fn gicr_read64<A: Readable>(cpu: cpu_num_t, reg: Offset<u64, A>) -> u64 {
    // SAFETY: By the safety invariant of `GicBank`, reads of the register of `cpu`'s
    // redistributor frame that `reg` names never trap. The offset is narrowed to `Ro`, so no
    // claim is made about writes.
    unsafe { gicr_bank64(cpu).0.at(Offset::<u64, Ro>::new(reg.value)) }.read()
}

/// Writes one of the 64 bit redistributor registers of `cpu`.
fn gicr_write64(cpu: cpu_num_t, reg: Offset<u64, RwSafe>, value: u64) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the register of `cpu`'s
    // redistributor frame that `reg` names never trap and any written value is sound.
    unsafe { gicr_bank64(cpu).0.at(reg) }.write(value);
}

/// Writes one of the 64 bit redistributor registers of `cpu` that point the redistributor
/// at memory.
///
/// # Safety
///
/// Any memory `value` points the redistributor at must be reserved for it, aligned and large
/// enough for the table `value` describes, and stay allocated while LPIs are enabled.
unsafe fn gicr_write64_unsafe(cpu: cpu_num_t, reg: Offset<u64, RwUnsafe>, value: u64) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the register of `cpu`'s
    // redistributor frame that `reg` names never trap, and the caller vouches for `value`.
    unsafe { gicr_bank64(cpu).0.at(reg).write(value) };
}

/// Reads one of the 32 bit ITS registers.
fn gits_read32(reg: Offset<u32, RwSafe>) -> u32 {
    read32(&gits_bank(), reg)
}

/// Writes one of the 32 bit ITS registers.
fn gits_write32(reg: Offset<u32, RwSafe>, value: u32) {
    write32(&gits_bank(), reg, value)
}

/// Reads one of the 64 bit ITS registers.
fn gits_read64<A: Readable>(reg: Offset<u64, A>) -> u64 {
    // SAFETY: By the safety invariant of `GicBank`, reads of the ITS register that `reg` names
    // never trap. The offset is narrowed to `Ro`, so no claim is made about writes.
    unsafe { gits_bank64().0.at(Offset::<u64, Ro>::new(reg.value)) }.read()
}

/// Writes one of the 64 bit ITS registers.
fn gits_write64(reg: Offset<u64, RwSafe>, value: u64) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the ITS register that `reg` names
    // never trap and any written value is sound.
    unsafe { gits_bank64().0.at(reg) }.write(value);
}

/// Writes one of the 64 bit ITS registers that point the ITS at memory.
///
/// # Safety
///
/// Any memory `value` points the ITS at must be reserved for it, aligned and large enough
/// for the table or queue `value` describes, and stay allocated while the ITS is enabled.
/// A `GITS_CWRITER` value must only cover commands that are complete in memory.
unsafe fn gits_write64_unsafe(reg: Offset<u64, RwUnsafe>, value: u64) {
    // SAFETY: By the safety invariant of `GicBank`, accesses to the ITS register that `reg` names
    // never trap, and the caller vouches for `value`.
    unsafe { gits_bank64().0.at(reg).write(value) };
}

/// Spins until `(reg & mask) == expect`, returning `false` if it timed out.
fn gic_wait_for_mask(
    bank: &GicBank<u32>,
    offset: Offset<u32, RwSafe>,
    mask: u32,
    expect: u32,
) -> bool {
    let mut count = 1000000;
    while (read32(bank, offset) & mask) != expect {
        count -= 1;
        if count == 0 {
            ltracef!(
                "arm_gicv3: wait timeout reg:{:#x}, val:{:#x}, mask:{:#x}\n",
                bank.0.base() + offset.value,
                read32(bank, offset),
                mask
            );
            return false;
        }
    }
    true
}

/// Waits for the "register write pending" bit of GICD_CTLR to clear.
fn gicd_wait_for_rwp() {
    // Maintain the current log message for RWP timeouts.
    if !gic_wait_for_mask(&gicd_bank(), regs::gicd_ctlr(), regs::GICD_CTLR_RWP, 0) {
        ltracef!("arm_gicv3: rwp timeout {:#x}\n", gicd_read32(regs::gicd_ctlr()));
    }
}

/// Waits for the "register write pending" bit of `cpu`'s GICR_CTLR to clear.
///
/// Note that GICR_CTLR.RWP is not at the same position as GICD_CTLR.RWP (GICR_CTLR bit 31 is
/// UWP, upstream write pending).  Also note that GICR_CTLR.RWP only tracks writes to
/// GICR_ICENABLER0 and to certain GICR_CTLR fields (e.g. clearing EnableLPIs).
fn gicr_wait_for_rwp(cpu: cpu_num_t) {
    if !gic_wait_for_mask(&gicr_bank(cpu), regs::gicr_ctlr(), regs::GICR_CTLR_RWP, 0) {
        ltracef!("arm_gicv3: gicr rwp timeout {:#x}\n", gicr_read32(cpu, regs::gicr_ctlr()));
    }
}

fn gic_set_enable(vector: u32, enable: bool) {
    let reg = vector / 32;
    let mask = 1u32 << (vector % 32);
    if vector < 16 {
        if (reserved_user_sgis() & mask) != 0 {
            // Reserved non-kernel SGIs (8-15): Cross-CPU doorbell vectors.
            ksync::lock!(let mut guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let state = unsafe { SGI_STATE.get_mut(guard.as_mut().token_mut()) };
            if enable {
                state.enabled_sgis |= mask;
            } else {
                state.enabled_sgis &= !mask;
            }

            // Unmask/mask across active, awake CPUs only. Offline or suspended CPUs will
            // configure their redistributor upon boot/resume in `init_percpu()`.
            let offset = if enable { regs::gicr_isenabler0() } else { regs::gicr_icenabler0() };
            let active_cpus = state.active_cpus;
            for cpu in 0..max_num_cpus() {
                if (active_cpus & cpu_num_to_mask(cpu)) != 0 {
                    gicr_write32(cpu, offset, mask);
                    gicr_wait_for_rwp(cpu);
                }
            }
        } else {
            // Kernel IPIs: Per-CPU local interrupts affecting caller CPU only.
            let cpu_id = curr_cpu_num();
            let offset = if enable { regs::gicr_isenabler0() } else { regs::gicr_icenabler0() };
            gicr_write32(cpu_id, offset, mask);
            gicr_wait_for_rwp(cpu_id);
        }
    } else if vector < 32 {
        // PPIs (16-31): Per-CPU local interrupts affecting caller CPU only.
        let cpu_id = curr_cpu_num();
        let offset = if enable { regs::gicr_isenabler0() } else { regs::gicr_icenabler0() };
        gicr_write32(cpu_id, offset, mask);
        gicr_wait_for_rwp(cpu_id);
    } else {
        // SPIs (32+): Global shared peripheral interrupts via Distributor.
        let offset = if enable { regs::gicd_isenabler(reg) } else { regs::gicd_icenabler(reg) };
        gicd_write32(offset, mask);
        gicd_wait_for_rwp();
    }
}

/// Redistributors for each PE need to be woken up before they will
/// distribute interrupts.
/// <https://developer.arm.com/documentation/198123/0302/Configuring-the-Arm-GIC>
fn gic_redistributor_sleep(sleep: bool) {
    let cpu = curr_cpu_num();
    debug_assert!(ints_disabled());

    // GICR_WAKER could be RW or RAZ/WI.  When GICD_CTLR.DS is 1, GICR_WAKER is
    // RW.  However, when GICD_CTLR.DS is 0, GICR_WAKER could be RW or RAZ/WI
    // depending on whether the access is Secure/Non-secure and FEAT_RME.
    //
    // Instead of checking those things we're going to take a shortcut.  In the
    // case we're writing a 1 to WAKER_PROCESSOR_SLEEP we'll read back GICR_WAKER
    // to determine if it's RW or RAZ/WI.  If the former, we'll
    // gic_wait_for_mask.  If the latter, we'll bail out.
    let mut waker = gicr_read32(cpu, regs::gicr_waker());
    if sleep {
        waker |= regs::WAKER_PROCESSOR_SLEEP;
    } else {
        waker &= !regs::WAKER_PROCESSOR_SLEEP;
    }
    gicr_write32(cpu, regs::gicr_waker(), waker);
    if sleep {
        let read_back = gicr_read32(cpu, regs::gicr_waker());
        if (read_back & regs::WAKER_PROCESSOR_SLEEP) == 0 {
            // Our write didn't take.  Must be RAZ/WI.  Don't bother waiting.
            return;
        }
    }

    let val = if sleep { regs::WAKER_CHILDREN_ASLEEP } else { 0 };
    gic_wait_for_mask(&gicr_bank(cpu), regs::gicr_waker(), regs::WAKER_CHILDREN_ASLEEP, val);
}

fn gic_init_percpu_lpi(cpu: cpu_num_t, init: PercpuInit) {
    if LPI_PROP_VA.load(Ordering::Relaxed).is_null()
        || cpu as usize >= SMP_MAX_CPUS
        || LPI_PEND_PA[cpu as usize].load(Ordering::Relaxed) == 0
        || (gicr_read64(cpu, regs::gicr_typer()) & regs::GICR_TYPER_PLPIS) == 0
    {
        return;
    }
    let lpi_pend_pa = LPI_PEND_PA[cpu as usize].load(Ordering::Relaxed);

    // Ensure LPIs are disabled on this redistributor before programming PROPBASER/PENDBASER.
    // Note: GICR_CTLR.EnableLPIs may be WI once set; if it does not clear (e.g. on resume when
    // redistributor state was retained), keep the existing configuration.
    let gicr_ctlr = gicr_read32(cpu, regs::gicr_ctlr());
    if (gicr_ctlr & regs::GICR_CTLR_ENABLE_LPIS) != 0 {
        // When resuming, LPIs still being enabled means the redistributor retained its LPI
        // configuration (and any pending LPIs) while the CPU was suspended, so keep it rather than
        // reinitializing it, which would discard pending LPIs.
        if init == PercpuInit::Resume {
            return;
        }
        gicr_write32(cpu, regs::gicr_ctlr(), gicr_ctlr & !regs::GICR_CTLR_ENABLE_LPIS);
        gicr_wait_for_rwp(cpu);
        if (gicr_read32(cpu, regs::gicr_ctlr()) & regs::GICR_CTLR_ENABLE_LPIS) != 0 {
            return;
        }
    }

    // When resuming, LPIs being disabled means the redistributor was reset while the CPU was
    // suspended.  LPI pending state lives in the pending table in memory, which survives the
    // reset, so preserve it (i.e. don't zero it or set GICR_PENDBASER_PTZ) rather than discarding
    // LPIs that were pending when the CPU suspended.  When booting, start with no LPIs pending.
    let zero_pending_table = init == PercpuInit::Boot;

    if zero_pending_table {
        // Ensure the pending table is zeroed in memory before setting GICR_PENDBASER_PTZ.
        let pend_va = paddr_to_physmap(PAddr(lpi_pend_pa)).0;
        // SAFETY: The pending table is an `ITS_TABLE_SIZE` run allocated by `gic_alloc_its_table`
        // that only this driver uses, mapped through the physmap, and LPIs are disabled on this
        // redistributor so the GIC is not accessing it. Cleaning it only needs it to be mapped.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(pend_va),
                0,
                ITS_TABLE_SIZE,
            );
            arch_clean_cache_range(pend_va, ITS_TABLE_SIZE);
        }
    }

    // Program LPI Configuration Table (IDbits = 15 -> 16-bit INTIDs 0..65535).
    let lpi_prop_pa = LPI_PROP_PA.load(Ordering::Relaxed) as u64;
    let mut propbaser = (lpi_prop_pa & regs::GICR_PROPBASER_ADDR_MASK)
        | regs::GICR_PROPBASER_SHAREABILITY_ISH
        | regs::GICR_PROPBASER_INNER_CACHE_WB
        | 15;
    // SAFETY: `lpi_prop_pa` is the `ITS_TABLE_SIZE` LPI configuration table from
    // `gic_alloc_its_table`, which is never freed and is large enough for the 16-bit INTIDs
    // programmed here.
    unsafe { gicr_write64_unsafe(cpu, regs::gicr_propbaser(), propbaser) };
    if (gicr_read64(cpu, regs::gicr_propbaser()) & regs::GICR_PROPBASER_SHAREABILITY_MASK) == 0 {
        propbaser = (propbaser
            & !(regs::GICR_PROPBASER_SHAREABILITY_MASK | regs::GICR_PROPBASER_INNER_CACHE_WB))
            | regs::GICR_PROPBASER_INNER_CACHE_NC;
        // SAFETY: As above.
        unsafe { gicr_write64_unsafe(cpu, regs::gicr_propbaser(), propbaser) };
    }

    // Program LPI Pending Table, with PTZ (Pending Table Zero) set if it was zeroed above.
    let mut pendbaser = (lpi_pend_pa as u64 & regs::GICR_PENDBASER_ADDR_MASK)
        | regs::GICR_PENDBASER_SHAREABILITY_ISH
        | regs::GICR_PENDBASER_INNER_CACHE_WB;
    if zero_pending_table {
        pendbaser |= regs::GICR_PENDBASER_PTZ;
    }
    // SAFETY: `lpi_pend_pa` is this CPU's `ITS_TABLE_SIZE` pending table from
    // `gic_alloc_its_table`, which is never freed and is large enough for 16-bit INTIDs.  PTZ is
    // only set if the table was zeroed above.  Otherwise, it holds the pending state the GIC left
    // in it before the redistributor was reset.
    unsafe { gicr_write64_unsafe(cpu, regs::gicr_pendbaser(), pendbaser) };
    if (gicr_read64(cpu, regs::gicr_pendbaser()) & regs::GICR_PENDBASER_SHAREABILITY_MASK) == 0 {
        pendbaser = (pendbaser
            & !(regs::GICR_PENDBASER_SHAREABILITY_MASK | regs::GICR_PENDBASER_INNER_CACHE_WB))
            | regs::GICR_PENDBASER_INNER_CACHE_NC;
        // SAFETY: As above.
        unsafe { gicr_write64_unsafe(cpu, regs::gicr_pendbaser(), pendbaser) };
    }

    // Enable LPIs on this redistributor.
    gicr_write32(
        cpu,
        regs::gicr_ctlr(),
        gicr_read32(cpu, regs::gicr_ctlr()) | regs::GICR_CTLR_ENABLE_LPIS,
    );
    device_memory_barrier();
}

/// Maps a physical region into the kernel address space with `mmu_flags`, returning its virtual
/// address.
///
/// # Safety
///
/// Preconditions:
///
/// - `[phys_base, phys_base + size)` rounded up to page boundaries is a physical range for which
///   the cache policy in `mmu_flags` is appropriate for all mappings, and creating a kernel
///   mapping with `mmu_flags` is sound.
///
/// Postconditions:
///
/// - When `size > 0`, `Ok(va)` is a non-zero, page-aligned virtual address of a root-VMAR mapping
///   in `VmAspace::kernel_aspace()` covering `page::round_up(size)` bytes mapped with `mmu_flags`,
///   backed by a `VmObjectPhysical` whose whole VMO range is pinned by a caller-owned pin until
///   `VmAspace::kernel_aspace().free_region(va)` is called.
unsafe fn map_region_with_flags(
    phys_base: u64,
    size: usize,
    name: &NameArray<ZX_MAX_NAME_LEN>,
    mmu_flags: ArchMmuFlags,
) -> Result<usize, Status> {
    let aspace = VmAspace::kernel_aspace();
    // SAFETY: The caller guarantees that the cache policy in `mmu_flags` is appropriate for all
    // mappings of `[phys_base, phys_base + size)` rounded up to page boundaries, and that creating
    // a kernel mapping with `mmu_flags` is sound.
    unsafe {
        aspace.alloc_physical(
            name,
            size,
            None,
            page::SHIFT as u8,
            PAddr(phys_base as usize),
            Commit::No,
            mmu_flags,
        )
    }
}

/// Maps a physical region into the kernel address space read-write as uncached device memory,
/// returning its virtual address as a mutable raw pointer.
///
/// # Safety
///
/// Preconditions:
///
/// - `[phys_base, phys_base + size)` rounded up to page boundaries is a physical range for which
///   `ARCH_MMU_FLAG_UNCACHED_DEVICE` is appropriate for all mappings, and creating a read-write
///   kernel mapping of it is sound.
///
/// Postconditions:
///
/// - When `size > 0`, `Ok(ptr)` is a non-null, page-aligned pointer to a root-VMAR mapping in
///   `VmAspace::kernel_aspace()` covering `page::round_up(size)` bytes mapped read-write as
///   uncached device memory, whose whole `VmObjectPhysical` range is pinned by a caller-owned pin.
unsafe fn map_region(
    phys_base: u64,
    size: usize,
    name: &NameArray<ZX_MAX_NAME_LEN>,
) -> Result<*mut c_void, Status> {
    // SAFETY: The caller guarantees `ARCH_MMU_FLAG_UNCACHED_DEVICE` is appropriate for all
    // mappings of the page-rounded physical range and creating a read-write kernel mapping is
    // sound.
    let base = unsafe {
        map_region_with_flags(
            phys_base,
            size,
            name,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_UNCACHED_DEVICE,
        )?
    };
    Ok(core::ptr::with_exposed_provenance_mut(base))
}

/// Maps a physical region into the kernel address space read-only as uncached device memory,
/// returning its virtual address.
///
/// # Safety
///
/// Preconditions:
///
/// - `[phys_base, phys_base + size)` rounded up to page boundaries is a physical range for which
///   `ARCH_MMU_FLAG_UNCACHED_DEVICE` is appropriate for all mappings, and creating a read-only
///   kernel mapping of it is sound.
///
/// Postconditions:
///
/// - When `size > 0`, `Ok(va)` is a non-zero, page-aligned virtual address of a root-VMAR mapping
///   in `VmAspace::kernel_aspace()` covering `page::round_up(size)` bytes mapped read-only
///   (`ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_UNCACHED_DEVICE`), backed by a `VmObjectPhysical`
///   whose whole VMO range is pinned by a caller-owned pin until
///   `VmAspace::kernel_aspace().free_region(va)` is called.
unsafe fn map_region_ro(
    phys_base: u64,
    size: usize,
    name: &NameArray<ZX_MAX_NAME_LEN>,
) -> Result<usize, Status> {
    // SAFETY: The caller guarantees `ARCH_MMU_FLAG_UNCACHED_DEVICE` is appropriate for all
    // mappings of the page-rounded physical range and creating a read-only kernel mapping is
    // sound.
    unsafe {
        map_region_with_flags(
            phys_base,
            size,
            name,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_UNCACHED_DEVICE,
        )
    }
}

/// Allocates a size-aligned `ITS_TABLE_SIZE` table, fills it with `fill` and cleans it to memory,
/// returning its physical address, or 0 on failure.
fn gic_alloc_its_table(fill: u8) -> PAddr {
    stack_pin_init!(let pages = VmPageDoublyLinkedList::new());
    let Ok(pa) = pmm::alloc_contiguous(ITS_TABLE_PAGES, 0, ITS_TABLE_ALIGN_LOG2, pages.as_mut())
    else {
        return PAddr(0);
    };
    // The pages stay allocated to the GIC for the lifetime of the kernel.
    pages.as_mut().clear();
    let va = paddr_to_physmap(pa).0;
    // SAFETY: `pa` is a run of `ITS_TABLE_SIZE` bytes that was just allocated and that nothing
    // else references, mapped through the physmap. Cleaning it only needs it to be mapped.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(va),
            fill,
            ITS_TABLE_SIZE,
        );
        arch_clean_cache_range(va, ITS_TABLE_SIZE);
    }
    pa
}

/// Posts a command to the ITS command queue. With `sync`, also posts a SYNC, hands the queue to
/// the ITS and waits for it to drain, returning `false` on a stall or a timeout.
fn gic_its_cmd(
    token: &mut LockToken<'_, GicItsLock>,
    dw0: u64,
    dw1: u64,
    dw2: u64,
    sync: bool,
) -> bool {
    let cmdq_va = ITS_CMDQ_VA.load(Ordering::Relaxed);
    if cmdq_va.is_null() {
        return false;
    }
    // SAFETY: `token` proves that `GicItsLock`, the singleton lock that guards `ITS_STATE`, is
    // held.
    let its = unsafe { ITS_STATE.get_mut(token) };
    let mut post = |d0: u64, d1: u64, d2: u64| {
        // SAFETY: `cmdq_cwriter` is a 32 byte aligned offset below `ITS_TABLE_SIZE` into the
        // command queue, which is mapped through the physmap and only written with
        // `GicItsLock` held. Cleaning the slot only needs it to be mapped.
        unsafe {
            let slot = cmdq_va.add(its.cmdq_cwriter as usize).cast::<u64>();
            slot.write(d0);
            slot.add(1).write(d1);
            slot.add(2).write(d2);
            slot.add(3).write(0);
            arch_clean_cache_range(slot.addr(), 32);
        }
        its.cmdq_cwriter = (its.cmdq_cwriter + 32) % ITS_TABLE_SIZE as u64;
    };
    post(dw0, dw1, dw2);
    if !sync {
        return true;
    }
    post(GITS_CMD_SYNC, 0, ITS_CPU0_RDBASE.load(Ordering::Relaxed) << 16);
    device_memory_barrier();
    // SAFETY: `post` wrote and cleaned every command below the new offset, and the barrier
    // above orders that before the ITS sees it.
    unsafe { gits_write64_unsafe(regs::gits_cwriter(), its.cmdq_cwriter) };
    for _ in 0..1000000 {
        let creadr = gits_read64(regs::gits_creadr());
        if (creadr & regs::GITS_CREADR_STALLED) != 0 {
            break;
        }
        if creadr == its.cmdq_cwriter {
            return true;
        }
    }
    dprintf!(
        INFO,
        "GICv3 ITS: command queue timeout/stall (CWRITER={:#x}, CREADR={:#x})\n",
        its.cmdq_cwriter,
        gits_read64(regs::gits_creadr())
    );
    false
}

/// Sets the enable bit of LPI `idx` in the LPI configuration table and invalidates any cached
/// copy of it. `token` proves `GicItsLock` is held.
fn gic_lpi_set_enable_locked(token: &mut LockToken<'_, GicItsLock>, idx: u32, enable: bool) {
    let lpi_prop_va = LPI_PROP_VA.load(Ordering::Relaxed);
    if lpi_prop_va.is_null() || idx >= MAX_LPIS {
        return;
    }
    let val = LPI_PROP_DEFAULT_PRIO | LPI_PROP_GROUP1 | if enable { LPI_PROP_ENABLED } else { 0 };
    // SAFETY: `idx < MAX_LPIS`, so the entry lies within the `ITS_TABLE_SIZE` configuration
    // table, which is reached through the physmap and only written with `GicItsLock` held.
    let entry = unsafe { lpi_prop_va.add(idx as usize) };
    // SAFETY: As above.
    if unsafe { entry.read() } == val {
        return;
    }
    // SAFETY: As above. Cleaning the entry only needs it to be mapped.
    unsafe {
        entry.write(val);
        arch_clean_cache_range(entry.addr(), 1);
    }
    device_memory_barrier();

    if (gicr_read64(0, regs::gicr_typer()) & regs::GICR_TYPER_DIRECT_LPI) != 0 {
        gicr_write64(0, regs::gicr_invlpir(), (LPI_BASE + idx) as u64);
        gic_wait_for_mask(&gicr_bank(0), regs::gicr_syncr(), 1, 0);
    }
    // SAFETY: `token` proves that `GicItsLock`, the singleton lock that guards `ITS_STATE`, is
    // held.
    if ITS_ENABLED.load(Ordering::Relaxed)
        && unsafe { ITS_STATE.get(token) }.lpi_mapped[idx as usize]
    {
        gic_its_cmd(token, GITS_CMD_INV, idx as u64, 0, true);
    }
}

fn gic_init_its(gicd_typer: u32) {
    let gits_phys = GITS_PHYS.load(Ordering::Relaxed);
    if (gicd_typer & regs::GICD_TYPER_LPIS) == 0 || gits_phys == 0 {
        return;
    }

    // SAFETY: Uncached-device is appropriate for all mappings of the ITS registers, and creating
    // a read-write kernel mapping of them is sound.
    let gits_base = match unsafe {
        map_region(gits_phys, regs::GITS_REG_SIZE, &const { NameArray::from_bytes(b"gits") })
    } {
        Ok(ptr) => ptr,
        Err(status) => {
            dprintf!(
                INFO,
                "GICv3: failed to map ITS registers at {:#x}: {}\n",
                gits_phys,
                status.into_raw()
            );
            return;
        }
    };
    GITS_BASE.store(gits_base.cast::<u32>(), Ordering::Relaxed);

    let gits_typer = gits_read64(regs::gits_typer());
    if (gits_typer & regs::GITS_TYPER_PLPIS) == 0 {
        dprintf!(
            INFO,
            "GICv3: ITS at {:#x} does not support physical LPIs (TYPER={:#x})\n",
            gits_phys,
            gits_typer
        );
        return;
    }

    // Allocate the shared 64 KiB LPI configuration table and per-CPU LPI pending tables.
    let lpi_prop_pa = gic_alloc_its_table(LPI_PROP_DEFAULT_PRIO | LPI_PROP_GROUP1);
    LPI_PROP_PA.store(lpi_prop_pa.0, Ordering::Relaxed);
    if lpi_prop_pa.0 == 0 {
        kprintln!("GICv3: failed to allocate LPI configuration table");
        return;
    }
    LPI_PROP_VA.store(
        core::ptr::with_exposed_provenance_mut::<u8>(paddr_to_physmap(lpi_prop_pa).0),
        Ordering::Relaxed,
    );

    let max_cpus = core::cmp::min(max_num_cpus() as usize, SMP_MAX_CPUS);
    for (cpu, lpi_pend_pa) in LPI_PEND_PA.iter().enumerate().take(max_cpus) {
        let pa = gic_alloc_its_table(0);
        lpi_pend_pa.store(pa.0, Ordering::Relaxed);
        if pa.0 == 0 {
            kprintln!("GICv3: failed to allocate LPI pending table for CPU {}", cpu);
            return;
        }
    }
    gic_init_percpu_lpi(0, PercpuInit::Boot);

    // Disable ITS before programming BASER and CBASER registers.
    let gits_ctlr = gits_read32(regs::gits_ctlr());
    if (gits_ctlr & regs::GITS_CTLR_ENABLE) != 0 {
        gits_write32(regs::gits_ctlr(), gits_ctlr & !regs::GITS_CTLR_ENABLE);
        gic_wait_for_mask(
            &gits_bank(),
            regs::gits_ctlr(),
            regs::GITS_CTLR_QUIESCENT,
            regs::GITS_CTLR_QUIESCENT,
        );
    }

    // Allocate and program GITS_BASER(0..7) tables (Device and Interrupt Collection tables).
    for n in 0..8 {
        let mut baser = gits_read64(regs::gits_baser(n));
        if ((baser >> regs::GITS_BASER_TYPE_SHIFT) & regs::GITS_BASER_TYPE_MASK) == 0 {
            continue;
        }

        let table_pa = gic_alloc_its_table(0).0 as u64;
        if table_pa == 0 {
            kprintln!("GICv3: failed to allocate GITS_BASER({}) table", n);
            return;
        }

        // Probe supported Page_Size (preferring 64K) and Shareability (WARL fields).
        // SAFETY: Valid is clear and the ITS is disabled, so this only probes the WARL
        // fields; the ITS does not use the table.
        unsafe {
            gits_write64_unsafe(
                regs::gits_baser(n),
                regs::GITS_BASER_PAGE_SIZE_64K | regs::GITS_BASER_SHAREABILITY_ISH,
            )
        };
        baser = gits_read64(regs::gits_baser(n));

        let page_size_field = baser & regs::GITS_BASER_PAGE_SIZE_MASK;
        let mut num_pages: u64 = 16;
        let mut pa_field = table_pa & regs::GITS_BASER_ADDR_MASK_4K_16K;
        if page_size_field == regs::GITS_BASER_PAGE_SIZE_64K {
            num_pages = 1;
            pa_field = (table_pa & regs::GITS_BASER_ADDR_MASK_64K) | ((table_pa >> 36) & 0xf000);
        } else if page_size_field == regs::GITS_BASER_PAGE_SIZE_16K {
            num_pages = 4;
        }

        let mut cache_share = regs::GITS_BASER_INNER_CACHE_NC;
        if (baser & regs::GITS_BASER_SHAREABILITY_MASK) != 0 {
            cache_share = regs::GITS_BASER_SHAREABILITY_ISH | regs::GITS_BASER_INNER_CACHE_WB;
        }
        // SAFETY: `table_pa` is an `ITS_TABLE_SIZE` table from `gic_alloc_its_table`,
        // which is never freed, and `num_pages` pages of the chosen size span
        // `ITS_TABLE_SIZE`. The driver only maps device and collection IDs whose entries
        // fall inside it.
        unsafe {
            gits_write64_unsafe(
                regs::gits_baser(n),
                regs::GITS_BASER_VALID | cache_share | page_size_field | pa_field | (num_pages - 1),
            )
        };
    }

    // Allocate and program the 64 KiB ITS Command Queue (GITS_CBASER).
    let cmdq_pa = gic_alloc_its_table(0);
    if cmdq_pa.0 == 0 {
        kprintln!("GICv3: failed to allocate GITS command queue");
        return;
    }
    ITS_CMDQ_VA.store(
        core::ptr::with_exposed_provenance_mut::<u8>(paddr_to_physmap(cmdq_pa).0),
        Ordering::Relaxed,
    );

    // Issues an ITS command. The lock is uncontended this early; it is taken per command, rather
    // than across the loop below, because `gic_alloc_its_table` may not be called with it held.
    let its_cmd = |dw0: u64, dw1: u64, dw2: u64, sync: bool| -> bool {
        ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
        gic_its_cmd(guard.as_mut().token_mut(), dw0, dw1, dw2, sync)
    };
    {
        ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
        // SAFETY: `guard` holds `GicItsLock`, the singleton lock that guards `ITS_STATE`.
        unsafe { ITS_STATE.get_mut(guard.as_mut().token_mut()) }.cmdq_cwriter = 0;
    }

    let mut cbaser = regs::GITS_CBASER_VALID
        | regs::GITS_CBASER_INNER_CACHE_WB
        | regs::GITS_CBASER_SHAREABILITY_ISH
        | (cmdq_pa.0 as u64 & regs::GITS_CBASER_ADDR_MASK)
        | (ITS_TABLE_PAGES as u64 - 1);
    // SAFETY: `cmdq_pa` is the `ITS_TABLE_SIZE` command queue from `gic_alloc_its_table`,
    // which is never freed, and the size field programs `ITS_TABLE_PAGES` 4 KiB pages.
    unsafe { gits_write64_unsafe(regs::gits_cbaser(), cbaser) };
    if (gits_read64(regs::gits_cbaser()) & regs::GITS_CBASER_SHAREABILITY_MASK) == 0 {
        cbaser = (cbaser
            & !(regs::GITS_CBASER_SHAREABILITY_MASK | regs::GITS_CBASER_INNER_CACHE_WB))
            | regs::GITS_CBASER_INNER_CACHE_NC;
        // SAFETY: As above.
        unsafe { gits_write64_unsafe(regs::gits_cbaser(), cbaser) };
    }
    // SAFETY: Writing GITS_CBASER reset GITS_CREADR to 0, so this hands the ITS no commands.
    unsafe { gits_write64_unsafe(regs::gits_cwriter(), 0) };

    // Enable the ITS.
    gits_write32(regs::gits_ctlr(), regs::GITS_CTLR_ENABLE);
    device_memory_barrier();

    let its_cpu0_rdbase = if (gits_typer & regs::GITS_TYPER_PTA) != 0 {
        (GIC_MMIO_PHYS.load(Ordering::Relaxed) + GICR_OFFSET.load(Ordering::Relaxed)) >> 16
    } else {
        (gicr_read64(0, regs::gicr_typer()) >> 8) & 0xffff
    };
    ITS_CPU0_RDBASE.store(its_cpu0_rdbase, Ordering::Relaxed);

    // Map Collection 0 to CPU 0.
    if !its_cmd(GITS_CMD_MAPC, 0, (its_cpu0_rdbase << 16) | (1 << 63), true) {
        kprintln!("GICv3: failed to map ITS collection 0");
        return;
    }

    // Map PCI bus 0 slots 0..31 (8 event ID bits = 256 events per device).
    let itt_entry_size = ((gits_typer >> regs::GITS_TYPER_ITT_ENTRY_SIZE_SHIFT)
        & regs::GITS_TYPER_ITT_ENTRY_SIZE_MASK)
        + 1;
    let itt_size = (MAX_LPIS as u64 * itt_entry_size).next_multiple_of(256);
    let mut itt_pa: u64 = 0;
    let mut itt_rem: u64 = 0;
    for slot in 0..MAX_ITS_PCI_SLOTS {
        if itt_rem < itt_size {
            itt_pa = gic_alloc_its_table(0).0 as u64;
            if itt_pa == 0 {
                kprintln!("GICv3: failed to allocate ITS ITT pool");
                return;
            }
            itt_rem = ITS_TABLE_SIZE as u64;
        }
        if !its_cmd(
            GITS_CMD_MAPD | (((slot << 3) as u64) << 32),
            7,
            (itt_pa & 0x000f_ffff_ffff_ff00) | (1 << 63),
            slot + 1 == MAX_ITS_PCI_SLOTS,
        ) {
            kprintln!("GICv3: failed to map ITS device {:#x}", slot << 3);
            return;
        }
        itt_pa += itt_size;
        itt_rem -= itt_size;
    }

    // `get()` reaches the allocator's `init` past `LazyInit`'s own `init`.
    if LPI_ALLOC.get().init(MAX_LPIS).is_err() || LPI_ALLOC.add_range(0, MAX_LPIS).is_err() {
        kprintln!("GICv3: failed to init LPI range allocator");
        return;
    }

    ITS_ENABLED.store(true, Ordering::Relaxed);
    kprintln!("GICv3 ITS enabled at {:#x} (TYPER {:#x}, {} LPIs)", gits_phys, gits_typer, MAX_LPIS);
}

/// Computes the physical base address of trailing redistributor frame `index`, returning `None`
/// if the frame overflows `u64` or overlaps the distributor or ITS register aperture.
///
/// # Safety-usable invariant
///
/// Whenever `Some(frame_phys)` is returned:
///
/// - `gicr_stride > 0` and `frame_phys == gicr_base_phys + index * gicr_stride` with no `u64`
///   overflow across `[frame_phys, frame_phys + gicr_stride)`.
/// - `[frame_phys, frame_phys + gicr_stride)` does not overlap
///   `[gicd_base_phys, gicd_base_phys + GICD_REG_SIZE)` or (when `gits_phys != 0`)
///   `[gits_phys, gits_phys + GITS_REG_SIZE)`.
/// - If `gicr_base_phys` and `gicr_stride` are 64 KiB-aligned, `frame_phys` is 64 KiB-aligned.
fn gicr_probe_frame_phys(
    gicr_base_phys: u64,
    gicr_stride: u64,
    index: u64,
    gicd_base_phys: u64,
    gits_phys: u64,
) -> Option<u64> {
    if gicr_stride == 0 {
        return None;
    }
    let offset = gicr_stride.checked_mul(index)?;
    let frame_phys = gicr_base_phys.checked_add(offset)?;
    let frame = range_check::from_offset_len(frame_phys, gicr_stride)?;
    let gicd = range_check::from_offset_len(gicd_base_phys, regs::GICD_REG_SIZE as u64)?;
    if range_check::intersects(&frame, &gicd) {
        return None;
    }
    if gits_phys != 0 {
        let gits = range_check::from_offset_len(gits_phys, regs::GITS_REG_SIZE as u64)?;
        if range_check::intersects(&frame, &gits) {
            return None;
        }
    }
    Some(frame_phys)
}

/// Returns whether `pidr2` reports an architectural GICv3 or GICv4 redistributor (`IHI 0069H`
/// section 12.11.33).
const fn gicr_pidr2_is_valid(pidr2: u32) -> bool {
    let rev = (pidr2 >> regs::GICR_PIDR2_ARCHREV_SHIFT) & regs::GICR_PIDR2_ARCHREV_MASK;
    rev == GICV3 || rev == GICV4
}

/// Temporarily maps the `RD_base` frame at `frame_phys` read-only, verifies `GICR_PIDR2.ArchRev`,
/// reads `GICR_TYPER`, and unmaps the frame.
///
/// Returns `None` if mapping fails or `GICR_PIDR2` does not identify a GICv3/GICv4 redistributor.
///
/// # Safety
///
/// - `frame_phys` must be a 64 KiB-aligned physical address covering
///   `[frame_phys, frame_phys + regs::GICR_RD_BASE_SIZE)` for which
///   `ARCH_MMU_FLAG_UNCACHED_DEVICE` is an appropriate cache policy for all mappings of that
///   range and creating a temporary read-only kernel mapping is sound.
/// - A 32-bit volatile read at `frame_phys + regs::gicr_pidr2().value` (`+0xffe8`), and (when
///   `GICR_PIDR2.ArchRev` identifies GICv3 or GICv4) a 64-bit volatile read at
///   `frame_phys + regs::gicr_typer().value` (`+0x0008`), must never trap.
#[cold]
#[inline(never)]
unsafe fn probe_gicr_typer(frame_phys: u64) -> Option<u64> {
    // SAFETY: Caller guarantees `[frame_phys, frame_phys + GICR_RD_BASE_SIZE)` is 64 KiB-aligned,
    // `ARCH_MMU_FLAG_UNCACHED_DEVICE` is appropriate for all mappings of that range, and creating
    // a temporary read-only kernel mapping is sound.
    let probe_base = match unsafe {
        map_region_ro(
            frame_phys,
            regs::GICR_RD_BASE_SIZE,
            &const { NameArray::from_bytes(b"gicr_probe") },
        )
    } {
        Ok(va) => va,
        Err(status) => {
            dprintf!(
                INFO,
                "GICv3: failed to map redistributor probe frame at {:#x}: {}\n",
                frame_phys,
                status.into_raw()
            );
            return None;
        }
    };
    let result = {
        // SAFETY: `GICR_RD_BASE_SIZE` is non-zero, so `map_region_ro` postconditions guarantee
        // `probe_base` is a non-zero, page-aligned kernel MMIO mapping of `GICR_RD_BASE_SIZE`
        // bytes. Neither `bank32` nor any derived `Mmio` handle (or copy) escapes this inner
        // block, so the mapping stays valid until `free_region` below.
        let bank32 = unsafe { MmioBank::<u32>::new(probe_base, regs::GICR_RD_BASE_SIZE) };
        // SAFETY: `map_region_ro` mapped the frame with `ARCH_MMU_FLAG_PERM_READ`,
        // `regs::gicr_pidr2()` is `Ro` (no writes), and the caller guarantees a 32-bit volatile
        // read at `+0xffe8` never traps.
        let pidr2 = unsafe { bank32.at(regs::gicr_pidr2()) }.read();
        if !gicr_pidr2_is_valid(pidr2) {
            dprintf!(
                INFO,
                "GICv3: unexpected GICR_PIDR2 {:#x} at {:#x} while probing redistributors\n",
                pidr2,
                frame_phys
            );
            None
        } else {
            // SAFETY: By `map_region_ro` postconditions, `probe_base` is non-zero and page-aligned
            // (suitably aligned for 64-bit accesses) covering `GICR_RD_BASE_SIZE` bytes. Neither
            // `bank64` nor any derived `Mmio` handle (or copy) escapes this inner block before
            // `free_region` below.
            let bank64 = unsafe { MmioBank::<u64>::new(probe_base, regs::GICR_RD_BASE_SIZE) };
            // SAFETY: `map_region_ro` mapped the frame with `ARCH_MMU_FLAG_PERM_READ`,
            // `regs::gicr_typer()` is `Ro` (no writes), and after confirming GICv3/GICv4
            // `GICR_PIDR2.ArchRev` above, the caller guarantees a 64-bit volatile read at `+0x0008`
            // never traps.
            Some(unsafe { bank64.at(regs::gicr_typer()) }.read())
        }
    };
    // SAFETY: `map_region_ro` postconditions guarantee `probe_base` is in a root-VMAR mapping in
    // `VmAspace::kernel_aspace()` whose whole `VmObjectPhysical` range is pinned by a pin this
    // function owns; `bank32`, `bank64`, and all derived handles have left scope without escaping,
    // so nothing uses the mapping concurrently or afterwards.
    let status = unsafe { VmAspace::kernel_aspace().free_region(probe_base) };
    debug_assert!(status.is_ok());
    result
}

/// Walks hardware redistributor frames via `read_typer(frame)` until `GICR_TYPER.Last` is
/// observed, returning the total frame count capped at `max_frames`.
///
/// # Safety-usable invariant
///
/// Invokes `read_typer` strictly sequentially with frame indices `0, 1, ...` up to
/// `max_frames - 1`, and returns immediately without calling `read_typer` again once
/// `read_typer(i)` returns `None` or a value with `GICR_TYPER_LAST` set. In particular,
/// `read_typer(i)` for `i > 0` is only invoked after `read_typer(i - 1)` returned `Some(typer)`
/// with `(typer & GICR_TYPER_LAST) == 0`.
fn count_gicr_frames(max_frames: u64, mut read_typer: impl FnMut(u64) -> Option<u64>) -> u64 {
    for i in 0..max_frames {
        let Some(typer) = read_typer(i) else {
            return i;
        };
        if (typer & regs::GICR_TYPER_LAST) != 0 {
            return i + 1;
        }
    }
    dprintf!(INFO, "GICv3: GICR_TYPER.Last not observed within {} frames\n", max_frames);
    max_frames
}

/// Maps and initializes the GICv3 distributor, redistributors, and optional ITS.
///
/// # Safety
///
/// Must only be called at most once during single-threaded post-VM boot, after
/// `arm_gicv3_init_early` has stored valid GICv3 physical MMIO addresses from the platform
/// handoff and after the VM system is ready, before secondary CPUs are brought up, and before any
/// `gic_*` hardware interface calls run.
unsafe fn gic_init() -> Result<(), Status> {
    ltrace_entry!();

    debug_assert!(ints_disabled());

    let gic_mmio_phys = GIC_MMIO_PHYS.load(Ordering::Relaxed);
    let gicd_offset = GICD_OFFSET.load(Ordering::Relaxed);
    let gicr_offset = GICR_OFFSET.load(Ordering::Relaxed);

    // map in the distributor registers
    // SAFETY: Uncached-device is appropriate for all mappings of the distributor registers, and
    // creating a read-write kernel mapping of them is sound.
    let gicd = unsafe {
        map_region(
            gic_mmio_phys + gicd_offset,
            regs::GICD_REG_SIZE,
            &const { NameArray::from_bytes(b"gicd") },
        )
    };
    let gicd_base = match gicd {
        Ok(ptr) => ptr,
        Err(status) => {
            kprint!("GICv3: failed to map distributor registers");
            return Err(status);
        }
    };
    GICD_BASE.store(gicd_base.cast::<u32>(), Ordering::Relaxed);
    dprintf!(
        SPEW,
        "GICv3: distributor mmio region [{:#x}, {:#x})\n",
        gicd_base as usize,
        gicd_base as usize + regs::GICD_REG_SIZE
    );

    let pidr2 = gicd_read32(regs::gicd_pidr2());
    let rev = (pidr2 >> regs::GICD_PIDR2_ARCHREV_SHIFT) & regs::GICD_PIDR2_ARCHREV_MASK;
    if rev != GICV3 && rev != GICV4 {
        return Err(Status::NOT_FOUND);
    }

    // Compute the stride of the redistributor registers.
    // Override what was passed in from the bootloader, since this is the truth based on the GIC
    // revision.
    // TODO: remove the gicr_stride variable passed in from bootloaders
    if rev == GICV3 {
        GICR_STRIDE.store(0x20000, Ordering::Relaxed);
    } else if rev == GICV4 {
        GICR_STRIDE.store(0x40000, Ordering::Relaxed);
    }
    let gicr_stride = GICR_STRIDE.load(Ordering::Relaxed);

    // map in the redistributor registers
    let mapped_cpus = max_num_cpus();
    let redistributer_size = mapped_cpus as usize * gicr_stride as usize;
    let gicr_base_phys = gic_mmio_phys + gicr_offset;
    // SAFETY: Uncached-device is appropriate for all mappings of the redistributor registers, and
    // creating a read-write kernel mapping of them is sound.
    let gicr = unsafe {
        map_region(gicr_base_phys, redistributer_size, &const { NameArray::from_bytes(b"gicr") })
    };
    let gicr_base = match gicr {
        Ok(ptr) => ptr,
        Err(status) => {
            kprint!("GICv3: failed to map redistributor registers");
            return Err(status);
        }
    };
    GICR_BASE.store(gicr_base.cast::<u32>(), Ordering::Relaxed);

    let gicd_base_phys = gic_mmio_phys + gicd_offset;
    let gits_phys = GITS_PHYS.load(Ordering::Relaxed);
    let gicr_count = count_gicr_frames(MAX_GICR_FRAMES, |i| {
        if i < u64::from(mapped_cpus) {
            Some(gicr_read64(i as cpu_num_t, regs::gicr_typer()))
        } else {
            // Trailing redistributor frames beyond `max_num_cpus()` are not covered by
            // `GICR_BASE`. Probe one `RD_base` frame at a time and stop on `GICR_TYPER.Last`,
            // an invalid `GICR_PIDR2`, or an overlap with GICD/GITS.
            let Some(frame_phys) =
                gicr_probe_frame_phys(gicr_base_phys, gicr_stride, i, gicd_base_phys, gits_phys)
            else {
                dprintf!(
                    INFO,
                    "GICv3: stopping GICR probe at frame {}: overflow or GICD/GITS overlap\n",
                    i
                );
                return None;
            };
            // SAFETY: By `count_gicr_frames`'s safety-usable invariant, `i >= mapped_cpus > 0` is
            // only reached after observing `GICR_TYPER.Last == 0` on frame `i - 1`. By
            // `gicr_probe_frame_phys`'s safety-usable invariant, `[frame_phys, frame_phys +
            // gicr_stride)` does not overflow or overlap GICD/GITS, and `frame_phys` is 64
            // KiB-aligned because `gicr_base_phys` (from platform handoff) and `gicr_stride`
            // (`0x20000` or `0x40000`) are 64 KiB-aligned. Per Arm GICv3 (`IHI 0069H`),
            // `GICR_TYPER.Last == 0` indicates another contiguous redistributor `RD_base` aperture
            // follows, so `[frame_phys, frame_phys + GICR_RD_BASE_SIZE)` is device MMIO compatible
            // with `ARCH_MMU_FLAG_UNCACHED_DEVICE` across all mappings where read-only volatile
            // reads of `GICR_PIDR2` and `GICR_TYPER` never trap.
            unsafe { probe_gicr_typer(frame_phys) }
        }
    });
    GICR_COUNT.store(gicr_count, Ordering::Relaxed);
    if gicr_count > u64::from(mapped_cpus) {
        dprintf!(
            INFO,
            "GICv3: discovered {} redistributor frames ({} CPUs in topology)\n",
            gicr_count,
            mapped_cpus
        );
    }
    dprintf!(
        SPEW,
        "GICv3: redistributor mmio region [{:#x}, {:#x}), {} hw frames\n",
        gicr_base as usize,
        gicr_base as usize + redistributer_size,
        gicr_count
    );

    let typer = gicd_read32(regs::gicd_typer());
    // Per Arm GICv3 (`IHI 0069H` §2.2.1, §12.8 Table 12-25, and §12.9.38), valid SPI INTIDs stop
    // at 1019 (`1020..=1023` are special INTIDs, and `GICD_IPRIORITYR[255]` /
    // `GICD_IROUTER[1020..=1023]` are RESERVED).
    let gic_max_int = gic_max_int_from_typer(typer);
    GIC_MAX_INT.store(gic_max_int, Ordering::Relaxed);
    MBIS_SUPPORTED.store(gicd_typer_has_mbis(typer), Ordering::Relaxed);

    kprintln!("GICv3 detected: rev {}, max interrupts {}, TYPER {:#x}", rev, gic_max_int, typer);

    // Disable distributor forwarding without clearing `ARE_NS`/`ARE` (`1 -> 0` is UNPREDICTABLE
    // per Arm GICv3 `IHI 0069H` §2.3.3 and §12.9.4).
    let ctlr_disabled = gicd_ctlr_disable_value(gicd_read32(regs::gicd_ctlr()));
    gicd_write32(regs::gicd_ctlr(), ctlr_disabled);
    gicd_wait_for_rwp();
    isb();

    // Ensure affinity routing (`ARE_NS` in Non-secure `DS == 0` / `ARE` in `DS == 1`) is enabled
    // before touching `GICD_IGRPMODR`/`GICD_IROUTER` or enabling Group 1 forwarding. Per `IHI
    // 0069H` §2.3.3 and §12.9.4, `ARE` `0 -> 1` requires group enables to already be 0 (`RWP ==
    // 0`), and remaining bits in a write that changes `ARE` use the pre-write layout.
    let ctlr_are = gicd_ctlr_are_value(ctlr_disabled);
    if (ctlr_disabled & regs::GICD_CTLR_ARE_NS) == 0 {
        gicd_write32(regs::gicd_ctlr(), ctlr_are);
        gicd_wait_for_rwp();
        let ctlr_after = gicd_read32(regs::gicd_ctlr());
        debug_assert!((ctlr_after & regs::GICD_CTLR_ARE_NS) != 0);
    }

    // distributor config: mask and clear all spis, set group 1.
    let mut i = 32;
    while i < gic_max_int {
        gicd_write32(regs::gicd_icenabler(i / 32), !0);
        gicd_write32(regs::gicd_icpendr(i / 32), !0);
        gicd_write32(regs::gicd_igroupr(i / 32), !0);
        gicd_write32(regs::gicd_igrpmodr(i / 32), 0);
        i += 32;
    }
    gicd_wait_for_rwp();

    // Configure default unmasked priority (`0xa0`) for all SPIs, matching `gicr_ipriorityr` in
    // `gic_init_percpu_early`. Per `IHI 0069H` §12.9.20 `GICD_IPRIORITYR<n>` resets to `0`, which
    // places Non-secure Group 1 SPIs in the Secure priority half (`bit[7] == 0`, discouraged by
    // §4.8.7 when `DS == 0`), and prior boot firmware can leave SPIs at an arbitrary or masked
    // priority (such as `0xff`, masked by `ICC_PMR_EL1 = 0xff` per §4.8.6).
    for n in (32 / 4)..(gic_max_int / 4) {
        gicd_write32(regs::gicd_ipriorityr(n), DEFAULT_IRQ_PRIORITY_WORD);
    }

    // Initialize all SPI trigger modes to level-sensitive (`0`) while the distributor is disabled,
    // avoiding stale firmware configuration (`IHI 0069H` §12.9.10). Any SPI hardwired as
    // edge-triggered ignores writes and still reads back as edge-triggered in `Gicv3::config`.
    let mut i = 32;
    while i < gic_max_int {
        gicd_write32(regs::gicd_icfgr(i / 16), 0);
        i += 16;
    }

    // ensure we're running on cpu 0
    debug_assert!(curr_cpu_num() == BOOT_CPU_ID);

    // Route all SPIs to CPU 0 (`IRM == 0` specific-PE mode) after enabling affinity routing and
    // configuring interrupt groups, before enabling Group 1 forwarding. Per `IHI 0069H` §12.9.38,
    // `GICD_TYPER.CPUNumber` (`[7:5]`) reports legacy non-ARE PEs minus 1 and reads `0b000` when
    // `ARE == 0` is unsupported (or for 1 PE), while `GICD_IROUTER<n>` resets/transitions to
    // `UNKNOWN` when `ARE` is enabled or interrupt group changes (§12.9.22), so write all SPIs
    // unconditionally and mask to affinity fields defensively.
    let boot_cpu_aff = spi_irouter_value(cpu_num_to_mpidr(BOOT_CPU_ID));
    for i in 32..gic_max_int {
        gicd_write64(regs::gicd_irouter(i), boot_cpu_aff);
    }

    // Enable affinity-routed Group 1 interrupts at the distributor (`EnableGrp1A` / `EnableGrp1`),
    // without setting bit 0 (`RES0` in Non-secure `DS == 0` / `EnableGrp0` in `DS == 1`).
    gicd_write32(regs::gicd_ctlr(), gicd_ctlr_enable_g1a_value(ctlr_are));
    gicd_wait_for_rwp();

    GICV3_DRIVER.init_percpu_early();

    gic_init_its(typer);

    device_memory_barrier();
    isb();

    Ok(())
}

/// Extracts the AFF3, AFF2, and AFF1 fields out of a mpidr and formats them according to the
/// ICC_SGI1R register.
fn mpidr_aff_mask_to_sgir_mask(mpidr: u64) -> u64 {
    type Mpidr = MultiprocessorAffinityRegister;
    let mut mask = ((mpidr & Mpidr::AFF3_MASK) >> Mpidr::AFF3_SHIFT) << 48;
    mask |= ((mpidr & Mpidr::AFF2_MASK) >> Mpidr::AFF2_SHIFT) << 32;
    mask |= ((mpidr & Mpidr::AFF1_MASK) >> Mpidr::AFF1_SHIFT) << 16;
    mask
}

/// Sends a pending IPI for the AFF3-1 cluster we've been accumulating a mask for.
fn send_sgi_for_cluster(irq: u32, aff321: u64, aff0_mask: u64) {
    if aff0_mask != 0 {
        debug_assert!((aff0_mask & 0xffff) == aff0_mask);
        let sgi1r = (((irq & 0xf) as u64) << 24) | mpidr_aff_mask_to_sgir_mask(aff321) | aff0_mask;
        regs::write_sgi1r(sgi1r);
    }
}

fn arm_gic_sgi(irq: u32, flags: u32, cpu_mask: cpu_mask_t) -> Result<(), Status> {
    ltracef!("irq {}, flags {}, cpu_mask {:#x}\n", irq, flags, cpu_mask);

    if flags != ARM_GIC_SGI_FLAG_NS {
        return Err(Status::INVALID_ARGS);
    }

    if irq >= 16 {
        return Err(Status::INVALID_ARGS);
    }

    thread_memory_barrier();

    let mut cpu_mask = cpu_mask;
    let mut curr_aff321: u64 = 0; // Current AFF3-1 we're dealing with.
    let mut aff0_mask: u64 = 0; // 16 bit mask of the AFF0 we're accumulating.

    let mut cpu: cpu_num_t = 0;
    while cpu_mask != 0 && cpu < max_num_cpus() {
        type Mpidr = MultiprocessorAffinityRegister;
        let mpidr = cpu_num_to_mpidr(cpu);
        let aff321 = mpidr & (Mpidr::AFF3_MASK | Mpidr::AFF2_MASK | Mpidr::AFF1_MASK);
        let aff0 = mpidr & Mpidr::AFF0_MASK;

        // Without the RS field set, we can only deal with the first
        // 16 cpus within a single cluster.
        debug_assert!(aff0 < 16);

        if aff321 != curr_aff321 {
            // AFF3-1 has changed, see if we need to fire a pending IPI
            send_sgi_for_cluster(irq, curr_aff321, aff0_mask);
            curr_aff321 = aff321;
            aff0_mask = 0;
        }

        // This cpu is within the current aff mask we're looking at, accumulate.
        if (cpu_mask & (1u32 << cpu)) != 0 {
            cpu_mask &= !(1u32 << cpu);
            aff0_mask |= 1u64 << aff0;
        }

        cpu += 1;
    }

    // Fire any leftover accumulated mask.
    send_sgi_for_cluster(irq, curr_aff321, aff0_mask);

    Ok(())
}

fn arm_ipi_halt_handler() {
    ltracef!("cpu {}\n", curr_cpu_num());

    disable_ints();
    loop {
        wfi();
    }
}

/// How `gic_init_percpu_early` initializes the calling CPU's interrupt state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PercpuInit {
    /// The CPU is booting (or being brought back online after being taken offline).
    Boot,
    /// The CPU is resuming from a suspend, possibly one that powered it down (see `suspend_cpu`).
    Resume,
}

/// Performs early per-CPU initialization of the redistributor and CPU interface.
///
/// When resuming, care is taken not to discard interrupts that became pending while the CPU was
/// suspended (or that were already pending when it suspended), such as an IPI that woke it.
/// Dropping a pending IPI could, for example, leave an mp_sync_exec caller waiting indefinitely.
/// Whether or not the redistributor retained its state while the CPU was powered down is up to the
/// hardware.  If it was retained, pending interrupts are still pending.  If it was not, the
/// redistributor was reset, so there are no pending SGIs or PPIs to clear, and LPI pending state,
/// which lives in memory, is preserved (see `gic_init_percpu_lpi`).
fn gic_init_percpu_early(init: PercpuInit) {
    let cpu = curr_cpu_num();

    // wake up the redistributor
    gic_redistributor_sleep(false);

    // redistributer config: configure sgi/ppi as non-secure group 1.
    gicr_write32(cpu, regs::gicr_igroupr0(), !0);
    gicr_write32(cpu, regs::gicr_igrpmod0(), 0);
    gicr_wait_for_rwp(cpu);

    // redistributer config: mask sgi/ppi, and when booting, clear any that are pending.
    gicr_write32(cpu, regs::gicr_icenabler0(), 0xffffffff);
    if init == PercpuInit::Boot {
        gicr_write32(cpu, regs::gicr_icpendr0(), !0);
    }
    gicr_wait_for_rwp(cpu);

    // redistributor config: configure default unmasked priority (0xa0) for SGIs and PPIs.
    for n in 0..8 {
        gicr_write32(cpu, regs::gicr_ipriorityr(n), DEFAULT_IRQ_PRIORITY_WORD);
    }

    gic_init_percpu_lpi(cpu, init);

    // enable system register interface
    if !regs::read_sre() {
        regs::write_sre_enable();
        let sre = regs::read_sre();
        debug_assert!(sre);
    }

    // set priority threshold to max.
    regs::write_pmr(0xff);

    // enable group 1 interrupts.
    regs::write_igrpen(1);

    // Ensure the virtual CPU interface is disabled when running at EL2.
    if libarch::arm64::CURRENT_EL.read().el() >= 2 {
        regs::write_ich_hcr(0);
    }
}

/// Returns true if any SPIs are enabled on the calling CPU.
fn is_spi_enabled() -> bool {
    debug_assert!(ints_disabled());

    let cpu_num = curr_cpu_num();
    let mpidr = cpu_num_to_mpidr(cpu_num);
    let aff_mask = mpidr & ARM64_MPIDR_MASK;

    // Check each SPI to see if it's routed to this CPU and enabled.
    for i in 32..GIC_MAX_INT.load(Ordering::Relaxed) {
        let router = gicd_read64(regs::gicd_irouter(i));
        if (router & ARM64_MPIDR_MASK) == aff_mask {
            let reg_n = i / 32;
            let bit_n = 1u32 << (i % 32);
            if (gicd_read32(regs::gicd_isenabler(reg_n)) & bit_n) != 0 {
                return true;
            }
        }
    }

    false
}

/// The ARM Generic Interrupt Controller v3 (and v4) driver.
struct Gicv3;

static GICV3_DRIVER: Gicv3 = Gicv3;

impl InterruptControllerOps for Gicv3 {
    fn mask(&self, vector: InterruptVector) -> Result<(), Status> {
        ltracef!("vector {}\n", vector.0);

        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        gic_set_enable(vector.0, false);

        Ok(())
    }

    fn unmask(&self, vector: InterruptVector) -> Result<(), Status> {
        ltracef!("vector {}\n", vector.0);

        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        gic_set_enable(vector.0, true);

        Ok(())
    }

    fn deactivate(&self, vector: InterruptVector) -> Result<(), Status> {
        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        let reg = 1u32 << (vector.0 % 32);
        if vector.0 < 32 {
            let _irqd = InterruptDisableGuard::new();
            gicr_write32(curr_cpu_num(), regs::gicr_icactiver0(), reg);
        } else {
            gicd_write32(regs::gicd_icactiver(vector.0 / 32), reg);
        }

        Ok(())
    }

    fn configure(
        &self,
        vector: InterruptVector,
        tm: InterruptTriggerMode,
        pol: InterruptPolarity,
    ) -> Result<(), Status> {
        ltracef!("vector {}, trigger mode {}, polarity {}\n", vector.0, tm.string(), pol.string());

        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        if vector.0 < 16 && (reserved_user_sgis() & (1u32 << vector.0)) == 0 {
            return Err(Status::INVALID_ARGS);
        }

        if pol != InterruptPolarity::High {
            // TODO: polarity should actually be configure through a GPIO controller
            return Err(Status::NOT_SUPPORTED);
        }

        if vector.0 < 16 {
            // SGIs are fixed edge-triggered in GICv3 hardware.
            if tm != InterruptTriggerMode::Edge {
                return Err(Status::NOT_SUPPORTED);
            }
            let clear_mask = 1u32 << vector.0;
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let state = unsafe { SGI_STATE.get(guard.token()) };
            if (state.enabled_sgis & clear_mask) == 0 {
                let active_cpus = state.active_cpus;
                for cpu in 0..max_num_cpus() {
                    if (active_cpus & cpu_num_to_mask(cpu)) != 0 {
                        gicr_write32(cpu, regs::gicr_icpendr0(), clear_mask);
                    }
                }
            }
            return Ok(());
        }

        {
            ksync::lock!(GicIcfgrLock::lock());
            let reg = vector.0 / 16;
            let mask = 0x2u32 << ((vector.0 % 16) * 2);
            let mut val = gicd_read32(regs::gicd_icfgr(reg));
            if tm == InterruptTriggerMode::Edge {
                val |= mask;
            } else {
                val &= !mask;
            }
            gicd_write32(regs::gicd_icfgr(reg), val);
        }

        let clear_reg = vector.0 / 32;
        let clear_mask = 1u32 << (vector.0 % 32);
        gicd_write32(regs::gicd_icpendr(clear_reg), clear_mask);

        Ok(())
    }

    fn config(
        &self,
        vector: InterruptVector,
    ) -> Result<(InterruptTriggerMode, InterruptPolarity), Status> {
        ltracef!("vector {}\n", vector.0);

        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        let tm = if vector.0 < 16 {
            // SGIs are architecturally edge-triggered (`IHI 0069H` §12.11.12).
            InterruptTriggerMode::Edge
        } else if vector.0 < 32 {
            // PPIs are banked per-CPU in `GICR_ICFGR1`.
            let _irqd = InterruptDisableGuard::new();
            let icfgr = gicr_read32(curr_cpu_num(), regs::gicr_icfgr1());
            gic_icfgr_trigger_mode(icfgr, vector.0)
        } else {
            let icfgr = gicd_read32(regs::gicd_icfgr(vector.0 / 16));
            gic_icfgr_trigger_mode(icfgr, vector.0)
        };

        Ok((tm, InterruptPolarity::High))
    }

    fn set_affinity(&self, vector: InterruptVector, mask: cpu_mask_t) -> Result<(), Status> {
        ltracef!("vector {}, mask {:#x}\n", vector.0, mask);

        // Don't complain if we are asked to set affinity for the boot CPU, this is
        // what we always do by default.
        if mask == cpu_num_to_mask(BOOT_CPU_ID) {
            return Ok(());
        }

        Err(Status::NOT_SUPPORTED)
    }

    fn is_valid(&self, vector: InterruptVector, flags: u32) -> bool {
        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return false;
        }

        if vector.0 < 16 {
            // INTIDs 0-7 (plus `MpIpi::Generic..=MpIpi::Halt` at `IPI_BASE`) are reserved for
            // kernel IPIs. Non-kernel SGIs (8-15) are allowed for userspace only if explicitly
            // reserved in `GIC_RESERVED_SGIS` and not colliding with `IPI_BASE`.
            if (flags & INTERRUPT_VALID_KERNEL) != 0 {
                return (kernel_ipi_sgi_mask() & (1u32 << vector.0)) != 0;
            }
            return (reserved_user_sgis() & (1u32 << vector.0)) != 0;
        }

        true
    }

    fn base_vector(&self) -> InterruptVector {
        // INTIDs 0-7 are reserved for kernel IPIs.
        // INTIDs 8-15 are non-kernel SGIs available for platform and driver doorbells.
        InterruptVector(8)
    }

    fn max_vector(&self) -> InterruptVector {
        InterruptVector(GIC_MAX_INT.load(Ordering::Relaxed))
    }

    fn remap(&self, vector: InterruptVector) -> InterruptVector {
        ltracef!("vector {}\n", vector.0);
        vector
    }

    fn send_ipi(&self, target: cpu_mask_t, ipi: MpIpi) -> Result<(), Status> {
        let gic_ipi_num = ipi as u32 + IPI_BASE.load(Ordering::Relaxed);

        // filter out targets outside of the range of cpus we care about
        let target = target & (((1u64 << max_num_cpus()) - 1) as cpu_mask_t);
        if target != 0 {
            ltracef!("target {:#x}, gic_ipi {}\n", target, gic_ipi_num);
            let _ = arm_gic_sgi(gic_ipi_num, ARM_GIC_SGI_FLAG_NS, target);
        }

        Ok(())
    }

    fn init_percpu_early(&self) {
        gic_init_percpu_early(PercpuInit::Boot);
    }

    fn init_percpu(&self) {
        crate::kernel::mp::set_curr_cpu_online();
        let ipi_base = IPI_BASE.load(Ordering::Relaxed);
        let _ = self.unmask(InterruptVector(MpIpi::Generic as u32 + ipi_base));
        let _ = self.unmask(InterruptVector(MpIpi::Reschedule as u32 + ipi_base));
        let _ = self.unmask(InterruptVector(MpIpi::Interrupt as u32 + ipi_base));
        let _ = self.unmask(InterruptVector(MpIpi::Halt as u32 + ipi_base));

        // Unmask any non-kernel SGIs (8-15) that have been enabled by userspace/platform drivers.
        // Local redistributor priority (GICR_IPRIORITYR) was already blanketed with 0xa0a0a0a0
        // in `gic_init_percpu_early`.
        let cpu = curr_cpu_num();
        ksync::lock!(let mut guard = GicSgiLock::lock());
        // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
        let state = unsafe { SGI_STATE.get_mut(guard.as_mut().token_mut()) };
        if state.enabled_sgis != 0 {
            gicr_write32(cpu, regs::gicr_isenabler0(), state.enabled_sgis);
            gicr_wait_for_rwp(cpu);
        }
        state.active_cpus |= cpu_num_to_mask(cpu);
    }

    fn handle_irq(&self, frame: &mut Iframe) {
        // ICC_IAR1_EL1 returns a 24-bit INTID in bits [23:0]:
        //   0..15:                SGIs
        //   16..31:               PPIs
        //   32..1019 (0x3fb):     SPIs
        //   1020..1023 (0x3fc..0x3ff): Special / spurious INTIDs
        //   8192+ (LPI_BASE+):    LPIs
        let iar = regs::read_iar();
        let vector = iar & 0xffffff;

        ltracef_level!(2, "iar {:#x}, vector {}\n", iar, vector);

        // Ignore architectural special/spurious INTIDs (1020..1023) without masking
        // out LPIs (INTID >= 8192). Special INTIDs must not be written to EOIR.
        if (0x3fc..=0x3ff).contains(&vector) {
            return;
        }

        // tracking external hardware irqs in this variable
        if vector >= 32 {
            crate::kernel::stats::inc_interrupts();
        }

        let _trace = crate::ktrace::cpu_begin_scope!("kernel:irq", "irq", "irq #" => vector);

        ltracef_level!(
            2,
            "iar {:#x} cpu {} currthread {:p} vector {} pc {:#x}\n",
            iar,
            curr_cpu_num(),
            crate::kernel::thread::current_get(),
            vector,
            frame.elr
        );

        // Deliver LPIs (INTID >= 8192) via the ITS LPI handler table, and
        // SGIs/PPIs/SPIs via the standard pdev interrupt table.
        if vector >= LPI_BASE {
            let idx = vector - LPI_BASE;
            if idx < MAX_LPIS {
                ksync::lock!(
                    let guard =
                        GicLpiHandlerLock::lock_policy::<crate::ksync_kernel::NoIrqSavePolicy>()
                );
                // SAFETY: `guard` holds `GicLpiHandlerLock`, which guards `LPI_HANDLERS`.
                let handler = unsafe { LPI_HANDLERS.get(guard.token()) }[idx as usize];
                if handler.present() {
                    handler.invoke();
                }
            }
        } else if (vector as usize) < MAX_INTERRUPTS {
            // INTIDs 1024..8191 are reserved or belong to the GICv3.1 extended SPI/PPI ranges,
            // which this driver never enables, and have no slot in the pdev table.
            // SAFETY: `vector` was checked to be less than `MAX_INTERRUPTS` just above.
            unsafe {
                pdev_invoke_int_if_present(InterruptVector(vector));
            }
        }
        regs::write_eoir(vector);

        ltracef_level!(2, "cpu {} exit\n", curr_cpu_num());
    }

    fn shutdown(&self) {
        // Disable distributor interrupt forwarding without clearing `ARE_NS`/`ARE`
        // (`1 -> 0` is UNPREDICTABLE per Arm GICv3 `IHI 0069H` §2.3.3 and §12.9.4).
        let ctlr_disabled = gicd_ctlr_disable_value(gicd_read32(regs::gicd_ctlr()));
        gicd_write32(regs::gicd_ctlr(), ctlr_disabled);
        gicd_wait_for_rwp();
    }

    fn shutdown_cpu(&self) {
        debug_assert!(ints_disabled());

        // If we're running on a secondary CPU there's a good chance this CPU will be powered off
        // shortly (PSCI_CPU_OFF).  Sending an interrupt to a CPU that's been powered off may result
        // in an "erronerous state" (see Power State Coordination Interface (PSCI) System Software
        // on ARM specification, 5.5.2).  So before we shutdown the GIC, make sure we've
        // migrated/disabled any and all SPIs targeted at this CPU.
        //
        // PPIs are not checked.  A CPU that is powered off with its state kept (see
        // `platform_suspend_off_cpu`) may still have per-CPU PPIs enabled by other subsystems
        // (e.g. the hypervisor's maintenance interrupt).  They are masked below, and `resume_cpu`
        // enables them again.
        //
        // Note, we don't perform this check on the boot CPU because we don't call PSCI_CPU_OFF on
        // the boot CPU, and we likely still have SPIs targeting the boot CPU.
        debug_assert!(curr_cpu_num() == BOOT_CPU_ID || !is_spi_enabled());
        // TODO(maniscalco): If/when we start using LPIs, make sure none are targeted at this CPU.

        // Remove from active SGI redistributor mask before disabling/putting redistributor to
        // sleep so concurrent `gic_set_enable` calls do not access a sleeping redistributor.
        {
            let cpu = curr_cpu_num();
            ksync::lock!(let mut guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            unsafe { SGI_STATE.get_mut(guard.as_mut().token_mut()) }.active_cpus &=
                !cpu_num_to_mask(cpu);
        }

        // Disable group 1 interrupts at the CPU interface.
        regs::write_igrpen(0);

        // Mask and clear all SGIs and PPIs at the redistributor.
        //
        // Once the PE is marked asleep (below, or by firmware during PSCI CPU_OFF if GICR_WAKER is
        // not writable from here), any interrupt that is both enabled and pending at its
        // redistributor causes the redistributor to assert a wake request to the power controller,
        // which can prevent the CPU's power domain (and thus the cluster or the system) from
        // powering down.  The IPI SGIs are still enabled at this point, and an IPI may have arrived
        // after this CPU disabled interrupts (e.g. a reschedule IPI sent while it was going
        // offline), leaving it pending.  An IPI may even be sent after this CPU has powered off,
        // by a sender that saw it online just before it went offline.  PPIs may also still be
        // enabled (see above), so mask them too.
        //
        // What matters is that the mask has taken effect before the PE is marked asleep, so wait
        // for it.  An interrupt arriving afterwards is left pending but masked, which is harmless.
        // Clearing any pending state is not strictly necessary, but ensures nothing is left pending
        // across power off.
        //
        // Masking and clearing here cannot cause a lost wakeup:
        //
        // * This CPU will not handle another interrupt before it is powered off.  It has already
        //   disabled interrupts and group 1 at its CPU interface (above).  So any interrupt pending
        //   here, or arriving later, would go unhandled regardless.  If the attempt to power off
        //   fails, the caller reinitializes the interrupt state with `resume_cpu`.
        //
        // * Nothing depends on this CPU handling such an interrupt.  It is already offline (see
        //   `mp::set_curr_cpu_offline` in `mp::unplug_current_cpu` and in
        //   `platform_suspend_off_cpu`), so any `mp::sync_exec` tasks still queued for it were
        //   drained when it was marked offline (and no new ones are queued for offline CPUs).
        //   IPIs may still be sent to an offline CPU (e.g. by `mp::interrupt` or a late
        //   `mp::sync_exec` IPI), but they have no work to do there.  An unplugged CPU is also
        //   inactive, with its unpinned threads migrated away.  A CPU powered off with its state
        //   kept stays active and keeps its threads, so a reschedule IPI for it can be dropped
        //   here; whoever resumes it must make it look at its run queue again.
        //
        // * A powered off CPU is brought back by PSCI CPU_ON, not by an interrupt.  When it comes
        //   back, `init_percpu_early` masks all SGIs and PPIs anyway (both when booting and in
        //   `resume_cpu`), and then `init_percpu` marks the CPU online and unmasks the IPI SGIs.
        //   Unmasking does not clear pending state, so an IPI sent once the CPU is marked online
        //   but before the IPI SGIs are unmasked is still delivered.
        //
        // * This function is only called on secondary CPUs that are about to be powered off (the
        //   boot CPU never is).  Suspending a CPU, which must remain wakeable by interrupts, uses
        //   suspend_cpu, which masks nothing.
        //
        // Nor can the mask be lost in a way that matters.  It only needs to hold while this CPU is
        // powered off, after which init_percpu_early reinitializes the redistributor, and it is
        // reapplied every time the CPU is powered off (e.g. at the start of every system suspend).
        // Preserving redistributor state while the CPU is powered off, including across a system
        // suspend, is up to the hardware and firmware, as it is for all other GIC state.
        //
        // Note that Secure SGIs and PPIs cannot be masked from here; masking those is up to
        // firmware.
        //
        // Like `suspend_cpu`, first save which SGIs and PPIs are enabled, so that `resume_cpu` can
        // enable them again if this CPU is powered back on (or fails to power off) with its state
        // kept.  A CPU that is unplugged and later booted from scratch never reads the saved value.
        let cpu = curr_cpu_num();
        let enables = gicr_read32(cpu, regs::gicr_isenabler0()) & !reserved_user_sgis();
        SAVED_SGI_PPI_ENABLES[cpu as usize].store(enables, Ordering::Relaxed);
        gicr_write32(cpu, regs::gicr_icenabler0(), !0);
        gicr_wait_for_rwp(cpu);
        gicr_write32(cpu, regs::gicr_icpendr0(), !0);

        // Mark the PE as offline. This will keep the redistributor from routing
        // interrupts and for any interrupts targeting it, trigger a wake-request to
        // the power controller.
        gic_redistributor_sleep(true);
    }

    fn suspend_cpu(&self) -> Result<(), Status> {
        debug_assert!(ints_disabled());

        let cpu = curr_cpu_num();
        {
            ksync::lock!(let mut guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            unsafe { SGI_STATE.get_mut(guard.as_mut().token_mut()) }.active_cpus &=
                !cpu_num_to_mask(cpu);
        }

        // |resume_cpu| reinitializes this CPU's redistributor, which masks all SGIs and PPIs (see
        // |gic_init_percpu_early|).  Save which ones are enabled so that |resume_cpu| can restore
        // them.  Otherwise, per-CPU interrupts enabled outside of this driver (e.g. the
        // hypervisor's maintenance interrupt) would be left masked after resuming.
        // Reserved non-kernel SGIs are excluded because their authoritative enable state is
        // tracked globally in `SGI_STATE` and restored by `init_percpu`.
        let enables = gicr_read32(cpu, regs::gicr_isenabler0()) & !reserved_user_sgis();
        SAVED_SGI_PPI_ENABLES[cpu as usize].store(enables, Ordering::Relaxed);

        gic_redistributor_sleep(true);

        Ok(())
    }

    fn resume_cpu(&self) -> Result<(), Status> {
        // Unlike `init_percpu_early`, preserve any pending interrupts (see
        // `gic_init_percpu_early`).
        gic_init_percpu_early(PercpuInit::Resume);
        self.init_percpu();

        // Restore the SGI/PPI enable state saved by `suspend_cpu` or `shutdown_cpu`.
        // GICR_ISENABLER0 is write-1-to-set, so this only enables, and writing zero is a no-op.
        let cpu = curr_cpu_num();
        let saved = SAVED_SGI_PPI_ENABLES[cpu as usize].swap(0, Ordering::Relaxed);
        gicr_write32(cpu, regs::gicr_isenabler0(), saved);

        Ok(())
    }

    fn msi_is_supported(&self) -> bool {
        ITS_ENABLED.load(Ordering::Relaxed)
    }

    fn msi_supports_masking(&self) -> bool {
        ITS_ENABLED.load(Ordering::Relaxed)
    }

    fn msi_mask_unmask(&self, block: &MsiBlock, msi_id: u32, mask: bool) {
        debug_assert!(block.allocated);
        debug_assert!(msi_id < block.num_irq);
        let lpi_id = block.base_irq_id + msi_id;
        debug_assert!((LPI_BASE..LPI_BASE + MAX_LPIS).contains(&lpi_id));
        let idx = lpi_id - LPI_BASE;

        ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
        gic_lpi_set_enable_locked(guard.as_mut().token_mut(), idx, !mask);
    }

    fn msi_alloc_block(
        &self,
        requested_irqs: u32,
        can_target_64bit: bool,
        _is_msix: bool,
        out_block: &mut MsiBlock,
    ) -> Result<(), Status> {
        if out_block.allocated {
            return Err(Status::BAD_STATE);
        }
        if !ITS_ENABLED.load(Ordering::Relaxed) {
            return Err(Status::NOT_SUPPORTED);
        }
        if requested_irqs == 0 || requested_irqs > MAX_MSI_IRQS as u32 {
            return Err(Status::INVALID_ARGS);
        }

        let doorbell = GITS_PHYS.load(Ordering::Relaxed) + regs::GITS_TRANSLATER_OFFSET;
        let is_32bit = (doorbell >> 32) == 0;
        if !can_target_64bit && !is_32bit {
            return Err(Status::NOT_SUPPORTED);
        }

        // Round up to the power-of-two range size the allocator hands out.
        let alloc_size = requested_irqs.next_power_of_two();
        let alloc_start = LPI_ALLOC.allocate_range(alloc_size)?;

        {
            ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
            let token = guard.as_mut().token_mut();
            for i in 0..alloc_size {
                let idx = alloc_start + i;
                // SAFETY: `token` proves that `GicItsLock`, the singleton lock that guards
                // `ITS_STATE`, is held.
                if !unsafe { ITS_STATE.get(token) }.lpi_mapped[idx as usize] {
                    for slot in 0..MAX_ITS_PCI_SLOTS {
                        gic_its_cmd(
                            token,
                            GITS_CMD_MAPTI | (((slot << 3) as u64) << 32),
                            idx as u64 | (((LPI_BASE + idx) as u64) << 32),
                            0,
                            false,
                        );
                    }
                    // SAFETY: As above.
                    unsafe { ITS_STATE.get_mut(token) }.lpi_mapped[idx as usize] = true;
                }
                gic_lpi_set_enable_locked(token, idx, true);
            }
        }

        out_block.is_32bit = is_32bit;
        out_block.base_irq_id = LPI_BASE + alloc_start;
        out_block.num_irq = alloc_size;
        out_block.tgt_addr = doorbell;
        out_block.tgt_data = alloc_start;
        out_block.allocated = true;
        Ok(())
    }

    fn msi_free_block(&self, block: &mut MsiBlock) {
        debug_assert!(block.allocated);
        debug_assert!(
            block.base_irq_id >= LPI_BASE
                && block.base_irq_id + block.num_irq <= LPI_BASE + MAX_LPIS
        );

        let alloc_start = block.base_irq_id - LPI_BASE;
        let range = alloc_start as usize..(alloc_start + block.num_irq) as usize;
        {
            ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
            let token = guard.as_mut().token_mut();
            for idx in range.clone() {
                gic_lpi_set_enable_locked(token, idx as u32, false);
            }
        }
        {
            ksync::lock!(let mut guard = GicLpiHandlerLock::lock());
            // SAFETY: `guard` holds `GicLpiHandlerLock`, which guards `LPI_HANDLERS`.
            let handlers = unsafe { LPI_HANDLERS.get_mut(guard.as_mut().token_mut()) };
            handlers[range].fill(InterruptHandler::DEFAULT);
        }

        LPI_ALLOC.free_range(alloc_start, block.num_irq);
        *block = MsiBlock::default();
    }

    fn msi_register_handler(&self, block: &MsiBlock, msi_id: u32, handler: InterruptHandler) {
        debug_assert!(block.allocated);
        debug_assert!(msi_id < block.num_irq);
        let lpi_id = block.base_irq_id + msi_id;
        debug_assert!((LPI_BASE..LPI_BASE + MAX_LPIS).contains(&lpi_id));
        let idx = lpi_id - LPI_BASE;

        // Replacing a handler waits for any call of the old one in flight. This doesn't rely on
        // the enable state: `msi_alloc_block` enables the whole block, and the IRQ path only EOIs
        // an LPI with no handler.
        if !handler.present() {
            ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
            gic_lpi_set_enable_locked(guard.as_mut().token_mut(), idx, false);
        }
        {
            ksync::lock!(let mut guard = GicLpiHandlerLock::lock());
            // SAFETY: `guard` holds `GicLpiHandlerLock`, which guards `LPI_HANDLERS`.
            let handlers = unsafe { LPI_HANDLERS.get_mut(guard.as_mut().token_mut()) };
            handlers[idx as usize] = handler;
        }
        if handler.present() {
            ksync::lock!(let mut guard = GicItsLock::lock(source_tag!()));
            gic_lpi_set_enable_locked(guard.as_mut().token_mut(), idx, true);
        }
    }

    fn msi_setspi_doorbell_paddr(&self) -> Option<PAddr> {
        gicd_setspi_nsr_paddr(
            MBIS_SUPPORTED.load(Ordering::Relaxed),
            GIC_MMIO_PHYS.load(Ordering::Relaxed),
            GICD_OFFSET.load(Ordering::Relaxed),
        )
    }

    fn status(&self, vector: InterruptVector) -> Result<(bool, bool), Status> {
        if vector.0 >= GIC_MAX_INT.load(Ordering::Relaxed) {
            return Err(Status::INVALID_ARGS);
        }

        let reg = vector.0 / 32;
        let mask = 1u32 << (vector.0 % 32);
        let (enabled, pending) = if vector.0 < 32 {
            let cpu_id = curr_cpu_num();
            (
                (gicr_read32(cpu_id, regs::gicr_isenabler0()) & mask) != 0,
                (gicr_read32(cpu_id, regs::gicr_ispendr0()) & mask) != 0,
            )
        } else {
            (
                (gicd_read32(regs::gicd_isenabler(reg)) & mask) != 0,
                (gicd_read32(regs::gicd_ispendr(reg)) & mask) != 0,
            )
        };

        Ok((pending, enabled))
    }
}

extern "C" fn sgi_generic_handler(_: *mut c_void) {
    // SAFETY: SGI handlers execute in hard-IRQ context with interrupts and preemption disabled.
    unsafe { mbx_generic_irq() };
}

extern "C" fn sgi_reschedule_handler(_: *mut c_void) {
    // SAFETY: SGI handlers execute in hard-IRQ context with interrupts and preemption disabled.
    unsafe { mbx_reschedule_irq() };
}

extern "C" fn sgi_interrupt_handler(_: *mut c_void) {
    mbx_interrupt_irq();
}

extern "C" fn sgi_halt_handler(_: *mut c_void) {
    arm_ipi_halt_handler();
}

/// Early (single-threaded) initialization of the GICv3 driver.
///
/// # Safety
///
/// Must only be called once during early single-threaded boot, before multiple CPUs are active.
pub unsafe fn arm_gicv3_init_early(config: &DcfgArmGicV3Driver) {
    assert!(config.mmio_phys != 0);

    GIC_MMIO_PHYS.store(config.mmio_phys, Ordering::Relaxed);
    GICD_OFFSET.store(config.gicd_offset, Ordering::Relaxed);
    GICR_OFFSET.store(config.gicr_offset, Ordering::Relaxed);
    GICR_STRIDE.store(config.gicr_stride, Ordering::Relaxed);
    IPI_BASE.store(config.ipi_base, Ordering::Relaxed);
    if config.its_phys != 0 {
        GITS_PHYS.store(config.its_phys, Ordering::Relaxed);
    } else if config.gicr_offset >= 0xa0000 {
        GITS_PHYS.store(config.mmio_phys + 0x80000, Ordering::Relaxed);
    }

    // SAFETY: This function's contract makes this the only access to `LPI_ALLOC` so far, so
    // construction cannot race with any use of the allocator.
    unsafe {
        let Ok(()) = Pin::static_ref(&LPI_ALLOC).init_pin(Pow2RangeAllocator::new());
    }
}

/// Post-VM initialization of the GICv3 driver, mapping its own MMIO registers and registering
/// with the pdev interrupt layer.
///
/// # Safety
///
/// Must only be called at most once across all GIC drivers (no prior or concurrent GICv2 or GICv3
/// initialization) during single-threaded boot, after `arm_gicv3_init_early` and after the VM
/// system is ready, before secondary CPUs are brought up, and before any `gic_*` hardware
/// interface calls run.
pub unsafe fn arm_gicv3_init_post_vm(config: &DcfgArmGicV3Driver) {
    // SAFETY: Caller guarantees one-time single-threaded post-VM boot execution after
    // `arm_gicv3_init_early` and VM initialization, before secondary CPUs or any `gic_*` hardware
    // interface calls run.
    if unsafe { gic_init() }.is_err() {
        if config.optional != 0 {
            // failed to detect gic v3 but it's marked optional. continue
            return;
        }
        kprintln!("GICv3: failed to detect GICv3, interrupts will be broken");
        return;
    }

    dprintf!(
        SPEW,
        "GICv3: IPI base {}, MMIO phys {:#x}, GICD offset {:#x}, GICR offset/stride {:#x}/{:#x}\n",
        IPI_BASE.load(Ordering::Relaxed),
        GIC_MMIO_PHYS.load(Ordering::Relaxed),
        GICD_OFFSET.load(Ordering::Relaxed),
        GICR_OFFSET.load(Ordering::Relaxed),
        GICR_STRIDE.load(Ordering::Relaxed)
    );

    // SAFETY: This function's contract has it called once during boot, before secondary CPUs are
    // brought up, so nothing calls `get_driver()` concurrently.
    unsafe {
        register_interrupt_controller(&GICV3_DRIVER);
    }

    let ipi_base = IPI_BASE.load(Ordering::Relaxed);
    // SAFETY: The interrupt controller was registered just above.
    let status = unsafe {
        register_sgi_handler(
            MpIpi::Generic as u32 + ipi_base,
            InterruptHandler { cookie: core::ptr::null_mut(), r#fn: Some(sgi_generic_handler) },
        )
    };
    debug_assert!(status.is_ok());
    // SAFETY: As above.
    let status = unsafe {
        register_sgi_handler(
            MpIpi::Reschedule as u32 + ipi_base,
            InterruptHandler { cookie: core::ptr::null_mut(), r#fn: Some(sgi_reschedule_handler) },
        )
    };
    debug_assert!(status.is_ok());
    // SAFETY: As above.
    let status = unsafe {
        register_sgi_handler(
            MpIpi::Interrupt as u32 + ipi_base,
            InterruptHandler { cookie: core::ptr::null_mut(), r#fn: Some(sgi_interrupt_handler) },
        )
    };
    debug_assert!(status.is_ok());
    // SAFETY: As above.
    let status = unsafe {
        register_sgi_handler(
            MpIpi::Halt as u32 + ipi_base,
            InterruptHandler { cookie: core::ptr::null_mut(), r#fn: Some(sgi_halt_handler) },
        )
    };
    debug_assert!(status.is_ok());

    // SAFETY: Caller guarantees no other GIC driver has initialized or registered and this runs at
    // most once during single-threaded post-VM boot before secondary CPUs are brought up and before
    // any `gic_*` hardware interface calls run; `gic_init()` succeeded for GICv3/v4 above.
    unsafe {
        gicv3_hw_interface_register();
    }
}

/// Adds `[base, base + size)` to `filter`'s MMIO deny list if non-empty and its page-rounded end
/// does not wrap around the address space.
fn add_mmio_deny_region_checked(filter: &RootResourceFilter, base: u64, size: u64) {
    const { assert!(usize::BITS >= u64::BITS) };
    if size == 0 {
        return;
    }
    let Some(end) = base.checked_add(size) else {
        return;
    };
    let aligned_base = page::round_down(base as usize);
    let aligned_end = page::round_up(end as usize);
    if aligned_end <= aligned_base {
        return;
    }
    filter.add_deny_region(base as usize, size as usize, zx_types::ZX_RSRC_KIND_MMIO);
}

/// Adds the GICv3 distributor, `gicr_count` redistributor frames, and optional ITS register
/// regions to `filter`.
fn add_mmio_deny_regions(
    filter: &RootResourceFilter,
    gic_mmio_phys: u64,
    gicd_offset: u64,
    gicr_offset: u64,
    gicr_stride: u64,
    gicr_count: u64,
    gits_phys: u64,
) {
    if let Some(gicd_base_phys) = gic_mmio_phys.checked_add(gicd_offset) {
        add_mmio_deny_region_checked(filter, gicd_base_phys, regs::GICD_REG_SIZE as u64);
    }
    if let (Some(gicr_base_phys), Some(gicr_size)) =
        (gic_mmio_phys.checked_add(gicr_offset), gicr_stride.checked_mul(gicr_count))
    {
        add_mmio_deny_region_checked(filter, gicr_base_phys, gicr_size);
    }
    if gits_phys != 0 {
        add_mmio_deny_region_checked(filter, gits_phys, regs::GITS_REG_SIZE as u64);
    }
}

/// Late initialization of the GICv3 driver, placing its registers on the MMIO deny list.
///
/// # Safety
///
/// Must only be called after `arm_gicv3_init_early`.
pub unsafe fn arm_gicv3_init_late(_config: &DcfgArmGicV3Driver) {
    let gic_mmio_phys = GIC_MMIO_PHYS.load(Ordering::Relaxed);
    assert!(gic_mmio_phys != 0);

    // Place the memory-mapped GICv3 register apertures (distributor, all hardware redistributor
    // frames discovered via `GICR_TYPER.Last`, and optional ITS) on the MMIO deny list so no
    // userspace process can map them, even with the root MMIO resource.
    let gicd_offset = GICD_OFFSET.load(Ordering::Relaxed);
    let gicr_offset = GICR_OFFSET.load(Ordering::Relaxed);
    let gicr_stride = GICR_STRIDE.load(Ordering::Relaxed);
    let gicr_count = GICR_COUNT.load(Ordering::Relaxed).max(u64::from(max_num_cpus()));
    let gits_phys = if GITS_BASE.load(Ordering::Relaxed).is_null() {
        0
    } else {
        GITS_PHYS.load(Ordering::Relaxed)
    };
    add_mmio_deny_regions(
        RootResourceFilter::global(),
        gic_mmio_phys,
        gicd_offset,
        gicr_offset,
        gicr_stride,
        gicr_count,
        gits_phys,
    );
}

/// GICv3 driver unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "gicv3")]
mod tests {
    use crate::pdev_interrupt::is_interrupt_registered;
    use unittest::{
        assert_eq, assert_le, assert_true, expect_eq, expect_err, expect_false, expect_ok,
        expect_true,
    };

    /// Returns true if `vector` (an SGI or PPI) is pending on `cpu`.
    fn is_sgi_ppi_pending(cpu: cpu_num_t, vector: u32) -> bool {
        (gicr_read32(cpu, regs::gicr_ispendr0()) & (1u32 << vector)) != 0
    }

    /// Verifies SGI vector reservation and `configure` constraints on GICv3.
    #[test]
    fn test_reserved_sgi_validation_and_configure() {
        // Pure mask helper assertions for both standard IPI_BASE (0) and virtualized IPI_BASE (12).
        expect_eq!(kernel_ipi_sgi_mask_for(0), 0x00ff);
        expect_eq!(reserved_user_sgis_for(0), 1 << 13);
        expect_eq!(kernel_ipi_sgi_mask_for(12), 0xf0ff);
        expect_eq!(reserved_user_sgis_for(12), 0);
        expect_eq!(kernel_ipi_sgi_mask_for(32), 0x00ff);

        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping test");
            return true;
        }

        expect_eq!(GICV3_DRIVER.base_vector().0, 8);

        // Kernel IPIs (0..8): rejected for userspace, accepted with INTERRUPT_VALID_KERNEL.
        for vec in 0..8 {
            expect_false!(GICV3_DRIVER.is_valid(InterruptVector(vec), 0));
            expect_true!(GICV3_DRIVER.is_valid(InterruptVector(vec), INTERRUPT_VALID_KERNEL));
            expect_err!(
                GICV3_DRIVER.configure(
                    InterruptVector(vec),
                    InterruptTriggerMode::Edge,
                    InterruptPolarity::High
                ),
                Status::INVALID_ARGS
            );
        }

        // Unreserved SGIs (8..12): rejected for both userspace and kernel IPI registration.
        for vec in [8, 9, 10, 11] {
            expect_false!(GICV3_DRIVER.is_valid(InterruptVector(vec), 0));
            expect_false!(GICV3_DRIVER.is_valid(InterruptVector(vec), INTERRUPT_VALID_KERNEL));
            expect_err!(
                GICV3_DRIVER.configure(
                    InterruptVector(vec),
                    InterruptTriggerMode::Edge,
                    InterruptPolarity::High
                ),
                Status::INVALID_ARGS
            );
        }

        if (reserved_user_sgis() & (1 << 13)) != 0 {
            for vec in [12, 14, 15] {
                expect_false!(GICV3_DRIVER.is_valid(InterruptVector(vec), 0));
                expect_false!(GICV3_DRIVER.is_valid(InterruptVector(vec), INTERRUPT_VALID_KERNEL));
                expect_err!(
                    GICV3_DRIVER.configure(
                        InterruptVector(vec),
                        InterruptTriggerMode::Edge,
                        InterruptPolarity::High
                    ),
                    Status::INVALID_ARGS
                );
            }

            // Reserved SGI 13: accepted for userspace, rejected for kernel IPI registration.
            expect_true!(GICV3_DRIVER.is_valid(InterruptVector(13), 0));
            expect_false!(GICV3_DRIVER.is_valid(InterruptVector(13), INTERRUPT_VALID_KERNEL));
            expect_err!(
                GICV3_DRIVER.configure(
                    InterruptVector(13),
                    InterruptTriggerMode::Level,
                    InterruptPolarity::High
                ),
                Status::NOT_SUPPORTED
            );
            expect_err!(
                GICV3_DRIVER.configure(
                    InterruptVector(13),
                    InterruptTriggerMode::Edge,
                    InterruptPolarity::Low
                ),
                Status::NOT_SUPPORTED
            );
            if !is_interrupt_registered(13) {
                expect_ok!(GICV3_DRIVER.configure(
                    InterruptVector(13),
                    InterruptTriggerMode::Edge,
                    InterruptPolarity::High
                ));
            }
        }
    }

    /// Verifies that suspend_cpu/resume_cpu synchronize reserved SGI enable state from `SGI_STATE`.
    #[test]
    fn test_suspend_resume_syncs_reserved_sgi_enables() {
        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping test");
            return true;
        }
        if (reserved_user_sgis() & (1 << 13)) == 0 {
            kprintln!("SGI 13 is reserved for kernel IPIs on this platform, skipping test");
            return true;
        }
        if is_interrupt_registered(13) {
            kprintln!("SGI 13 is already registered by a driver, skipping test");
            return true;
        }

        let mask = 1u32 << 13;
        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        let cpu_bit = cpu_num_to_mask(cpu);

        // Enable SGI 13 across active CPUs, then suspend and resume: bit 13 must stay enabled.
        expect_ok!(GICV3_DRIVER.unmask(InterruptVector(13)));
        // When running under EL3 firmware that leaves SGIs 8-15 in Secure Group 0/1S (such as
        // generic QEMU TF-A with `-machine secure=true`), Non-secure accesses to bit 13 of
        // GICR_ISENABLER0 are RAZ/WI. Verify GICR_ISENABLER0 hardware state whenever firmware
        // delegates SGI 13 to Non-secure Group 1, and always verify SGI_STATE transitions.
        let hw_ns_accessible = (gicr_read32(cpu, regs::gicr_isenabler0()) & mask) != 0;
        let state_after_unmask = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let s = unsafe { SGI_STATE.get(guard.token()) };
            (s.enabled_sgis, s.active_cpus)
        };
        if hw_ns_accessible {
            for c in 0..max_num_cpus() {
                if (state_after_unmask.1 & cpu_num_to_mask(c)) != 0 {
                    expect_true!((gicr_read32(c, regs::gicr_isenabler0()) & mask) != 0);
                }
            }
        }
        // Configuring an already-enabled SGI must succeed without disturbing its enable state.
        expect_ok!(GICV3_DRIVER.configure(
            InterruptVector(13),
            InterruptTriggerMode::Edge,
            InterruptPolarity::High
        ));

        let suspend1 = GICV3_DRIVER.suspend_cpu();
        let active_while_suspended = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            unsafe { SGI_STATE.get(guard.token()) }.active_cpus
        };
        let saved_while_suspended = SAVED_SGI_PPI_ENABLES[cpu as usize].load(Ordering::Relaxed);
        let resume1 = GICV3_DRIVER.resume_cpu();
        let hw_enabled_after_resume1 = (gicr_read32(cpu, regs::gicr_isenabler0()) & mask) != 0;
        let state_after_resume1 = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let s = unsafe { SGI_STATE.get(guard.token()) };
            (s.enabled_sgis, s.active_cpus)
        };

        // Suspend again, disable SGI 13 while this CPU is suspended (simulating another CPU
        // closing the interrupt handle), then resume: bit 13 must remain disabled after resume.
        let suspend2 = GICV3_DRIVER.suspend_cpu();
        expect_ok!(GICV3_DRIVER.mask(InterruptVector(13)));
        let resume2 = GICV3_DRIVER.resume_cpu();
        let hw_enabled_after_resume2 = (gicr_read32(cpu, regs::gicr_isenabler0()) & mask) != 0;
        let state_after_resume2 = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let s = unsafe { SGI_STATE.get(guard.token()) };
            (s.enabled_sgis, s.active_cpus)
        };

        // Symmetric transition: suspend while SGI 13 is disabled, enable SGI 13 while this CPU
        // is suspended (simulating another CPU opening the interrupt handle), then resume: bit 13
        // must become enabled on this CPU upon resume, and then clean up with mask(13).
        let suspend3 = GICV3_DRIVER.suspend_cpu();
        expect_ok!(GICV3_DRIVER.unmask(InterruptVector(13)));
        let resume3 = GICV3_DRIVER.resume_cpu();
        let hw_enabled_after_resume3 = (gicr_read32(cpu, regs::gicr_isenabler0()) & mask) != 0;
        let state_after_resume3 = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let s = unsafe { SGI_STATE.get(guard.token()) };
            (s.enabled_sgis, s.active_cpus)
        };
        expect_ok!(GICV3_DRIVER.mask(InterruptVector(13)));
        let state_after_cleanup = {
            ksync::lock!(let guard = GicSgiLock::lock());
            // SAFETY: `guard` holds `GicSgiLock`, which guards `SGI_STATE`.
            let s = unsafe { SGI_STATE.get(guard.token()) };
            (s.enabled_sgis, s.active_cpus)
        };
        for c in 0..max_num_cpus() {
            if (state_after_cleanup.1 & cpu_num_to_mask(c)) != 0 {
                expect_false!((gicr_read32(c, regs::gicr_isenabler0()) & mask) != 0);
            }
        }

        expect_eq!(state_after_unmask.0 & mask, mask);
        expect_eq!(state_after_unmask.1 & cpu_bit, cpu_bit);
        expect_ok!(suspend1);
        expect_eq!(active_while_suspended & cpu_bit, 0);
        expect_eq!(saved_while_suspended & mask, 0);
        expect_ok!(resume1);
        expect_eq!(state_after_resume1.0 & mask, mask);
        expect_eq!(state_after_resume1.1 & cpu_bit, cpu_bit);
        if hw_ns_accessible {
            expect_true!(hw_enabled_after_resume1);
        }
        expect_ok!(suspend2);
        expect_ok!(resume2);
        expect_eq!(state_after_resume2.0 & mask, 0);
        expect_eq!(state_after_resume2.1 & cpu_bit, cpu_bit);
        expect_false!(hw_enabled_after_resume2);
        expect_ok!(suspend3);
        expect_ok!(resume3);
        expect_eq!(state_after_resume3.0 & mask, mask);
        expect_eq!(state_after_resume3.1 & cpu_bit, cpu_bit);
        if hw_ns_accessible {
            expect_true!(hw_enabled_after_resume3);
        }
        expect_eq!(state_after_cleanup.0 & mask, 0);
    }

    /// Verifies that suspend_cpu/resume_cpu do not discard a pending IPI.
    #[test]
    fn test_suspend_resume_preserves_pending_ipi() {
        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping test");
            return true;
        }

        const MAX_POLLS: u32 = 1_000_000;
        let vector = IPI_BASE.load(Ordering::Relaxed) + MpIpi::Reschedule as u32;
        let cpu;
        {
            let _irqd = InterruptDisableGuard::new();
            cpu = curr_cpu_num();

            // Send a reschedule IPI to ourselves.  Interrupts are disabled, so it remains pending.
            expect_ok!(GICV3_DRIVER.send_ipi(cpu_num_to_mask(cpu), MpIpi::Reschedule));
            let pending_before = (0..MAX_POLLS).any(|_| {
                libarch::r#yield();
                is_sgi_ppi_pending(cpu, vector)
            });
            assert_true!(pending_before, "self IPI did not become pending");

            // resume_cpu masks all SGIs and PPIs, then unmasks only the IPIs.  In the real suspend
            // path, other per-CPU interrupts (e.g. the timer PPI) are unmasked again by their
            // drivers (see platform_suspend_cpu).  This test bypasses that path, so save the
            // enabled SGIs and PPIs and restore them after resuming.  Otherwise, this CPU would no
            // longer receive timer interrupts.
            let enabled_before = gicr_read32(cpu, regs::gicr_isenabler0());

            let suspend_result = GICV3_DRIVER.suspend_cpu();
            let resume_result = GICV3_DRIVER.resume_cpu();
            let pending_after = is_sgi_ppi_pending(cpu, vector);

            gicr_write32(cpu, regs::gicr_isenabler0(), enabled_before);
            gicr_wait_for_rwp(cpu);

            expect_ok!(suspend_result);
            expect_ok!(resume_result);
            expect_true!(pending_after);
        }

        // Now that interrupts are enabled again, the preserved IPI should be taken (harmlessly).
        let taken = (0..MAX_POLLS).any(|_| {
            libarch::r#yield();
            !is_sgi_ppi_pending(cpu, vector)
        });
        expect_true!(taken);
    }

    /// Verifies that suspend_cpu/resume_cpu preserve the calling CPU's PPI enable state.
    #[test]
    fn test_suspend_resume_preserves_ppi_enables() {
        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping test");
            return true;
        }

        // Find a PPI (16-31) with no registered handler to enable for the duration of the test.
        let Some(vector) = (16u32..32).rev().find(|&v| !is_interrupt_registered(v)) else {
            kprintln!("no unused PPI, skipping test");
            return true;
        };
        let mask = 1u32 << vector;

        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        if gicr_read32(cpu, regs::gicr_isenabler0()) & mask != 0 {
            kprintln!("PPI {} is unexpectedly enabled, skipping test", vector);
            return true;
        }

        gicr_write32(cpu, regs::gicr_isenabler0(), mask);
        let before = gicr_read32(cpu, regs::gicr_isenabler0());

        let suspend_result = GICV3_DRIVER.suspend_cpu();
        let resume_result = GICV3_DRIVER.resume_cpu();
        let after = gicr_read32(cpu, regs::gicr_isenabler0());

        // Restore the PPI's original (disabled) state before checking the results.
        gicr_write32(cpu, regs::gicr_icenabler0(), mask);
        gicr_wait_for_rwp(cpu);

        expect_ok!(suspend_result);
        expect_ok!(resume_result);
        expect_eq!(before, after);
    }

    /// Verifies boot SPI affinity routing and default priority initialization.
    #[test]
    fn test_spi_routing_and_priority() {
        // Pure helper assertions for `ITLinesNumber` clamping (including `31 -> 1020`) and
        // defensive `MPIDR_EL1` masking (`[63:40]`, `RES1` bit 31, `U` bit 30, `MT` bit 24).
        expect_eq!(32, gic_max_int_from_typer(0));
        expect_eq!(288, gic_max_int_from_typer(8));
        expect_eq!(992, gic_max_int_from_typer(30));
        expect_eq!(regs::MAX_SPI_INT, gic_max_int_from_typer(31));
        expect_eq!(regs::MAX_SPI_INT, gic_max_int_from_typer(0xffff_ff1f));
        expect_eq!(0x0000_00ab_0012_3456, spi_irouter_value(0xffff_ffab_c112_3456));

        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping hardware checks");
        } else {
            let typer = gicd_read32(regs::gicd_typer());
            let gic_max_int = GIC_MAX_INT.load(Ordering::Relaxed);
            assert_le!(gic_max_int, regs::MAX_SPI_INT);
            expect_eq!(gic_max_int_from_typer(typer), gic_max_int);

            let boot_cpu_aff = spi_irouter_value(cpu_num_to_mpidr(BOOT_CPU_ID));
            let expected_prio = u32::from(DEFAULT_IRQ_PRIORITY);
            let single_security = (gicd_read32(regs::gicd_ctlr()) & regs::GICD_CTLR_DS) != 0;
            let mut igroupr = 0u32;
            let mut isenabler = 0u32;
            let mut prio_word = 0u32;
            let mut checked = 0u32;

            for i in 32..gic_max_int {
                let bit = 1u32 << (i % 32);
                if (i % 32) == 0 {
                    igroupr = gicd_read32(regs::gicd_igroupr(i / 32));
                    if !single_security {
                        isenabler = gicd_read32(regs::gicd_isenabler(i / 32));
                    }
                }
                if (i % 4) == 0 && (!single_security || (igroupr & (0xfu32 << (i % 32))) != 0) {
                    prio_word = gicd_read32(regs::gicd_ipriorityr(i / 4));
                }
                let prio_byte = (prio_word >> ((i % 4) * 8)) & 0xff;
                if single_security {
                    // When `GICD_CTLR.DS == 1`, `GICD_IGROUPR` is RW and was set to `!0` in
                    // `gic_init`, so `0` bits correspond to unimplemented SPIs.
                    if (igroupr & bit) == 0 {
                        continue;
                    }
                } else {
                    // When `GICD_CTLR.DS == 0`, `GICD_IGROUPR<n>` is wholly RAZ/WI from Non-secure
                    // state (`IHI 0069H` §12.9.13), while Secure and unimplemented SPIs are
                    // strictly RAZ/WI (`0`) in `GICD_ISENABLER<n>` (§12.9.26) and
                    // `GICD_IPRIORITYR<n>` (§12.9.20; no `GICD_NSACR` override per §12.9.31).
                    // Because this test is read-only, an unregistered, disabled NS SPI left at
                    // priority `0x00` is indistinguishable from a Secure/unimplemented SPI, whereas
                    // any full priority-init skip fails via registered/enabled SPIs or
                    // `checked > 0` below. Assumes no fixed-RO-priority or NMI NS SPIs.
                    if (igroupr & bit) == 0
                        && (isenabler & bit) == 0
                        && prio_byte == 0
                        && !is_interrupt_registered(i)
                    {
                        continue;
                    }
                }

                let router = gicd_read64(regs::gicd_irouter(i));
                if router != boot_cpu_aff {
                    kprintln!(
                        "SPI {}: GICD_IROUTER={:#x}, expected {:#x}",
                        i,
                        router,
                        boot_cpu_aff
                    );
                }
                assert_eq!(boot_cpu_aff, router);
                if prio_byte != expected_prio {
                    kprintln!(
                        "SPI {}: GICD_IPRIORITYR={:#x}, expected {:#x}",
                        i,
                        prio_byte,
                        expected_prio
                    );
                }
                assert_eq!(expected_prio, prio_byte);
                checked += 1;
            }
            if gic_max_int > 32 {
                expect_true!(checked > 0);
            }
        }
    }

    /// Verifies `GICD_CTLR` affinity-routing transitions and post-init control register state.
    #[test]
    fn test_distributor_ctlr_transitions() {
        // Non-secure `DS == 0`, `ARE_NS == 1`, `EnableGrp1A == 1`: preserve `ARE_NS`, never set
        // `RES0` bit 0.
        expect_eq!(0x10, gicd_ctlr_disable_value(0x12));
        expect_eq!(0x10, gicd_ctlr_are_value(0x10));
        expect_eq!(0x12, gicd_ctlr_enable_g1a_value(0x10));

        // Non-secure `DS == 0`, `ARE_NS == 0`, `EnableGrp1 == 1`: clear group enable first, then
        // set `ARE_NS` alone, then `EnableGrp1A`.
        expect_eq!(0x00, gicd_ctlr_disable_value(0x01));
        expect_eq!(0x10, gicd_ctlr_are_value(0x00));
        expect_eq!(0x12, gicd_ctlr_enable_g1a_value(0x10));

        // Single-Security-state `DS == 1`, `ARE == 0`, `EnableGrp0 | EnableGrp1`: preserve `DS`,
        // transition `ARE` alone, and enable Group 1 only (bit 0 `EnableGrp0` remains clear).
        expect_eq!(0x40, gicd_ctlr_disable_value(0x43));
        expect_eq!(0x50, gicd_ctlr_are_value(0x40));
        expect_eq!(0x52, gicd_ctlr_enable_g1a_value(0x50));

        // Single-Security-state `DS == 1`, `ARE == 1`, `EnableGrp1`: preserve `DS | ARE`.
        expect_eq!(0x50, gicd_ctlr_disable_value(0x52));
        expect_eq!(0x50, gicd_ctlr_are_value(0x50));
        expect_eq!(0x52, gicd_ctlr_enable_g1a_value(0x50));

        // Upper RO/optional bits (`RWP` bit 31, `nASSGIreq` bit 8, `E1NWF` bit 7) are stripped.
        expect_eq!(0x40, gicd_ctlr_disable_value(0x8000_01c3));
        expect_eq!(0x50, gicd_ctlr_are_value(0x8000_01c3));
        expect_eq!(0x52, gicd_ctlr_enable_g1a_value(0x8000_01c3));
        expect_eq!(0x10, gicd_ctlr_disable_value(0x8000_0012));
        expect_eq!(0x10, gicd_ctlr_are_value(0x8000_0012));
        expect_eq!(0x12, gicd_ctlr_enable_g1a_value(0x8000_0012));

        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping hardware checks");
        } else {
            let ctlr = gicd_read32(regs::gicd_ctlr());
            expect_true!((ctlr & regs::GICD_CTLR_ARE_NS) != 0);
            expect_true!((ctlr & regs::GICD_CTLR_ENABLE_G1A) != 0);
            expect_eq!(0, ctlr & 1);
        }
    }

    /// Verifies `GICD_SETSPI_NSR` MSI doorbell calculation and live reporting.
    #[test]
    fn test_mbis_doorbell() {
        // Pure `GICD_TYPER.MBIS` decoding (including `LPIS` bit 17 and full bit-isolation).
        expect_false!(gicd_typer_has_mbis(0));
        expect_false!(gicd_typer_has_mbis(regs::GICD_TYPER_LPIS));
        expect_false!(gicd_typer_has_mbis(!regs::GICD_TYPER_MBIS));
        expect_true!(gicd_typer_has_mbis(regs::GICD_TYPER_MBIS));
        expect_true!(gicd_typer_has_mbis(regs::GICD_TYPER_MBIS | regs::GICD_TYPER_LPIS));

        // Pure `GICD_SETSPI_NSR` physical address calculation.
        expect_true!(gicd_setspi_nsr_paddr(gicd_typer_has_mbis(0), 0x0800_0000, 0).is_none());
        expect_true!(
            gicd_setspi_nsr_paddr(gicd_typer_has_mbis(regs::GICD_TYPER_LPIS), 0x0800_0000, 0)
                .is_none()
        );
        expect_true!(gicd_setspi_nsr_paddr(false, 0x0800_0000, 0x1_0000).is_none());
        expect_true!(
            gicd_setspi_nsr_paddr(gicd_typer_has_mbis(regs::GICD_TYPER_MBIS), 0x0800_0000, 0)
                == Some(PAddr(0x0800_0040))
        );
        expect_true!(
            gicd_setspi_nsr_paddr(
                gicd_typer_has_mbis(regs::GICD_TYPER_MBIS),
                0x0800_0000,
                0x1_0000,
            ) == Some(PAddr(0x0801_0040))
        );
        // Zero-base, exact max non-overflowing boundary, and arithmetic-overflow edge cases.
        expect_true!(gicd_setspi_nsr_paddr(true, 0, 0).is_none());
        expect_true!(gicd_setspi_nsr_paddr(true, 0, 0x1_0000).is_none());
        expect_true!(
            gicd_setspi_nsr_paddr(true, u64::MAX - regs::GICD_SETSPI_NSR_OFFSET, 0)
                == Some(PAddr(u64::MAX as usize))
        );
        expect_true!(gicd_setspi_nsr_paddr(true, u64::MAX, 1).is_none());
        expect_true!(
            gicd_setspi_nsr_paddr(true, u64::MAX - regs::GICD_SETSPI_NSR_OFFSET + 1, 0).is_none()
        );
        expect_true!(gicd_setspi_nsr_paddr(true, u64::MAX - 0x1_0000, 0x1_0000).is_none());

        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping hardware checks");
        } else {
            let typer = gicd_read32(regs::gicd_typer());
            let expected_doorbell = gicd_setspi_nsr_paddr(
                gicd_typer_has_mbis(typer),
                GIC_MMIO_PHYS.load(Ordering::Relaxed),
                GICD_OFFSET.load(Ordering::Relaxed),
            );
            expect_true!(GICV3_DRIVER.msi_setspi_doorbell_paddr() == expected_doorbell);
            expect_true!(
                crate::pdev_interrupt::interrupt_get_msi_setspi_doorbell_paddr()
                    == expected_doorbell
            );
        }
    }

    /// Verifies `Gicv3::config` reads `GICD_ICFGR`/`GICR_ICFGR1` and `gic_init` SPI defaults.
    #[test]
    fn test_config_reads_icfgr() {
        // Pure `GICD_ICFGR` / `GICR_ICFGR1` decoding across all 16 slots per 32-bit register.
        for slot in 0u32..16 {
            let edge_bit = 0x2u32 << (slot * 2);
            let res0_bit = 0x1u32 << (slot * 2);
            expect_eq!(InterruptTriggerMode::Level, gic_icfgr_trigger_mode(0, 32 + slot));
            expect_eq!(InterruptTriggerMode::Level, gic_icfgr_trigger_mode(res0_bit, 32 + slot));
            expect_eq!(InterruptTriggerMode::Edge, gic_icfgr_trigger_mode(edge_bit, 32 + slot));
            expect_eq!(InterruptTriggerMode::Level, gic_icfgr_trigger_mode(!edge_bit, 32 + slot));
            expect_eq!(InterruptTriggerMode::Edge, gic_icfgr_trigger_mode(edge_bit, 16 + slot));
        }

        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping hardware checks");
        } else {
            let gic_max_int = GIC_MAX_INT.load(Ordering::Relaxed);
            expect_err!(GICV3_DRIVER.config(InterruptVector(gic_max_int)), Status::INVALID_ARGS);

            // SGIs (0..16) are architecturally edge-triggered and active-high.
            for vec in 0u32..16 {
                expect_true!(
                    GICV3_DRIVER.config(InterruptVector(vec))
                        == Ok((InterruptTriggerMode::Edge, InterruptPolarity::High))
                );
            }

            // PPIs (16..32) must match the calling CPU's `GICR_ICFGR1`.
            {
                let _irqd = InterruptDisableGuard::new();
                let icfgr1 = gicr_read32(curr_cpu_num(), regs::gicr_icfgr1());
                for vec in 16u32..32 {
                    expect_true!(
                        GICV3_DRIVER.config(InterruptVector(vec))
                            == Ok((gic_icfgr_trigger_mode(icfgr1, vec), InterruptPolarity::High))
                    );
                }
            }

            // SPIs (32..gic_max_int) must match `GICD_ICFGR<n>`.
            for vec in 32..gic_max_int {
                let icfgr = gicd_read32(regs::gicd_icfgr(vec / 16));
                expect_true!(
                    GICV3_DRIVER.config(InterruptVector(vec))
                        == Ok((gic_icfgr_trigger_mode(icfgr, vec), InterruptPolarity::High))
                );
            }

            // Find an unregistered, disabled, writable SPI and verify `gic_init` left it
            // level-sensitive and `Gicv3::config` tracks both `Edge` and `Level` updates.
            let mut tested_spi = false;
            for vec in (32..gic_max_int).rev() {
                if is_interrupt_registered(vec) {
                    continue;
                }
                let enable_bit = 1u32 << (vec % 32);
                if (gicd_read32(regs::gicd_isenabler(vec / 32)) & enable_bit) != 0 {
                    continue;
                }

                let (orig_tm, orig_pol) =
                    unittest::unwrap_ok!(GICV3_DRIVER.config(InterruptVector(vec)));
                expect_eq!(InterruptPolarity::High, orig_pol);

                let probe_tm = if orig_tm == InterruptTriggerMode::Level {
                    InterruptTriggerMode::Edge
                } else {
                    InterruptTriggerMode::Level
                };
                expect_ok!(GICV3_DRIVER.configure(
                    InterruptVector(vec),
                    probe_tm,
                    InterruptPolarity::High
                ));
                if GICV3_DRIVER.config(InterruptVector(vec))
                    != Ok((probe_tm, InterruptPolarity::High))
                {
                    // Secure, unimplemented, or hardwired RO SPI; restore and try another vector.
                    expect_ok!(GICV3_DRIVER.configure(
                        InterruptVector(vec),
                        orig_tm,
                        InterruptPolarity::High,
                    ));
                    continue;
                }

                // A writable, unregistered, disabled SPI should start level-sensitive from
                // `gic_init`.
                expect_eq!(InterruptTriggerMode::Level, orig_tm);

                expect_ok!(GICV3_DRIVER.configure(
                    InterruptVector(vec),
                    orig_tm,
                    InterruptPolarity::High
                ));
                expect_true!(
                    GICV3_DRIVER.config(InterruptVector(vec))
                        == Ok((orig_tm, InterruptPolarity::High))
                );
                tested_spi = true;
                break;
            }
            if gic_max_int > 32 {
                expect_true!(tested_spi);
            }
        }
    }

    /// Verifies `GICR_TYPER.Last` frame discovery, probe guards, and MMIO deny-list coverage.
    #[test]
    fn test_gicr_frame_discovery_and_mmio_deny_list() {
        const GIC_MMIO: u64 = 0x0800_0000;
        const GICR_OFF: u64 = 0x000a_0000;
        const GICR_BASE_PHYS: usize = (GIC_MMIO + GICR_OFF) as usize;
        const GITS_ADDR: u64 = 0x0808_0000;

        // Pure `GICR_PIDR2` architecture revision checks.
        expect_false!(gicr_pidr2_is_valid(0x00));
        expect_false!(gicr_pidr2_is_valid(0x20));
        expect_true!(gicr_pidr2_is_valid(0x30));
        expect_true!(gicr_pidr2_is_valid(0x3b));
        expect_true!(gicr_pidr2_is_valid(0x40));
        expect_false!(gicr_pidr2_is_valid(0x50));
        expect_false!(gicr_pidr2_is_valid(0xffff_ffff));

        // Pure probe address calculation: normal, crosvm-style `GICR < GICD` overlap, GITS
        // overlap, zero stride, and `u64` overflow guards.
        expect_true!(
            gicr_probe_frame_phys(GIC_MMIO + GICR_OFF, 0x20000, 2, GIC_MMIO, GITS_ADDR)
                == Some(GIC_MMIO + GICR_OFF + 0x40000)
        );
        expect_true!(
            gicr_probe_frame_phys(0x3ffd_0000, 0x20000, 0, 0x3fff_0000, 0) == Some(0x3ffd_0000)
        );
        expect_true!(gicr_probe_frame_phys(0x3ffd_0000, 0x20000, 1, 0x3fff_0000, 0).is_none());
        expect_true!(
            gicr_probe_frame_phys(
                GIC_MMIO + GICR_OFF,
                0x20000,
                2,
                GIC_MMIO,
                GIC_MMIO + GICR_OFF + 0x40000
            )
            .is_none()
        );
        expect_true!(gicr_probe_frame_phys(GIC_MMIO + GICR_OFF, 0, 1, GIC_MMIO, 0).is_none());
        expect_true!(gicr_probe_frame_phys(u64::MAX - 0x1_0000, 0x20000, 0, GIC_MMIO, 0).is_none());
        expect_true!(
            gicr_probe_frame_phys(GIC_MMIO + GICR_OFF, 0x20000, u64::MAX, GIC_MMIO, 0).is_none()
        );
        expect_true!(
            gicr_probe_frame_phys(GIC_MMIO + GICR_OFF, 0x20000, 1, u64::MAX - 0x0fff, 0).is_none()
        );
        expect_true!(
            gicr_probe_frame_phys(GIC_MMIO + GICR_OFF, 0x20000, 1, GIC_MMIO, u64::MAX - 0x0fff)
                .is_none()
        );

        // Scenario A: Binned SKU (ZBI N=4, hardware M=8, GICv3 stride=0x20000).
        {
            let mut probed = 0u64;
            let count_a = count_gicr_frames(MAX_GICR_FRAMES, |i| {
                probed = i + 1;
                Some(if i == 7 { regs::GICR_TYPER_LAST } else { 0 })
            });
            expect_eq!(count_a, 8);
            expect_eq!(probed, 8);
            stack_pin_init!(let filter_a = RootResourceFilter::init());
            add_mmio_deny_regions(&filter_a, GIC_MMIO, 0, GICR_OFF, 0x20000, count_a.max(4), 0);
            expect_false!(filter_a.is_region_allowed(
                GIC_MMIO as usize,
                regs::GICD_REG_SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_true!(filter_a.is_region_allowed(
                GIC_MMIO as usize + regs::GICD_REG_SIZE,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_true!(filter_a.is_region_allowed(
                GICR_BASE_PHYS - page::SIZE,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            for i in 0..8usize {
                let frame = GICR_BASE_PHYS + i * 0x20000;
                expect_false!(filter_a.is_region_allowed(
                    frame,
                    0x20000,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_a.is_region_allowed(
                    frame + regs::gicr_propbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_a.is_region_allowed(
                    frame + regs::gicr_pendbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_a.is_region_allowed(
                    frame + 0x20000 - page::SIZE,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }
            expect_true!(filter_a.is_region_allowed(
                GICR_BASE_PHYS + 8 * 0x20000,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
        }

        // Scenario B: 1-CPU topology fallback (ZBI N=1, hardware M=8, GICv3 stride=0x20000).
        {
            let count_b = count_gicr_frames(MAX_GICR_FRAMES, |i| {
                Some(if i == 7 { regs::GICR_TYPER_LAST } else { 0 })
            });
            expect_eq!(count_b, 8);
            stack_pin_init!(let filter_b = RootResourceFilter::init());
            add_mmio_deny_regions(&filter_b, GIC_MMIO, 0, GICR_OFF, 0x20000, count_b.max(1), 0);
            for i in 0..8usize {
                let frame = GICR_BASE_PHYS + i * 0x20000;
                expect_false!(filter_b.is_region_allowed(
                    frame + regs::gicr_propbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_b.is_region_allowed(
                    frame + regs::gicr_pendbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_b.is_region_allowed(
                    frame + 0x20000 - page::SIZE,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }
            expect_true!(filter_b.is_region_allowed(
                GICR_BASE_PHYS + 8 * 0x20000,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
        }

        // Scenario C: GICv4 256 KiB stride + ITS (ZBI N=2, hardware M=4).
        {
            let count_c = count_gicr_frames(MAX_GICR_FRAMES, |i| {
                Some(if i == 3 { regs::GICR_TYPER_LAST } else { 0 })
            });
            expect_eq!(count_c, 4);
            stack_pin_init!(let filter_c = RootResourceFilter::init());
            add_mmio_deny_regions(
                &filter_c,
                GIC_MMIO,
                0,
                GICR_OFF,
                0x40000,
                count_c.max(2),
                GITS_ADDR,
            );
            expect_false!(filter_c.is_region_allowed(
                GIC_MMIO as usize,
                regs::GICD_REG_SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_false!(filter_c.is_region_allowed(
                GITS_ADDR as usize,
                regs::GITS_REG_SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_false!(filter_c.is_region_allowed(
                (GITS_ADDR + regs::GITS_TRANSLATER_OFFSET) as usize,
                4,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_true!(filter_c.is_region_allowed(
                GITS_ADDR as usize - page::SIZE,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            for i in 0..4usize {
                let frame = GICR_BASE_PHYS + i * 0x40000;
                expect_false!(filter_c.is_region_allowed(
                    frame,
                    0x40000,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_c.is_region_allowed(
                    frame + regs::gicr_propbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_c.is_region_allowed(
                    frame + 0x2_0000,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_c.is_region_allowed(
                    frame + 0x40000 - page::SIZE,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }
            expect_true!(filter_c.is_region_allowed(
                GICR_BASE_PHYS + 4 * 0x40000,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
        }

        // Scenario D: Early Last (M=4 < N=8), missing Last cap, probe failure, and overflow.
        {
            let mut probed_d = 0u64;
            let count_d = count_gicr_frames(MAX_GICR_FRAMES, |i| {
                probed_d = i + 1;
                Some(if i == 3 { regs::GICR_TYPER_LAST } else { 0 })
            });
            expect_eq!(count_d, 4);
            expect_eq!(probed_d, 4);
            stack_pin_init!(let filter_d = RootResourceFilter::init());
            add_mmio_deny_regions(&filter_d, GIC_MMIO, 0, GICR_OFF, 0x20000, count_d.max(8), 0);
            for i in 0..8usize {
                let frame = GICR_BASE_PHYS + i * 0x20000;
                expect_false!(filter_d.is_region_allowed(
                    frame,
                    0x20000,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(filter_d.is_region_allowed(
                    frame + 0x20000 - page::SIZE,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }
            expect_true!(filter_d.is_region_allowed(
                GICR_BASE_PHYS + 8 * 0x20000,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            expect_eq!(count_gicr_frames(16, |_| Some(0)), 16);
            expect_eq!(count_gicr_frames(16, |i| if i < 5 { Some(0) } else { None }), 5);
        }

        // Overflowing and page-round-wrapping inputs to `add_mmio_deny_regions` are skipped
        // without panicking.
        {
            stack_pin_init!(let filter_ovf = RootResourceFilter::init());
            add_mmio_deny_regions(
                &filter_ovf,
                u64::MAX - 0x0fff,
                0x2000,
                0x0000,
                0x20000,
                2,
                u64::MAX - 0x0fff,
            );
            add_mmio_deny_region_checked(&filter_ovf, u64::MAX - 0x1000, 0x1000);
            add_mmio_deny_region_checked(&filter_ovf, 0, u64::MAX);
            expect_true!(filter_ovf.is_region_allowed(
                GIC_MMIO as usize,
                page::SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
        }

        // Live hardware verification against `RootResourceFilter::global()` when GICv3 is active.
        if !GICR_BASE.load(Ordering::Relaxed).is_null() {
            let live_gicr_count = GICR_COUNT.load(Ordering::Relaxed);
            assert_true!(live_gicr_count >= 1);
            let live_mmio_u64 = GIC_MMIO_PHYS.load(Ordering::Relaxed);
            let live_gicd_off_u64 = GICD_OFFSET.load(Ordering::Relaxed);
            let live_gicr_off_u64 = GICR_OFFSET.load(Ordering::Relaxed);
            let live_stride_u64 = GICR_STRIDE.load(Ordering::Relaxed);
            let live_mmio = live_mmio_u64 as usize;
            let live_gicd_off = live_gicd_off_u64 as usize;
            let live_gicr_off = live_gicr_off_u64 as usize;
            let live_stride = live_stride_u64 as usize;
            let live_filter = RootResourceFilter::global();
            expect_false!(live_filter.is_region_allowed(
                live_mmio + live_gicd_off,
                regs::GICD_REG_SIZE,
                zx_types::ZX_RSRC_KIND_MMIO
            ));
            for i in 0..live_gicr_count.max(u64::from(max_num_cpus())) as usize {
                let frame = live_mmio + live_gicr_off + i * live_stride;
                expect_false!(live_filter.is_region_allowed(
                    frame,
                    live_stride,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(live_filter.is_region_allowed(
                    frame + regs::gicr_propbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(live_filter.is_region_allowed(
                    frame + regs::gicr_pendbaser().value,
                    8,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
                expect_false!(live_filter.is_region_allowed(
                    frame + live_stride - page::SIZE,
                    page::SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }
            if !GITS_BASE.load(Ordering::Relaxed).is_null() {
                expect_false!(live_filter.is_region_allowed(
                    GITS_PHYS.load(Ordering::Relaxed) as usize,
                    regs::GITS_REG_SIZE,
                    zx_types::ZX_RSRC_KIND_MMIO
                ));
            }

            // Exercise the dynamic probe path (`probe_gicr_typer`) on real hardware whenever frame
            // 0 does not set `GICR_TYPER.Last` (simulating `mapped_cpus == 1`) and confirm it
            // discovers the exact same hardware count.
            if (gicr_read64(0, regs::gicr_typer()) & regs::GICR_TYPER_LAST) == 0 {
                let live_gicd_phys = live_mmio_u64 + live_gicd_off_u64;
                let live_gicr_phys = live_mmio_u64 + live_gicr_off_u64;
                let live_gits_phys = GITS_PHYS.load(Ordering::Relaxed);
                let mut probed_frames = 0u64;
                let probed_count = count_gicr_frames(MAX_GICR_FRAMES, |i| {
                    if i == 0 {
                        Some(gicr_read64(0, regs::gicr_typer()))
                    } else {
                        let frame_phys = gicr_probe_frame_phys(
                            live_gicr_phys,
                            live_stride_u64,
                            i,
                            live_gicd_phys,
                            live_gits_phys,
                        )?;
                        // SAFETY: By `count_gicr_frames`'s safety-usable invariant, `i > 0` is
                        // only reached after observing `GICR_TYPER.Last == 0` on frame `i - 1`.
                        // By `gicr_probe_frame_phys`'s safety-usable invariant, `[frame_phys,
                        // frame_phys + live_stride_u64)` does not overflow or overlap GICD/GITS,
                        // and `frame_phys` is 64 KiB-aligned because `live_gicr_phys` and
                        // `live_stride_u64` (`0x20000` or `0x40000`) are 64 KiB-aligned. Per Arm
                        // GICv3 (`IHI 0069H`), `GICR_TYPER.Last == 0` indicates another contiguous
                        // redistributor `RD_base` aperture follows, so `[frame_phys, frame_phys +
                        // GICR_RD_BASE_SIZE)` is device MMIO where read-only volatile reads of
                        // `GICR_PIDR2` and `GICR_TYPER` never trap. For frames already mapped in
                        // `GICR_BASE`, creating a temporary read-only
                        // `ARCH_MMU_FLAG_UNCACHED_DEVICE` alias matches the existing cache policy,
                        // and `GICR_PIDR2` and `GICR_TYPER` are side-effect-free read-only
                        // registers safe to read concurrently with online CPUs.
                        let typer = unsafe { probe_gicr_typer(frame_phys) }?;
                        probed_frames += 1;
                        Some(typer)
                    }
                });
                expect_eq!(probed_count, live_gicr_count);
                expect_eq!(probed_frames, live_gicr_count - 1);
            }
        }
    }

    /// Verifies that shutdown_cpu masks SGIs and PPIs and that resume_cpu enables them again.
    #[test]
    fn test_shutdown_resume_restores_sgi_ppi_enables() {
        if GICR_BASE.load(Ordering::Relaxed).is_null() {
            kprintln!("GICv3 is not in use, skipping test");
            return true;
        }

        // Find a PPI (16-31) with no registered handler to enable for the duration of the test.
        let Some(vector) = (16u32..32).rev().find(|&v| !is_interrupt_registered(v)) else {
            kprintln!("no unused PPI, skipping test");
            return true;
        };
        let mask = 1u32 << vector;
        const PPI_MASK: u32 = 0xffff_0000;

        const MAX_POLLS: u32 = 1_000_000;
        let ipi_vector = IPI_BASE.load(Ordering::Relaxed) + MpIpi::Reschedule as u32;
        let ipi_mask = 1u32 << ipi_vector;

        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        if gicr_read32(cpu, regs::gicr_isenabler0()) & mask != 0 {
            kprintln!("PPI {} is unexpectedly enabled, skipping test", vector);
            return true;
        }

        // shutdown_cpu drops pending IPIs.  That is only harmless on a CPU that is offline, which
        // no `mp::sync_exec` caller waits for.  So go offline first, the way a CPU that powers
        // off does.  resume_cpu marks the CPU online again.
        // SAFETY: Interrupts are disabled, and a test does not run inside an `mp::sync_exec` task.
        unsafe { crate::kernel::mp::set_curr_cpu_offline() };

        gicr_write32(cpu, regs::gicr_isenabler0(), mask);
        let before = gicr_read32(cpu, regs::gicr_isenabler0());

        // Send a reschedule IPI to ourselves.  Interrupts are disabled, so it remains pending.
        let send_result = GICV3_DRIVER.send_ipi(cpu_num_to_mask(cpu), MpIpi::Reschedule);
        let pending_before = (0..MAX_POLLS).any(|_| {
            libarch::r#yield();
            is_sgi_ppi_pending(cpu, ipi_vector)
        });

        GICV3_DRIVER.shutdown_cpu();
        let while_shut_down = gicr_read32(cpu, regs::gicr_isenabler0());
        let pending_while_shut_down = is_sgi_ppi_pending(cpu, ipi_vector);
        let online_while_shut_down = crate::kernel::mp::is_cpu_online(cpu);

        let resume_result = GICV3_DRIVER.resume_cpu();
        let after = gicr_read32(cpu, regs::gicr_isenabler0());
        let online_after = crate::kernel::mp::is_cpu_online(cpu);

        // Restore the PPI's original (disabled) state before checking the results.
        gicr_write32(cpu, regs::gicr_icenabler0(), mask);
        gicr_wait_for_rwp(cpu);

        expect_ok!(send_result);
        expect_true!(pending_before);
        // `init_percpu` enables the kernel IPIs on every CPU, so masking them is observable.
        expect_eq!(before & ipi_mask, ipi_mask);
        // Every SGI and PPI is masked, including the kernel IPIs and the PPI enabled above, and
        // the pending IPI is gone.
        expect_eq!(while_shut_down & kernel_ipi_sgi_mask(), 0);
        expect_eq!(while_shut_down & PPI_MASK, 0);
        expect_false!(pending_while_shut_down);
        expect_false!(online_while_shut_down);
        // The same SGIs and PPIs are enabled as before, including the one enabled above, which
        // nothing but the saved state knows about.
        expect_ok!(resume_result);
        expect_eq!(before, after);
        expect_eq!(after & mask, mask);
        expect_true!(online_after);
    }
}
