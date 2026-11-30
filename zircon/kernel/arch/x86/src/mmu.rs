// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#[cfg(sanitize = "address")]
use core::cell::UnsafeCell;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::{ManuallyDrop, MaybeUninit, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use arch_x86_vm_bindings as vm_bindings;
use debug::{ltracef, ltracef_level};
use id_allocator::IdAllocator;
use kprint::kprintln;
use ksync::LockToken;
use lazy_init::LazyInit;
use libarch::x86::cpuid::AddressSizeInfo;
use libarch::x86::{
    CR0, CR3, CR3_PCID, CR4, ControlRegister3, ControlRegister3Pcid, serialize_instructions,
};
use pin_init::{PinInit, pin_data, pin_init, pin_init_from_closure, pinned_drop};
use zx_status::Status;

use super::aspace_bindings;
use super::feature::{self, BootStatic, X86_FEATURE_HUGE_PAGE, X86_FEATURE_SMEP, X86CpuidLeafNum};
use super::hypervisor::vmx::invalidate::ept_pointer_from_pml4;
use super::hypervisor::vmx::vmx_cpu_state::{broadcast_invept, vmx_ept_supports_large_pages};
use super::ioport::{IoBitmap, clear_tss_io_bitmap, set_tss_io_bitmap};
use super::mmu_mem_types::mmu_mem_type_init;
use super::mp::arch_curr_cpu_num;
use super::page_tables::{
    IntermediatePtFlags, PageTableLevel, PageTablePolicy, PendingTlbInvalidation, PtFlags,
    X86PageTable, X86PageTableLockClass,
};
use super::registers::{X86_EFER_NXE, X86_MSR_IA32_EFER};
use super::vm::is_vaddr_canonical;
use super::x86::{read_msr, write_msr};
use crate::counters::define_kcounter;
use crate::kernel::mp::{self, CPU_MASK_ALL, MpIpiTarget};
use crate::kernel::types::{AtomicCpuMask, PAddr, VAddr, cpu_mask_t, cpu_num_to_mask};
use crate::ksync_kernel::TrackedMutex;
use crate::vm::arch_vm_aspace::{
    ARCH_ASPACE_FLAG_GUEST, ARCH_ASPACE_FLAG_KERNEL, ARCH_MMU_FLAG_CACHE_MASK,
    ARCH_MMU_FLAG_CACHED, ARCH_MMU_FLAG_PERM_EXECUTE, ARCH_MMU_FLAG_PERM_READ,
    ARCH_MMU_FLAG_PERM_USER, ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_UNCACHED,
    ARCH_MMU_FLAG_UNCACHED_DEVICE, ARCH_MMU_FLAG_WRITE_COMBINING, ArchAspaceFlags, ArchMmuFlags,
    ArchUnmapOptions, ArchVmAspace, ExistingEntryAction, NonTerminalAction, PageAllocFn,
    TerminalAction,
};
use crate::vm::page::{VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::physmap::{paddr_to_physmap_mut, paddr_to_physmap_ptr};

const LOCAL_TRACE: u32 = 0;

// Count of the number of batches of TLB invalidations initiated on each CPU
define_kcounter!(TLB_INVALIDATIONS_SENT, "mmu.tlb_invalidation_batches_sent", Sum);
// Count of the number of batches of TLB invalidation requests received on each CPU
// Includes `TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED` and `TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED`
define_kcounter!(TLB_INVALIDATIONS_RECEIVED, "mmu.tlb_invalidation_batches_received", Sum);
// Count of the number of invalid TLB invalidation requests received on each cpu
define_kcounter!(
    TLB_INVALIDATIONS_RECEIVED_INVALID,
    "mmu.tlb_invalidation_batches_received_invalid",
    Sum
);
// Count of the number of TLB invalidation requests for all entries on each CPU
define_kcounter!(
    TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED,
    "mmu.tlb_invalidation_full_global_received",
    Sum
);
// Count of the number of TLB invalidation requests for all non-global entries on each CPU
define_kcounter!(
    TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED,
    "mmu.tlb_invalidation_full_nonglobal_received",
    Sum
);
// Count of the number of times an EPT TLB invalidation got performed.
define_kcounter!(EPT_TLB_INVALIDATIONS, "mmu.ept_tlb_invalidations", Sum);
// Count the total number of context switches on the cpu
define_kcounter!(CONTEXT_SWITCHES, "mmu.context_switches", Sum);
// Count the total number of fast context switches on the cpu (using PCID feature)
define_kcounter!(CONTEXT_SWITCHES_PCID, "mmu.context_switches_pcid", Sum);

zr::static_assert!(page::SIZE == 4096);

/// Number of entries per x86-64 page table page.
pub const NO_OF_PT_ENTRIES: usize = aspace_bindings::kX86NoOfPtEntries;
/// Bit shift of the Page Directory Pointer (PDP) level.
pub const PDP_SHIFT: usize = aspace_bindings::kX86PdpShift;
/// Bit shift of the Page Directory (PD) level.
pub const PD_SHIFT: usize = aspace_bindings::kX86PdShift;
/// Bit shift of the Page Table (PT) level.
pub const PT_SHIFT: usize = aspace_bindings::kX86PtShift;
/// Number of virtual address bits indexed at each page table level.
pub const ADDR_OFFSET: usize = aspace_bindings::kX86AddrOffset;

/// Page table entry present bit (`P`).
pub(super) const X86_MMU_PG_P: u64 = aspace_bindings::kX86MmuPgP;
/// Page table entry read/write bit (`R/W`).
pub const X86_MMU_PG_RW: u64 = aspace_bindings::kX86MmuPgRw;
/// Page table entry user/supervisor bit (`U/S`).
const X86_MMU_PG_U: u64 = aspace_bindings::kX86MmuPgU;
/// Page table entry page size bit (`PS`).
pub(super) const X86_MMU_PG_PS: u64 = aspace_bindings::kX86MmuPgPs;
/// Page table entry PAT bit for 4 KiB PTEs.
const X86_MMU_PG_PTE_PAT: u64 = aspace_bindings::kX86MmuPgPtePat;
/// Page table entry PAT bit for large/huge pages.
const X86_MMU_PG_LARGE_PAT: u64 = aspace_bindings::kX86MmuPgLargePat;
/// Page table entry global bit (`G`).
pub(super) const X86_MMU_PG_G: u64 = aspace_bindings::kX86MmuPgG;
/// Page table entry no-execute bit (`NX`).
pub const X86_MMU_PG_NX: u64 = aspace_bindings::kX86MmuPgNx;
/// Bitmask of x86-64 page table entry flag bits.
pub const X86_FLAGS_MASK: u64 = aspace_bindings::kX86FlagsMask;

/// PTE PAT selector for write-back memory.
const X86_MMU_PTE_PAT_WRITEBACK: u64 = aspace_bindings::kX86MmuPtePatWriteback;
/// PTE PAT selector for uncachable memory.
const X86_MMU_PTE_PAT_UNCACHABLE: u64 = aspace_bindings::kX86MmuPtePatUncachable;
/// PTE PAT selector for write-combining memory.
const X86_MMU_PTE_PAT_WRITE_COMBINING: u64 = aspace_bindings::kX86MmuPtePatWriteCombining;
/// Bitmask covering the 4 KiB PTE PAT selector bits.
const X86_MMU_PTE_PAT_MASK: u64 = aspace_bindings::kX86MmuPtePatMask;

/// Large-page PAT selector for write-back memory.
const X86_MMU_LARGE_PAT_WRITEBACK: u64 = aspace_bindings::kX86MmuLargePatWriteback;
/// Large-page PAT selector for uncachable memory.
const X86_MMU_LARGE_PAT_UNCACHABLE: u64 = aspace_bindings::kX86MmuLargePatUncachable;
/// Large-page PAT selector for write-combining memory.
const X86_MMU_LARGE_PAT_WRITE_COMBINING: u64 = aspace_bindings::kX86MmuLargePatWriteCombining;
/// Bitmask covering the large-page PAT selector bits.
const X86_MMU_LARGE_PAT_MASK: u64 = aspace_bindings::kX86MmuLargePatMask;

/// EPT read permission bit.
const X86_EPT_R: u64 = aspace_bindings::kX86EptR;
/// EPT write permission bit.
const X86_EPT_W: u64 = aspace_bindings::kX86EptW;
/// EPT execute permission bit.
const X86_EPT_X: u64 = aspace_bindings::kX86EptX;
/// Bitmask covering the EPT memory type field.
const X86_EPT_MEMORY_TYPE_MASK: u64 = aspace_bindings::kX86EptMemoryTypeMask;
/// EPT uncached memory type.
const X86_EPT_UC: u64 = aspace_bindings::kX86EptUc;
/// EPT write-combining memory type.
const X86_EPT_WC: u64 = aspace_bindings::kX86EptWc;
/// EPT write-back memory type.
const X86_EPT_WB: u64 = aspace_bindings::kX86EptWb;

/// Flags for writable KASAN shadow leaf page table entries.
pub const X86_KERNEL_KASAN_RW_PT_FLAGS: u64 = aspace_bindings::kX86KernelKasanRwPtFlags;
/// Flags for writable KASAN shadow page directory entries.
pub const X86_KERNEL_KASAN_PD_FLAGS: u64 = aspace_bindings::kX86KernelKasanPdFlags;

/// Assumed compile-time number of active virtual address bits on x86-64.
const X86_VADDR_BITS: u8 = 48;
zr::static_assert!(X86_VADDR_BITS == vm_bindings::kX86VAddrBits);

/// Sentinel PCID indicating no dedicated PCID is assigned (also used by the kernel aspace).
const MMU_X86_UNUSED_PCID: u16 = 0;

/// Default virtual address width; newer versions fetched during [`early_init`].
static G_MAX_VADDR_WIDTH: BootStatic<u8> = BootStatic::new(48);

/// Default physical address width; newer versions fetched during [`early_init`].
static G_MAX_PADDR_WIDTH: BootStatic<u8> = BootStatic::new(32);

/// True if the system supports 1GB pages.
static SUPPORTS_HUGE_PAGES: BootStatic<bool> = BootStatic::new(false);

/// A global bitmap to track which PCIDs are in use.
type GlobalPcidAllocator = IdAllocator<u16, TrackedMutex, 4096, 1, 64>;
static PCID_ALLOCATOR: LazyInit<GlobalPcidAllocator> = LazyInit::uninit();

/// The physical address of the root page table, initialized during [`early_init`].
static ROOT_PAGE_TABLE_PHYS: BootStatic<usize> = BootStatic::new(0);

/// The physical address of the last entry of the root page table, which covers
/// the upper 512 GiB of the address space.
#[used]
// SAFETY: `upper_512gib_page_table_phys` is a globally unique linker symbol in writable `.bss`
// written once by `start.S` under KASAN before any C or Rust code runs (otherwise it remains
// zero-initialized in `.bss` and is never mutated).
#[unsafe(export_name = "upper_512gib_page_table_phys")]
static UPPER_512GIB_PAGE_TABLE_PHYS: BootStatic<usize> = BootStatic::new(0);

/// Page-aligned wrapper around `UnsafeCell<T>` for KASAN early-boot page tables written by
/// `start.S` before Rust code runs, ensuring writable `.bss` placement with `4096`-byte alignment.
#[cfg(sanitize = "address")]
#[repr(C, align(4096))]
struct KasanAligned<T>(UnsafeCell<T>);

#[cfg(sanitize = "address")]
impl<T> KasanAligned<T> {
    const fn new(val: T) -> Self {
        Self(UnsafeCell::new(val))
    }
}

#[cfg(sanitize = "address")]
// SAFETY: `KasanAligned<T>` has no safe `&self` accessor, so safe code cannot perform
// unsynchronized reads or writes through `&KasanAligned<T>`. `kasan_shadow_pt` and
// `kasan_shadow_pd` are populated by `start.S` and read-only to software thereafter while the CPU
// hardware page-table walker may set Accessed (`A`) bits, and `kasan_zero_page` is mapped
// read-only; wrapping in `UnsafeCell` keeps all three in writable `.bss`.
unsafe impl<T: Send + Sync> Sync for KasanAligned<T> {}

#[cfg(sanitize = "address")]
zr::static_assert!(size_of::<KasanAligned<[u64; NO_OF_PT_ENTRIES]>>() == page::SIZE);
#[cfg(sanitize = "address")]
zr::static_assert!(align_of::<KasanAligned<[u64; NO_OF_PT_ENTRIES]>>() == page::SIZE);
#[cfg(sanitize = "address")]
zr::static_assert!(size_of::<KasanAligned<[u8; page::SIZE]>>() == page::SIZE);
#[cfg(sanitize = "address")]
zr::static_assert!(align_of::<KasanAligned<[u8; page::SIZE]>>() == page::SIZE);

/// Leaf page tables for early-boot KASAN shadow mapping.
#[cfg(sanitize = "address")]
#[used]
// SAFETY: `kasan_shadow_pt` is a globally unique, 4096-byte-aligned linker symbol in writable
// `.bss` populated by `start.S` and read via `extern "C"` in `asan_init_x86.rs`.
#[unsafe(export_name = "kasan_shadow_pt")]
static KASAN_SHADOW_PT: KasanAligned<[u64; NO_OF_PT_ENTRIES]> =
    KasanAligned::new([0; NO_OF_PT_ENTRIES]);

/// Page directories for early-boot KASAN shadow mapping.
#[cfg(sanitize = "address")]
#[used]
// SAFETY: `kasan_shadow_pd` is a globally unique, 4096-byte-aligned linker symbol in writable
// `.bss` populated by `start.S` and read via `extern "C"` in `asan_init_x86.rs`.
#[unsafe(export_name = "kasan_shadow_pd")]
static KASAN_SHADOW_PD: KasanAligned<[u64; NO_OF_PT_ENTRIES]> =
    KasanAligned::new([0; NO_OF_PT_ENTRIES]);

// TODO(https://fxbug.dev/42104852): Share this with the vm::zero_page
/// Zero page mapped read-only across the initial KASAN shadow region.
#[cfg(sanitize = "address")]
#[used]
// SAFETY: `kasan_zero_page` is a globally unique, 4096-byte-aligned linker symbol in writable
// `.bss` referenced by `start.S` during early KASAN shadow setup.
#[unsafe(export_name = "kasan_zero_page")]
static KASAN_ZERO_PAGE: KasanAligned<[u8; page::SIZE]> = KasanAligned::new([0; page::SIZE]);

/// The number of pages occupied by page tables handed off from physboot. This
/// is incremented in [`handoff_page_tables_from_physboot`] below during
/// single-threaded early boot before SMP bringup and read-only thereafter.
static NUM_HANDOFF_MMU_PAGES: BootStatic<u64> = BootStatic::new(0);

/// Returns the maximum physical address width detected on the boot CPU.
#[inline]
pub(super) fn max_paddr_width() -> u8 {
    // SAFETY: `G_MAX_PADDR_WIDTH` is initialized once on CPU 0 in `early_init` before SMP bringup
    // and read-only thereafter.
    unsafe { G_MAX_PADDR_WIDTH.get().read() }
}

/// Returns the maximum virtual address width detected on the boot CPU.
#[inline]
fn max_vaddr_width() -> u8 {
    // SAFETY: `G_MAX_VADDR_WIDTH` is initialized once on CPU 0 in `early_init` before SMP bringup
    // and read-only thereafter.
    unsafe { G_MAX_VADDR_WIDTH.get().read() }
}

/// Returns whether the system supports 1 GiB huge pages.
#[inline]
fn supports_huge_pages() -> bool {
    // SAFETY: `SUPPORTS_HUGE_PAGES` is initialized once on CPU 0 in `early_init` before SMP
    // bringup and read-only thereafter.
    unsafe { SUPPORTS_HUGE_PAGES.get().read() }
}

/// Returns the physical address of the kernel root page table.
#[inline]
fn root_page_table_phys() -> PAddr {
    // SAFETY: `ROOT_PAGE_TABLE_PHYS` is initialized once on CPU 0 in `early_init` before SMP
    // bringup and read-only thereafter.
    PAddr(unsafe { ROOT_PAGE_TABLE_PHYS.get().read() })
}

/// Returns a mutable physmap pointer to the kernel root page table.
#[inline]
fn root_page_table() -> *mut AtomicU64 {
    paddr_to_physmap_mut(root_page_table_phys())
}

/// Returns a pointer to the upper 512 GiB PDP table in the physmap.
#[cfg_attr(sanitize = "address", sanitize(address = "off"))]
pub fn x86_upper_512gib_page_table() -> *mut u64 {
    // SAFETY: `UPPER_512GIB_PAGE_TABLE_PHYS` is written once in `start.S` under KASAN before any
    // C or Rust code runs (otherwise it remains zero-initialized in `.bss` and is never mutated).
    let phys = unsafe { UPPER_512GIB_PAGE_TABLE_PHYS.get().read() };
    paddr_to_physmap_mut(PAddr(phys))
}

/// Returns the number of page table pages handed off from physboot.
#[inline]
fn num_handoff_mmu_pages() -> u64 {
    // SAFETY: `NUM_HANDOFF_MMU_PAGES` is populated during single-threaded early boot handoff
    // before kernel aspace initialization and SMP bringup, and read-only thereafter.
    unsafe { NUM_HANDOFF_MMU_PAGES.get().read() }
}

/// Checks if the virtual address is aligned and canonical.
fn x86_mmu_check_vaddr(vaddr: usize) -> bool {
    // Check to see if the address is PAGE aligned.
    if !page::is_page_rounded(vaddr) {
        return false;
    }

    is_vaddr_canonical(vaddr)
}

/// Checks if the physical address is valid and aligned.
fn x86_mmu_check_paddr(paddr: usize) -> bool {
    // Check to see if the address is PAGE aligned.
    if !page::is_page_rounded(paddr) {
        return false;
    }

    let max_paddr: u64 = 1u64.checked_shl(u32::from(max_paddr_width())).map_or(u64::MAX, |v| v - 1);

    (paddr as u64) <= max_paddr
}

/// Invalidates the local TLB entry for virtual address `addr` using `INVLPG`.
///
/// # Safety
///
/// The caller must ensure that the current privilege level is CPL 0.
#[inline]
unsafe fn invlpg(addr: usize) {
    // SAFETY: Caller guarantees CPL 0. `invlpg` never page-faults, does not modify the stack or
    // flags, and omits `nomem`/`readonly` to act as a compiler memory barrier around page table
    // updates.
    unsafe {
        core::arch::asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags));
    }
}

/// 128-bit descriptor operand for the x86 `INVPCID` instruction.
#[repr(C)]
struct InvpcidDescriptor {
    pcid: u64,
    address: u64,
}

zr::static_assert!(size_of::<InvpcidDescriptor>() == 16);
zr::static_assert!(align_of::<InvpcidDescriptor>() == 8);
zr::static_assert!(offset_of!(InvpcidDescriptor, pcid) == 0);
zr::static_assert!(offset_of!(InvpcidDescriptor, address) == 8);

/// Executes the x86 `INVPCID` instruction with the given descriptor and invalidation mode.
///
/// # Safety
///
/// The caller must ensure that:
/// - The current privilege level is CPL 0 and the CPU supports `INVPCID`.
/// - `mode <= 3`, `desc.pcid < 4096`, `desc.address` is canonical when `mode == 0`, and
///   `CR4.PCIDE == 1` whenever `mode` is `0` or `1` with `desc.pcid != 0`.
#[inline]
unsafe fn invpcid(desc: InvpcidDescriptor, mode: u64) {
    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, and valid `mode`/`desc` operands.
    // `InvpcidDescriptor` is `#[repr(C)]` (16 bytes), and omitting `nomem`/`readonly` ensures
    // `desc` is materialized in memory and orders surrounding page table writes.
    unsafe {
        core::arch::asm!(
            "invpcid {}, [{}]",
            in(reg) mode,
            in(reg) &desc,
            options(nostack, preserves_flags),
        );
    }
}

/// Invalidates a single non-global TLB entry for `(addr, pcid)` on the current CPU (`INVPCID` mode
/// 0).
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `INVPCID` is supported, `addr` is canonical,
/// `pcid < 4096`, and `CR4.PCIDE == 1` if `pcid != 0`.
#[inline]
unsafe fn invpcid_va_pcid(addr: usize, pcid: u16) {
    // Mode 0 of INVPCID takes both the virtual address + pcid and locally shoots
    // down non global pages with it on the current cpu.
    let mode: u64 = 0;
    let desc = InvpcidDescriptor { pcid: u64::from(pcid), address: addr as u64 };

    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, canonical `addr`, `pcid < 4096`, and
    // `CR4.PCIDE == 1` when `pcid != 0`.
    unsafe { invpcid(desc, mode) };
}

/// Invalidates all non-global TLB entries tagged with `pcid` on the current CPU (`INVPCID` mode 1).
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `INVPCID` is supported, `pcid < 4096`, and
/// `CR4.PCIDE == 1` if `pcid != 0`.
#[inline]
unsafe fn invpcid_pcid_all(pcid: u16) {
    // Mode 1 of INVPCID takes only the pcid and locally shoots down all non global
    // pages tagged with it on the current cpu.
    let mode: u64 = 1;
    let desc = InvpcidDescriptor { pcid: u64::from(pcid), address: 0 };

    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, `pcid < 4096`, and `CR4.PCIDE == 1`
    // when `pcid != 0`.
    unsafe { invpcid(desc, mode) };
}

/// Invalidates all TLB entries across all PCIDs, including global pages (`INVPCID` mode 2).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `INVPCID` is supported.
#[inline]
unsafe fn invpcid_all_including_global() {
    // Mode 2 of INVPCID shoots down all tlb entries in all pcids including global pages
    // on the current cpu.
    let mode: u64 = 2;
    let desc = InvpcidDescriptor { pcid: 0, address: 0 };

    // SAFETY: Caller guarantees CPL 0 and `INVPCID` support; mode 2 accepts a zeroed descriptor.
    unsafe { invpcid(desc, mode) };
}

/// Invalidates all TLB entries across all PCIDs, excluding global pages (`INVPCID` mode 3).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `INVPCID` is supported.
#[inline]
unsafe fn invpcid_all_excluding_global() {
    // Mode 3 of INVPCID shoots down all tlb entries in all pcids excluding global pages
    // on the current cpu.
    let mode: u64 = 3;
    let desc = InvpcidDescriptor { pcid: 0, address: 0 };

    // SAFETY: Caller guarantees CPL 0 and `INVPCID` support; mode 3 accepts a zeroed descriptor.
    unsafe { invpcid(desc, mode) };
}

/// Invalidates all TLB entries for the given PCID, excluding global entries.
///
/// # Safety
///
/// The caller must ensure that CPL is 0, interrupts are disabled (`ints_disabled()`, so the
/// `CR3` read-rewrite sequence cannot be preempted or race with an address-space switch), and
/// `feature::early_init_percpu` has completed. If `pcid != MMU_X86_UNUSED_PCID` and `INVPCID` is
/// supported, `pcid < 4096` and `CR4.PCIDE == 1` must hold.
unsafe fn tlb_nonglobal_invalidate(pcid: u16) {
    if feature::x86_feature_invpcid() {
        // If using PCID, make sure we invalidate all entries in all PCIDs.
        // If just using INVPCID, take advantage of the fancier instruction.
        if pcid != MMU_X86_UNUSED_PCID {
            // SAFETY: Caller guarantees CPL 0, `pcid < 4096`, and `CR4.PCIDE == 1`, and
            // `x86_feature_invpcid()` confirmed `INVPCID` support.
            unsafe { invpcid_pcid_all(pcid) };
        } else {
            // SAFETY: Caller guarantees CPL 0, and `x86_feature_invpcid()` confirmed `INVPCID`.
            unsafe { invpcid_all_excluding_global() };
        }
    } else {
        // Read CR3 and immediately write it back.
        let cr3 = CR3.read();
        // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`), so `CR3`
        // cannot change between read and write; rewriting the current `CR3` value preserves the
        // active page tables while flushing non-global TLB entries.
        unsafe { CR3.write(cr3) };
    }
}

/// Invalidates all TLB entries for all contexts, including global entries.
///
/// # Safety
///
/// The caller must ensure that CPL is 0, interrupts are disabled (`ints_disabled()`, so the
/// `CR4.PGE` toggle cannot be preempted or observe concurrent `CR4` updates),
/// `feature::early_init_percpu` has completed, and if `INVPCID` is not supported, `CR4.PGE` is
/// currently enabled.
unsafe fn tlb_global_invalidate() {
    if feature::x86_feature_invpcid() {
        // If using PCID, make sure we invalidate all entries in all PCIDs.
        // If just using INVPCID, take advantage of the fancier instruction.
        // SAFETY: Caller guarantees CPL 0, and `x86_feature_invpcid()` confirmed `INVPCID`.
        unsafe { invpcid_all_including_global() };
    } else {
        // See Intel 3A section 4.10.4.1
        let mut cr4 = CR4.read();
        debug_assert!(cr4.pge()); // Global pages *must* be enabled.
        cr4.set_pge(false);
        // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`), so no
        // interrupt or context switch can run while `CR4.PGE` is transiently cleared; clearing
        // `CR4.PGE` flushes all TLB entries including global entries.
        unsafe { CR4.write(cr4) };
        cr4.set_pge(true);
        // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`); restoring
        // `CR4.PGE` re-enables global pages without racing with other `CR4` updates.
        unsafe { CR4.write(cr4) };
    }
}

/// Panics when an unrecognized page table flag pattern is encountered during flag translation.
#[cold]
#[inline(never)]
fn panic_unexpected_flags(flags: PtFlags) -> ! {
    panic!("Unexpected flags {flags:x}");
}

/// Panics when [`PageTablePolicy::supports_page_size`] is invoked for `PageTableLevel::PtL`.
#[cold]
#[inline(never)]
fn panic_unreachable_supports_page_size() -> ! {
    panic!("Unreachable case in supports_page_size");
}

/// Policy for standard x86-64 CPU page tables.
struct MmuPolicy {
    /// If true, all mappings will have the global bit set.
    use_global_mappings: bool,
}

impl MmuPolicy {
    fn new(use_global_mappings: bool) -> Self {
        Self { use_global_mappings }
    }

    /// Out-of-line implementation of [`PageTablePolicy::tlb_invalidate`] omitting the lock token
    /// reference so callers can dead-argument-eliminate `token`.
    ///
    /// # Safety
    ///
    /// Caller must hold `pt.lock` and uphold all preconditions of
    /// [`PageTablePolicy::tlb_invalidate`].
    #[inline(never)]
    unsafe fn tlb_invalidate_impl(
        &self,
        pt: &X86PageTable<Self>,
        pending: &PendingTlbInvalidation,
    ) {
        debug_assert!(pending.count() != 0 || pending.full_shootdown);

        TLB_INVALIDATIONS_SENT.add(1);

        // SAFETY: Caller guarantees `pt` is initialized with `pt.ctx()` pointing to a live
        // owning `X86ArchVmAspace` for the duration of this call.
        let aspace = unsafe { &*pt.ctx() };
        let root_ptable_phys = pt.phys();
        let pcid = aspace.pcid();

        // If this is a restricted aspace, then get the pointer to the associated unified aspace.
        let mut unified_aspace: Option<&X86ArchVmAspace> = None;
        let mut unified_pcid: u16 = MMU_X86_UNUSED_PCID;
        let mut unified_ptable_phys = PAddr(0);
        if pt.is_restricted()
            // SAFETY: `pt.is_restricted()` holds and caller guarantees `pt.lock` is held for the
            // duration of this call.
            && let Some(unified_pt) = unsafe { pt.unified_pt_locked() }
        {
            // SAFETY: `unified_pt` is kept live while `pt.lock` is held, and its `ctx()` points
            // to its owning `X86ArchVmAspace`.
            let u_aspace = unsafe { &*unified_pt.ctx() };
            unified_aspace = Some(u_aspace);
            unified_pcid = u_aspace.pcid();
            unified_ptable_phys = unified_pt.phys();
        }

        let is_shared = pt.is_shared();
        let mut task_target_mask: cpu_mask_t = 0;
        let mut task_target_unified_mask: cpu_mask_t = 0;

        let target: MpIpiTarget;
        let target_mask: cpu_mask_t;
        // We need to send the TLB invalidate to all CPUs if this aspace is shared because
        // `active_cpus` is inaccurate in that case (another CPU may be running a unified aspace
        // with these shared mappings).
        // TODO(https://fxbug.dev/319324081): Replace this global broadcast for shared aspaces with
        // a more targeted one once shared aspaces keep track of all the CPUs they are on.
        // TODO(https://fxbug.dev/590514213): Force `MpIpiTarget::All` (and global full shootdowns)
        // when `self.use_global_mappings` is set so unlinking a non-global intermediate kernel
        // table on OOM rollback does not take the `active_cpus()` mask branch.
        if is_shared || pending.contains_global {
            target = MpIpiTarget::All;
            target_mask = 0;
        } else {
            target = MpIpiTarget::Mask;
            // Target only CPUs this aspace is active on. It may be the case that some other CPU
            // will become active in it after this load, or will have left it just before this
            // load. In the absence of PCIDs there are two cases:
            //  1. It is becoming active after the write to the page table, so it will see the
            //     change.
            //  2. It will get a potentially spurious request to flush.
            // With PCIDs we need additional handling for case (1), since an inactive CPU might
            // have old entries cached and so may not see the change, and case (2) is no longer
            // spurious. See additional comments in next if block.
            // If this is a restricted aspace, then we also need to send IPIs to any core that is
            // running the associated unified aspace.
            task_target_mask = aspace.active_cpus();
            if let Some(u_aspace) = unified_aspace {
                task_target_unified_mask = u_aspace.active_cpus();
            }

            if feature::x86_feature_pcid_enabled() {
                // Only the kernel aspace uses the 0 pcid, and all its mappings are global and so
                // would have forced an `MpIpiTarget::All` above.
                debug_assert_ne!(pcid, MMU_X86_UNUSED_PCID);
                // Mark all cpus as being dirty that aren't in this mask. This will force a TLB
                // flush on the next context switch on that cpu. If this is a restricted aspace,
                // then we need to mark the PCID of the associated unified aspace as dirty as well.
                aspace.mark_pcid_dirty_cpus(!task_target_mask);
                if let Some(u_aspace) = unified_aspace {
                    debug_assert_ne!(unified_pcid, MMU_X86_UNUSED_PCID);
                    u_aspace.mark_pcid_dirty_cpus(!task_target_unified_mask);
                }

                // At this point we have CPUs in our `task_target_mask` that we're going to IPI,
                // and any CPUs not in `task_target_mask` that will at some point in the future
                // become active and see the dirty bit.
                //
                // This is, however, not all CPUs, as there might be CPUs that are not in
                // `task_target_mask`, but became active before we could set the dirty bit. To
                // account for these CPUs we read `active_cpus` again and OR with the previous
                // `task_target_mask`. It is possible that we might now both IPI a core and have it
                // flush on load due to the dirty bit, however this is a very unlikely race
                // condition and so will not be expensive in practice.
                //
                // Note that any CPU that manages to become active after we read `task_target_mask`
                // and stop being active before we read it again below does not matter, since the
                // dirty bit is still set and so when it eventually runs again it will still clear
                // the PCID.
                //
                // Additionally, if this is a restricted aspace, we must also send an IPI to any
                // core that is running the associated unified aspace and came online between when
                // we set the PCIDs to be dirty and now.
                task_target_mask |= aspace.active_cpus();
                if let Some(u_aspace) = unified_aspace {
                    task_target_unified_mask |= u_aspace.active_cpus();
                }
            }
            target_mask = task_target_mask | task_target_unified_mask;
        }

        // Task used for invalidating a TLB entry on each CPU.
        let tlb_invalidate_page_task = move || {
            debug_assert!(crate::arch_rs::ints_disabled());

            let current_root_ptable = PAddr(CR3.read().base() as usize);
            let curr_cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());

            TLB_INVALIDATIONS_RECEIVED.add(1);

            // This invalidation doesn't apply to this CPU if:
            // - PCID feature is not being used
            // - It doesn't contain any global pages (ie, isn't the kernel)
            // - The CPU's aspace (determined using the root page table in cr3) is neither the
            //   target aspace nor the associated unified aspace (if there is one).
            // - This is not a shared mapping invalidation.
            if !feature::x86_feature_pcid_enabled()
                && !pending.contains_global
                && root_ptable_phys != current_root_ptable
                && unified_ptable_phys != current_root_ptable
                && !is_shared
            {
                TLB_INVALIDATIONS_RECEIVED_INVALID.add(1);
                return;
            }

            // Handle full shootdowns of the TLB. This happens anytime `full_shootdown` is set and
            // whenever this is a TLB invalidation of a shared entry.
            if pending.full_shootdown || is_shared {
                if pending.contains_global {
                    TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.add(1);
                    // SAFETY: `mp::sync_exec` executes this callback at CPL 0 with interrupts
                    // disabled (`ints_disabled()`), and caller guarantees `early_init_percpu` has
                    // completed and `CR4.PGE` is enabled.
                    unsafe { tlb_global_invalidate() };
                } else {
                    TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED.add(1);
                    if is_shared || !feature::x86_feature_pcid_enabled() {
                        // Run a nonglobal invalidation across all PCIDs if:
                        // * We are invalidating an entry from a shared aspace, which runs under
                        //   many different PCIDs.
                        // * PCIDs are disabled.
                        // SAFETY: `mp::sync_exec` executes this callback at CPL 0 with interrupts
                        // disabled (`ints_disabled()`) after `early_init_percpu`.
                        unsafe { tlb_nonglobal_invalidate(MMU_X86_UNUSED_PCID) };
                    } else {
                        if (curr_cpu_bit & task_target_mask) != 0 {
                            // SAFETY: `mp::sync_exec` executes this callback at CPL 0 with
                            // interrupts disabled (`ints_disabled()`), and caller guarantees
                            // `pcid < 4096` and `CR4.PCIDE == 1` (PCID enabled).
                            unsafe { tlb_nonglobal_invalidate(pcid) };
                        }
                        if (curr_cpu_bit & task_target_unified_mask) != 0 {
                            debug_assert_ne!(unified_pcid, MMU_X86_UNUSED_PCID);
                            // If there's an associated unified PCID, invalidate that PCID too.
                            // SAFETY: `mp::sync_exec` executes this callback at CPL 0 with
                            // interrupts disabled (`ints_disabled()`), and caller guarantees
                            // `unified_pcid < 4096` and `CR4.PCIDE == 1`.
                            unsafe { tlb_nonglobal_invalidate(unified_pcid) };
                        }
                    }
                }
                return;
            }

            // If not a full shootdown, then iterate through a list of pages and handle
            // them individually.
            for item in pending.items() {
                let raw_level = item.page_level();
                if raw_level > PageTableLevel::PdpL as u8 {
                    core::hint::cold_path();
                    match PageTableLevel::from_u8(raw_level) {
                        PageTableLevel::Pml4L => panic!("Pml4L invld found; should not be here"),
                        PageTableLevel::PdpL | PageTableLevel::PdL | PageTableLevel::PtL => {
                            unreachable!();
                        }
                    }
                }
                // Terminal entry is being asked to be flushed.
                if item.is_global() || pcid == MMU_X86_UNUSED_PCID {
                    // If this is a global page or does not belong to a special PCID, then
                    // use an invlpg instruction to invalidate the address of the page.
                    // SAFETY: Running in the kernel at CPL 0.
                    unsafe { invlpg(item.addr().0) };
                } else {
                    // This item does not contain a global page and has a valid PCID.
                    // Start by invalidating the target PCID if it is running (or has run)
                    // on this CPU.
                    if (curr_cpu_bit & task_target_mask) != 0 {
                        if root_ptable_phys == current_root_ptable {
                            // If the CPU we're running on is running the target aspace,
                            // then run an invlpg to flush the address from our TLB.
                            // SAFETY: Running in the kernel at CPL 0.
                            unsafe { invlpg(item.addr().0) };
                        } else {
                            // In this case, the target aspace is not actively running on
                            // this CPU, but we know that the CPU ran this aspace in the
                            // past. Therefore, we have to flush this PCID using an
                            // invpcid.
                            // SAFETY: `pcid != MMU_X86_UNUSED_PCID` implies PCID+INVPCID
                            // are supported and enabled (`CR4.PCIDE == 1`), `pcid < 4096`,
                            // and caller guarantees `item.addr()` is canonical.
                            unsafe { invpcid_va_pcid(item.addr().0, pcid) };
                        }
                    }

                    // Now, check if there is an associated unified aspace and if it has
                    // run on this CPU.
                    if (curr_cpu_bit & task_target_unified_mask) != 0 {
                        if unified_ptable_phys == current_root_ptable {
                            // If the unified aspace is currently active on this CPU, then
                            // just run an invlpg to flush the entry.
                            // SAFETY: Running in the kernel at CPL 0.
                            unsafe { invlpg(item.addr().0) };
                        } else {
                            debug_assert_ne!(unified_pcid, MMU_X86_UNUSED_PCID);
                            // In this case, a unified aspace exists but is not currently
                            // active on this CPU. However, we know that this CPU has run
                            // the unified aspace in the past, so flush its PCID using an
                            // invpcid.
                            // SAFETY: `unified_pcid != MMU_X86_UNUSED_PCID` implies
                            // PCID+INVPCID are supported and enabled (`CR4.PCIDE == 1`),
                            // `unified_pcid < 4096`, and caller guarantees `item.addr()`
                            // is canonical.
                            unsafe { invpcid_va_pcid(item.addr().0, unified_pcid) };
                        }
                    }
                }
            }
        };

        // SAFETY: `MpIpiTarget::All` and `MpIpiTarget::Mask` do not require interrupts to be
        // disabled, and `mp::sync_exec` executes `tlb_invalidate_page_task` synchronously with
        // interrupts disabled on every targeted CPU.
        unsafe { mp::sync_exec(target, target_mask, tlb_invalidate_page_task) };
    }
}

// SAFETY:
// - `intermediate_flags()` returns `X86_MMU_PG_RW | X86_MMU_PG_U` (neither `X86_MMU_PG_PS` nor
//   any bit in `X86_PG_FRAME`).
// - `terminal_flags()` sets only permission, global, NX, and level-appropriate PAT bits without
//   overlapping physical frame bits, and `split_flags()` only clears `X86_MMU_PG_PS` and relocates
//   `X86_MMU_PG_LARGE_PAT` to `X86_MMU_PG_PTE_PAT` at `PdL` without corrupting physical frame bits.
// - `tlb_invalidate()` calls `mp::sync_exec`, synchronously invalidating all queued entries (or
//   performing a full shootdown) on all affected CPUs and marking inactive CPUs' PCIDs dirty before
//   returning.
unsafe impl PageTablePolicy for MmuPolicy {
    type Context = X86ArchVmAspace;

    #[inline]
    fn top_level(&self) -> PageTableLevel {
        PageTableLevel::Pml4L
    }

    #[inline]
    fn allowed_flags(&self, flags: ArchMmuFlags) -> bool {
        (flags & ARCH_MMU_FLAG_PERM_READ) != 0
    }

    #[inline]
    fn check_paddr(&self, paddr: PAddr) -> bool {
        x86_mmu_check_paddr(paddr.0)
    }

    #[inline]
    fn check_vaddr(&self, vaddr: VAddr) -> bool {
        x86_mmu_check_vaddr(vaddr.0)
    }

    #[inline]
    fn supports_page_size(&self, level: PageTableLevel) -> bool {
        debug_assert!(level != PageTableLevel::PtL);
        match level {
            PageTableLevel::PdL => true,
            PageTableLevel::PdpL => supports_huge_pages(),
            PageTableLevel::Pml4L => false,
            PageTableLevel::PtL => panic_unreachable_supports_page_size(),
        }
    }

    #[inline]
    fn intermediate_flags(&self) -> IntermediatePtFlags {
        X86_MMU_PG_RW | X86_MMU_PG_U
    }

    fn terminal_flags(&self, level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
        let mut terminal_flags: PtFlags = 0;

        if (flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
            terminal_flags |= X86_MMU_PG_RW;
        }
        if (flags & ARCH_MMU_FLAG_PERM_USER) != 0 {
            terminal_flags |= X86_MMU_PG_U;
        }
        if self.use_global_mappings {
            terminal_flags |= X86_MMU_PG_G;
        }
        if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) == 0 {
            terminal_flags |= X86_MMU_PG_NX;
        }

        if level != PageTableLevel::PtL {
            match flags & ARCH_MMU_FLAG_CACHE_MASK {
                ARCH_MMU_FLAG_CACHED => terminal_flags |= X86_MMU_LARGE_PAT_WRITEBACK,
                ARCH_MMU_FLAG_UNCACHED_DEVICE | ARCH_MMU_FLAG_UNCACHED => {
                    terminal_flags |= X86_MMU_LARGE_PAT_UNCACHABLE;
                }
                ARCH_MMU_FLAG_WRITE_COMBINING => {
                    terminal_flags |= X86_MMU_LARGE_PAT_WRITE_COMBINING;
                }
                _ => panic_unexpected_flags(PtFlags::from(flags)),
            }
        } else {
            match flags & ARCH_MMU_FLAG_CACHE_MASK {
                ARCH_MMU_FLAG_CACHED => terminal_flags |= X86_MMU_PTE_PAT_WRITEBACK,
                ARCH_MMU_FLAG_UNCACHED_DEVICE | ARCH_MMU_FLAG_UNCACHED => {
                    terminal_flags |= X86_MMU_PTE_PAT_UNCACHABLE;
                }
                ARCH_MMU_FLAG_WRITE_COMBINING => {
                    terminal_flags |= X86_MMU_PTE_PAT_WRITE_COMBINING;
                }
                _ => panic_unexpected_flags(PtFlags::from(flags)),
            }
        }

        terminal_flags
    }

    fn split_flags(&self, level: PageTableLevel, mut flags: PtFlags) -> PtFlags {
        debug_assert!(level != PageTableLevel::Pml4L && level != PageTableLevel::PtL);
        debug_assert!((flags & X86_MMU_PG_PS) != 0);
        if level == PageTableLevel::PdL {
            // Note: Clear PS before the check below; the PAT bit for a PTE is the
            // same as the PS bit for a higher table entry.
            flags &= !X86_MMU_PG_PS;

            // If the larger page had the PAT flag set, make sure it's
            // transferred to the different index for a PTE.
            if (flags & X86_MMU_PG_LARGE_PAT) != 0 {
                flags &= !X86_MMU_PG_LARGE_PAT;
                flags |= X86_MMU_PG_PTE_PAT;
            }
        }
        flags
    }

    /// # Safety
    ///
    /// Caller must uphold the preconditions of [`PageTablePolicy::tlb_invalidate`].
    #[inline]
    unsafe fn tlb_invalidate(
        &self,
        pt: &X86PageTable<Self>,
        _token: &LockToken<'_, X86PageTableLockClass<Self>>,
        pending: &PendingTlbInvalidation,
    ) {
        // SAFETY: `_token` proves `pt.lock` is held and caller upholds all remaining
        // `PageTablePolicy::tlb_invalidate` preconditions.
        unsafe { self.tlb_invalidate_impl(pt, pending) };
    }

    #[inline]
    fn pt_flags_to_mmu_flags(&self, flags: PtFlags, level: PageTableLevel) -> ArchMmuFlags {
        let mut mmu_flags: ArchMmuFlags = ARCH_MMU_FLAG_PERM_READ;

        if (flags & X86_MMU_PG_RW) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE;
        }
        if (flags & X86_MMU_PG_U) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_USER;
        }
        if (flags & X86_MMU_PG_NX) == 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
        }

        if level != PageTableLevel::PtL {
            match flags & X86_MMU_LARGE_PAT_MASK {
                X86_MMU_LARGE_PAT_WRITEBACK => mmu_flags |= ARCH_MMU_FLAG_CACHED,
                X86_MMU_LARGE_PAT_UNCACHABLE => mmu_flags |= ARCH_MMU_FLAG_UNCACHED,
                X86_MMU_LARGE_PAT_WRITE_COMBINING => mmu_flags |= ARCH_MMU_FLAG_WRITE_COMBINING,
                _ => panic_unexpected_flags(flags),
            }
        } else {
            match flags & X86_MMU_PTE_PAT_MASK {
                X86_MMU_PTE_PAT_WRITEBACK => mmu_flags |= ARCH_MMU_FLAG_CACHED,
                X86_MMU_PTE_PAT_UNCACHABLE => mmu_flags |= ARCH_MMU_FLAG_UNCACHED,
                X86_MMU_PTE_PAT_WRITE_COMBINING => mmu_flags |= ARCH_MMU_FLAG_WRITE_COMBINING,
                _ => panic_unexpected_flags(flags),
            }
        }
        mmu_flags
    }
}

impl X86PageTable<MmuPolicy> {
    /// Initialize the kernel page table, assigning the given context to it.
    /// This page table is special in that its mappings all have the G (global) bit set,
    /// and are expected to be aliased across all page tables used in the normal MMU.
    /// See [`Self::alias_kernel_mappings`].
    ///
    /// It is safe to write `pages` without holding `lock` since this is part of object
    /// construction.
    ///
    /// # Safety
    ///
    /// Must be called once during single-threaded kernel aspace initialization after
    /// [`early_init`] and [`handoff_page_tables_from_physboot`] (so `root_page_table_phys()` is
    /// backed by a PMM `VmPage` in `VmPageState::MMU` state), with `ctx` valid for the lifetime of
    /// the kernel aspace.
    unsafe fn init_kernel(&self, ctx: *const X86ArchVmAspace) {
        // SAFETY: Caller guarantees single-threaded kernel initialization after `early_init` and
        // `handoff_page_tables_from_physboot`, so `root_page_table_phys()` has a backing PMM
        // `VmPage` in `VmPageState::MMU` state.
        unsafe {
            self.init_existing(ctx, root_page_table_phys(), num_handoff_mmu_pages() as usize);
        }
    }

    /// Used for normal MMU page tables so they can share the high kernel mapping.
    ///
    /// # Safety
    ///
    /// - [`early_init`] must have completed so `root_page_table()` returns a valid 512-entry
    ///   kernel PML4 table in the physmap.
    /// - `self` must be initialized and not concurrently destroyed so `self.virt()` remains a
    ///   valid 512-entry physmap PML4 table for the duration of the call.
    /// - No concurrent writers may modify upper-half entries
    ///   `(NO_OF_PT_ENTRIES / 2)..NO_OF_PT_ENTRIES` of `self.virt()`.
    unsafe fn alias_kernel_mappings(&self) {
        // SAFETY: Caller guarantees `early_init` completed and `self` is initialized and not
        // concurrently destroyed, so both `root_page_table()` and `self.virt()` point to valid,
        // 8-byte-aligned `NO_OF_PT_ENTRIES`-entry PML4 tables in the physmap.
        let upper_half = unsafe { &*root_page_table().cast::<[AtomicU64; NO_OF_PT_ENTRIES]>() };
        // SAFETY: Same as above for `self.virt()`.
        let virt = unsafe { &*self.virt().cast::<[AtomicU64; NO_OF_PT_ENTRIES]>() };
        // Copy the kernel portion of it from the root kernel pt.
        for i in (NO_OF_PT_ENTRIES / 2)..NO_OF_PT_ENTRIES {
            // Relaxed load prevents data races with hardware A/D updates on the live kernel PML4;
            // Release store orders the entry before hardware walks.
            let entry = upper_half[i].load(Ordering::Relaxed);
            virt[i].store(entry, Ordering::Release);
        }
    }
}

/// Policy for Intel's Extended Page Tables (EPT), for use in virtualization.
struct EptPolicy;

impl EptPolicy {
    /// Out-of-line implementation of [`PageTablePolicy::tlb_invalidate`] omitting the lock token
    /// reference so callers can dead-argument-eliminate `token`.
    #[inline(never)]
    fn tlb_invalidate_impl(&self, pt: &X86PageTable<Self>, pending: &PendingTlbInvalidation) {
        debug_assert!(pending.count() != 0 || pending.full_shootdown);

        EPT_TLB_INVALIDATIONS.add(1);

        // Target all CPUs with a context invalidation since we do not know what CPUs have this EPT
        // active. We cannot use `active_cpus()` because it is only updated by `context_switch`,
        // which does not get called for guests, and also EPT mappings persist even if a guest is
        // not presently executing. In general unmap operations on EPTs should be extremely rare and
        // not in any common path, so this inefficiency is not disastrous in the short term.
        // Similarly, since this is an infrequent operation, we do not attempt to invalidate any
        // individual entries, but just blow away the whole context.
        // TODO(adanis): Track what CPUs the VCPUs using this EPT are migrated to and only IPI that
        // subset.
        let eptp = ept_pointer_from_pml4(pt.phys().0);
        broadcast_invept(eptp);
    }
}

// SAFETY:
// - `SUPPORTS_UNIFIED` is `false`, and `EptPolicy` page tables are never initialized as
//   `Restricted`, `Shared`, or `Unified`.
// - `intermediate_flags()` returns `X86_EPT_R | X86_EPT_W | X86_EPT_X` (bits 0..=2; neither
//   `X86_MMU_PG_PS` nor any bit in `X86_PG_FRAME`).
// - `terminal_flags()` sets only EPT permission and memory-type bits (bits 0..=5), and
//   `split_flags()` returns the caller-masked flag bits unchanged without corrupting physical
//   frame bits.
// - `tlb_invalidate()` calls `broadcast_invept`, which synchronously invalidates the EPT context
//   across all CPUs whenever any guest exists (`NUM_GUESTS != 0`). When `NUM_GUESTS == 0`, VMX is
//   disabled on all CPUs so no EPT translations are active, and re-enabling VMX performs a global
//   context invalidation before any guest runs.
unsafe impl PageTablePolicy for EptPolicy {
    type Context = X86ArchVmAspace;
    const SUPPORTS_UNIFIED: bool = false;

    #[inline]
    fn top_level(&self) -> PageTableLevel {
        PageTableLevel::Pml4L
    }

    #[inline]
    fn allowed_flags(&self, flags: ArchMmuFlags) -> bool {
        (flags & ARCH_MMU_FLAG_PERM_READ) != 0
    }

    #[inline]
    fn check_paddr(&self, paddr: PAddr) -> bool {
        x86_mmu_check_paddr(paddr.0)
    }

    #[inline]
    fn check_vaddr(&self, vaddr: VAddr) -> bool {
        x86_mmu_check_vaddr(vaddr.0)
    }

    #[inline]
    fn supports_page_size(&self, level: PageTableLevel) -> bool {
        debug_assert!(level != PageTableLevel::PtL);
        match level {
            PageTableLevel::PdL => vmx_ept_supports_large_pages(),
            PageTableLevel::PdpL | PageTableLevel::Pml4L => false,
            PageTableLevel::PtL => panic_unreachable_supports_page_size(),
        }
    }

    #[inline]
    fn intermediate_flags(&self) -> IntermediatePtFlags {
        X86_EPT_R | X86_EPT_W | X86_EPT_X
    }

    fn terminal_flags(&self, _level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
        let mut terminal_flags: PtFlags = 0;

        if (flags & ARCH_MMU_FLAG_PERM_READ) != 0 {
            terminal_flags |= X86_EPT_R;
        }
        if (flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
            terminal_flags |= X86_EPT_W;
        }
        if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
            terminal_flags |= X86_EPT_X;
        }

        match flags & ARCH_MMU_FLAG_CACHE_MASK {
            ARCH_MMU_FLAG_CACHED => terminal_flags |= X86_EPT_WB,
            ARCH_MMU_FLAG_UNCACHED_DEVICE | ARCH_MMU_FLAG_UNCACHED => {
                terminal_flags |= X86_EPT_UC;
            }
            ARCH_MMU_FLAG_WRITE_COMBINING => terminal_flags |= X86_EPT_WC,
            _ => panic_unexpected_flags(PtFlags::from(flags)),
        }

        terminal_flags
    }

    #[inline]
    fn split_flags(&self, level: PageTableLevel, flags: PtFlags) -> PtFlags {
        debug_assert!(level != PageTableLevel::Pml4L && level != PageTableLevel::PtL);
        // We don't need to relocate any flags on split for EPT.
        flags
    }

    /// # Safety
    ///
    /// Caller must uphold the preconditions of [`PageTablePolicy::tlb_invalidate`].
    #[inline]
    unsafe fn tlb_invalidate(
        &self,
        pt: &X86PageTable<Self>,
        _token: &LockToken<'_, X86PageTableLockClass<Self>>,
        pending: &PendingTlbInvalidation,
    ) {
        self.tlb_invalidate_impl(pt, pending);
    }

    #[inline]
    fn pt_flags_to_mmu_flags(&self, flags: PtFlags, _level: PageTableLevel) -> ArchMmuFlags {
        let mut mmu_flags: ArchMmuFlags = 0;

        if (flags & X86_EPT_R) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_READ;
        }
        if (flags & X86_EPT_W) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE;
        }
        if (flags & X86_EPT_X) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
        }

        match flags & X86_EPT_MEMORY_TYPE_MASK {
            X86_EPT_WB => mmu_flags |= ARCH_MMU_FLAG_CACHED,
            X86_EPT_UC => mmu_flags |= ARCH_MMU_FLAG_UNCACHED,
            X86_EPT_WC => mmu_flags |= ARCH_MMU_FLAG_WRITE_COMBINING,
            _ => panic_unexpected_flags(flags),
        }

        mmu_flags
    }
}

/// Embedded storage holding either a standard MMU page table or a guest EPT page table in place.
union PageTableStorage {
    mmu: ManuallyDrop<X86PageTable<MmuPolicy>>,
    ept: ManuallyDrop<X86PageTable<EptPolicy>>,
}

/// Borrowed typed view into a [`PageTable`]'s active MMU or EPT variant.
enum PageTableRef<'a> {
    Mmu(&'a X86PageTable<MmuPolicy>),
    Ept(&'a X86PageTable<EptPolicy>),
}

/// Tagged, pinned in-place container for either an MMU or EPT [`X86PageTable`].
#[pin_data(PinnedDrop)]
struct PageTable {
    #[pin]
    storage: PageTableStorage,
    is_ept: bool,
    /// Ensures `PageTable` is `!Unpin` independently of `PageTableStorage`'s union fields while
    /// remaining FFI-safe (`PhantomData<PhantomPinned>` inherits `!Unpin` from `PhantomPinned`).
    #[pin]
    _pinned: PhantomData<PhantomPinned>,
}

impl PageTable {
    /// Initializes either an MMU or EPT [`X86PageTable`] strictly in place based on `is_ept`.
    ///
    /// # Safety
    ///
    /// `test_paf` must satisfy [`X86PageTable::new_init`]'s PMM page-allocation contract.
    unsafe fn init(
        is_ept: bool,
        use_global_mappings: bool,
        test_paf: Option<PageAllocFn>,
    ) -> impl PinInit<Self> {
        // SAFETY: `pin_init_from_closure` guarantees `slot` is valid, properly aligned storage for
        // `Self` that remains pinned until `PinnedDrop::drop` runs, and caller guarantees
        // `test_paf` satisfies `X86PageTable::new_init`'s PMM contract. All fields (`is_ept`,
        // `_pinned`, and the selected union variant) are initialized in place before returning
        // `Ok(())`.
        unsafe {
            pin_init_from_closure(move |slot: *mut Self| {
                (&raw mut (*slot).is_ept).write(is_ept);
                (&raw mut (*slot)._pinned).write(PhantomData);
                let storage_ptr = &raw mut (*slot).storage;
                if is_ept {
                    let field: *mut X86PageTable<EptPolicy> = (&raw mut (*storage_ptr).ept).cast();
                    let Ok(()) = X86PageTable::new_init(EptPolicy, test_paf).__pinned_init(field);
                } else {
                    let field: *mut X86PageTable<MmuPolicy> = (&raw mut (*storage_ptr).mmu).cast();
                    let Ok(()) =
                        X86PageTable::new_init(MmuPolicy::new(use_global_mappings), test_paf)
                            .__pinned_init(field);
                }
                Ok(())
            })
        }
    }

    /// Returns a borrowed typed view of the active page table variant.
    #[inline]
    fn as_ref(&self) -> PageTableRef<'_> {
        if self.is_ept {
            // SAFETY: `self.is_ept` guarantees the `ept` union variant is active and initialized.
            PageTableRef::Ept(unsafe { &self.storage.ept })
        } else {
            // SAFETY: `!self.is_ept` guarantees the `mmu` union variant is active and initialized.
            PageTableRef::Mmu(unsafe { &self.storage.mmu })
        }
    }

    /// Returns a shared reference to the inner MMU page table if this is an MMU page table.
    #[inline]
    fn as_mmu(&self) -> Option<&X86PageTable<MmuPolicy>> {
        match self.as_ref() {
            PageTableRef::Mmu(mmu) => Some(mmu),
            PageTableRef::Ept(_) => None,
        }
    }

    /// Returns a shared reference to the inner EPT page table if this is an EPT page table.
    #[inline]
    fn as_ept(&self) -> Option<&X86PageTable<EptPolicy>> {
        match self.as_ref() {
            PageTableRef::Ept(ept) => Some(ept),
            PageTableRef::Mmu(_) => None,
        }
    }

    /// Returns the root physical address of the active page table.
    #[inline]
    fn phys(&self) -> PAddr {
        match self.as_ref() {
            PageTableRef::Ept(ept) => ept.phys(),
            PageTableRef::Mmu(mmu) => mmu.phys(),
        }
    }

    /// Returns whether the active page table has role `Shared`.
    #[inline]
    fn is_shared(&self) -> bool {
        match self.as_ref() {
            PageTableRef::Ept(ept) => ept.is_shared(),
            PageTableRef::Mmu(mmu) => mmu.is_shared(),
        }
    }

    /// Returns whether the active page table has role `Restricted`.
    #[inline]
    fn is_restricted(&self) -> bool {
        match self.as_ref() {
            PageTableRef::Ept(ept) => ept.is_restricted(),
            PageTableRef::Mmu(mmu) => mmu.is_restricted(),
        }
    }

    /// Returns whether the active page table has role `Unified`.
    #[inline]
    fn is_unified(&self) -> bool {
        match self.as_ref() {
            PageTableRef::Ept(ept) => ept.is_unified(),
            PageTableRef::Mmu(mmu) => mmu.is_unified(),
        }
    }

    /// Returns references to the constituent `(shared, restricted)` MMU page tables if this is a
    /// unified page table, or `None` otherwise.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::unified_constituents`] preconditions.
    #[inline]
    unsafe fn unified_constituents(
        &self,
    ) -> Option<(&X86PageTable<MmuPolicy>, &X86PageTable<MmuPolicy>)> {
        // Being a unified aspace implies it is an MMU type.
        // SAFETY: Preconditions forwarded from caller.
        self.as_mmu().and_then(|mmu| unsafe { mmu.unified_constituents() })
    }

    /// Maps `phys` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::map_pages`] preconditions.
    #[inline]
    unsafe fn map_pages(
        &self,
        vaddr: VAddr,
        phys: &[PAddr],
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => ept.map_pages(vaddr, phys, mmu_flags, existing_action),
                PageTableRef::Mmu(mmu) => mmu.map_pages(vaddr, phys, mmu_flags, existing_action),
            }
        }
    }

    /// Maps `count` contiguous pages starting at `paddr` to `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::map_pages_contiguous`] preconditions.
    #[inline]
    unsafe fn map_pages_contiguous(
        &self,
        vaddr: VAddr,
        paddr: PAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => ept.map_pages_contiguous(vaddr, paddr, count, mmu_flags),
                PageTableRef::Mmu(mmu) => mmu.map_pages_contiguous(vaddr, paddr, count, mmu_flags),
            }
        }
    }

    /// Unmaps `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::unmap_pages`] preconditions.
    #[inline]
    unsafe fn unmap_pages(
        &self,
        vaddr: VAddr,
        count: usize,
        unmap_options: ArchUnmapOptions,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => ept.unmap_pages(vaddr, count, unmap_options),
                PageTableRef::Mmu(mmu) => mmu.unmap_pages(vaddr, count, unmap_options),
            }
        }
    }

    /// Updates permissions on `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::protect_pages`] preconditions.
    #[inline]
    unsafe fn protect_pages(
        &self,
        vaddr: VAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => ept.protect_pages(vaddr, count, mmu_flags),
                PageTableRef::Mmu(mmu) => mmu.protect_pages(vaddr, count, mmu_flags),
            }
        }
    }

    /// Queries the physical address and/or MMU flags mapped at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::query_vaddr`] preconditions (`!self.is_unified()` and,
    /// when initialized with a non-null root table, `vaddr` within this page table's own
    /// non-aliased range).
    #[inline]
    unsafe fn query_vaddr(
        &self,
        vaddr: VAddr,
        out_paddr: Option<&mut MaybeUninit<PAddr>>,
        out_flags: Option<&mut MaybeUninit<ArchMmuFlags>>,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => ept.query_vaddr(vaddr, out_paddr, out_flags),
                PageTableRef::Mmu(mmu) => mmu.query_vaddr(vaddr, out_paddr, out_flags),
            }
        }
    }

    /// Harvests accessed flags across `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::harvest_accessed`] preconditions.
    #[inline]
    unsafe fn harvest_accessed(
        &self,
        vaddr: VAddr,
        count: usize,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        unsafe {
            match self.as_ref() {
                PageTableRef::Ept(ept) => {
                    ept.harvest_accessed(vaddr, count, non_terminal_action, terminal_action)
                }
                PageTableRef::Mmu(mmu) => {
                    mmu.harvest_accessed(vaddr, count, non_terminal_action, terminal_action)
                }
            }
        }
    }
}

#[pinned_drop]
impl PinnedDrop for PageTable {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: `self.is_ept` selects the initialized union variant, and `PinnedDrop::drop` runs
        // at most once with exclusive access.
        unsafe {
            let this = self.project();
            let storage = this.storage.get_unchecked_mut();
            if *this.is_ept {
                ManuallyDrop::drop(&mut storage.ept);
            } else {
                ManuallyDrop::drop(&mut storage.mmu);
            }
        }
    }
}

/// x86-64 architectural virtual memory address space implementation.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub(super) struct X86ArchVmAspace {
    canary: fbl::Canary<{ fbl::magic(b"VAAS") }>,

    /// CPUs that are currently executing in this aspace.
    active_cpus: AtomicCpuMask,

    /// A bitmap of CPUs where the current PCID that was assigned is now dirty and should
    /// be flushed on the next context switch.
    pcid_dirty_cpus: AtomicCpuMask,

    /// PCID assigned to the aspace. Defaults to unused if PCIDs are not being used.
    pcid: AtomicU16,

    /// Architectural address space flags (`ARCH_ASPACE_FLAG_*`).
    flags: ArchAspaceFlags,

    /// Tracks whether one of `init*()` has been entered.
    initialized: AtomicBool,

    /// Range of address space.
    base: VAddr,
    size: usize,

    /// Embedded per-aspace x86 TSS I/O permission bitmap.
    #[pin]
    io_bitmap: IoBitmap,

    /// Backing page table (either normal MMU or guest EPT, selected from `flags`).
    #[pin]
    pt: PageTable,

    /// Whether or not this has been accessed since `accessed_since_last_check` was called.
    accessed_since_last_check: AtomicBool,
}

#[pinned_drop]
impl PinnedDrop for X86ArchVmAspace {
    fn drop(self: Pin<&mut Self>) {
        // TODO(https://fxbug.dev/42105844): check that we've destroyed the aspace.
    }
}

zr::static_assert_size_and_align!(
    X86ArchVmAspace,
    aspace_bindings::kX86ArchVmAspaceStateSize,
    aspace_bindings::kX86ArchVmAspaceStateAlign,
);

// Compile-time check that pinned x86 MMU/aspace structs remain `!Unpin`.
const _: () = {
    trait AssertNotUnpin<const N: usize> {}
    impl<T: ?Sized> AssertNotUnpin<0> for T {}
    impl<T: ?Sized + Unpin> AssertNotUnpin<1> for T {}

    const fn check<T: ?Sized + AssertNotUnpin<N>, const N: usize>() {}
    check::<PageTable, _>();
    check::<IoBitmap, _>();
    check::<X86ArchVmAspace, _>();
    check::<X86PageTable<MmuPolicy>, _>();
    check::<X86PageTable<EptPolicy>, _>();
};

impl X86ArchVmAspace {
    /// Creates an in-place pinned initializer for [`X86ArchVmAspace`].
    ///
    /// # Safety
    ///
    /// - `(base, size, mmu_flags)` must satisfy one of the following:
    ///   - `size > 0`, `base.0.checked_add(size - 1)` does not overflow `usize`, and either:
    ///     - for guest EPT aspaces (`ARCH_ASPACE_FLAG_GUEST` without `ARCH_ASPACE_FLAG_KERNEL`),
    ///       `[base, base + size)` lies within the guest physical range
    ///       `[0, 1 << MMU_GUEST_SIZE_SHIFT)`; or
    ///     - for MMU aspaces, `[base, base + size)` lies within the non-aliased canonical host
    ///       virtual address range corresponding to `mmu_flags` (e.g., the lower user half for
    ///       non-kernel MMU aspaces so aliased kernel PML4 entries are never addressed as owned
    ///       range); or
    ///   - `(base, size) == (VAddr(0), 0)` with `mmu_flags == 0`, in which case this address space
    ///     must only be initialized via [`Self::init_unified`].
    /// - `test_paf` must satisfy [`X86PageTable::new_init`]'s PMM page-allocation contract
    ///   (returning freshly allocated, exclusively owned, non-loaned, unlinked, physmap-mapped PMM
    ///   `VmPage`s in `VmPageState::ALLOC` state).
    pub(super) unsafe fn new_init(
        base: VAddr,
        size: usize,
        mmu_flags: ArchAspaceFlags,
        test_paf: Option<PageAllocFn>,
    ) -> impl PinInit<Self> {
        let use_global_mappings = (mmu_flags & ARCH_ASPACE_FLAG_KERNEL) != 0;
        let is_ept = !use_global_mappings && (mmu_flags & ARCH_ASPACE_FLAG_GUEST) != 0;
        // SAFETY: Caller guarantees `test_paf` satisfies `X86PageTable::new_init`'s PMM contract.
        let pt_init = unsafe { PageTable::init(is_ept, use_global_mappings, test_paf) };
        pin_init!(Self {
            canary: fbl::Canary::new(),
            active_cpus: AtomicCpuMask::new(0),
            pcid_dirty_cpus: AtomicCpuMask::new(0),
            pcid: AtomicU16::new(MMU_X86_UNUSED_PCID),
            flags: mmu_flags,
            initialized: AtomicBool::new(false),
            base,
            size,
            io_bitmap <- IoBitmap::init(),
            pt <- pt_init,
            accessed_since_last_check: AtomicBool::new(false),
        })
    }

    /// Initializes an [`X86ArchVmAspace`] in place at `ptr`.
    ///
    /// # Safety
    ///
    /// - `ptr` must be non-null, aligned to `align_of::<Self>()`, valid for writes of
    ///   `size_of::<Self>()` bytes, and remain pinned in place until dropped via
    ///   `core::ptr::drop_in_place`.
    /// - `(base, size, mmu_flags)` must satisfy [`Self::new_init`]'s address-range preconditions:
    ///   either `size > 0`, `base.0.checked_add(size - 1)` does not overflow `usize`, and
    ///   `[base, base + size)` lies within the guest physical range
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT aspaces (`ARCH_ASPACE_FLAG_GUEST` without
    ///   `ARCH_ASPACE_FLAG_KERNEL`) or within the non-aliased canonical host virtual range for MMU
    ///   aspaces, or `(base, size) == (VAddr(0), 0)` with `mmu_flags == 0` when the aspace will
    ///   only be initialized via [`Self::init_unified`].
    /// - `test_paf` must satisfy [`X86PageTable::new_init`]'s PMM page-allocation contract
    ///   (returning freshly allocated, exclusively owned, non-loaned, unlinked, physmap-mapped PMM
    ///   `VmPage`s in `VmPageState::ALLOC` state).
    pub(super) unsafe fn init_in_place(
        ptr: *mut Self,
        base: VAddr,
        size: usize,
        mmu_flags: ArchAspaceFlags,
        test_paf: Option<PageAllocFn>,
    ) {
        // SAFETY: Caller guarantees `ptr` points to valid, aligned, pinned uninitialized storage
        // for `Self`, and upholds `Self::new_init`'s `(base, size, mmu_flags)` and `test_paf`
        // preconditions.
        let Ok(()) = unsafe { Self::new_init(base, size, mmu_flags, test_paf).__pinned_init(ptr) };
    }

    /// Returns a pinned reference to the inline [`X86ArchVmAspace`] backing a C++ `ArchVmAspace`.
    #[inline]
    pub(super) fn from_arch_aspace(aspace: Pin<&ArchVmAspace>) -> Pin<&Self> {
        // SAFETY: `ArchVmAspace::x86_state_ptr`'s safety-usable invariant guarantees the returned
        // pointer is non-null, aligned to `align_of::<Self>()`, and points to the live,
        // initialized, structurally pinned inline `X86ArchVmAspace` subobject valid for the
        // lifetime of `aspace`.
        unsafe { Pin::new_unchecked(&*aspace.get_ref().x86_state_ptr().cast::<Self>()) }
    }

    /// Returns a pinned reference to this address space's embedded [`IoBitmap`].
    #[inline]
    pub(super) fn io_bitmap(self: Pin<&Self>) -> Pin<&IoBitmap> {
        // SAFETY: `io_bitmap` is structurally pinned inside `X86ArchVmAspace`.
        unsafe { self.map_unchecked(|s| &s.io_bitmap) }
    }

    /// Returns the PCID assigned to this address space (`MMU_X86_UNUSED_PCID` if unused).
    #[inline]
    fn pcid(&self) -> u16 {
        // Relaxed suffices: written once during single-threaded `init*` before publication.
        self.pcid.load(Ordering::Relaxed)
    }

    /// Returns the bitmask of CPUs currently executing in this address space.
    ///
    /// Note: these load/fetch_or calls use `Ordering::SeqCst`. Although some of the call
    /// sites of these methods *may* be able to tolerate more relaxed orderings, most of them
    /// require strong orderings and this should not be changed.
    #[inline]
    fn active_cpus(&self) -> cpu_mask_t {
        self.active_cpus.load(Ordering::SeqCst)
    }

    /// Marks the given CPUs as having a dirty cached PCID for this address space.
    #[inline]
    fn mark_pcid_dirty_cpus(&self, mask: cpu_mask_t) -> cpu_mask_t {
        self.pcid_dirty_cpus.fetch_or(mask, Ordering::SeqCst)
    }

    /// Tests `vaddr` against the address space's range.
    #[inline]
    pub(super) fn is_valid_vaddr(&self, vaddr: VAddr) -> bool {
        self.size > 0
            && vaddr.0 >= self.base.0
            && vaddr.0 <= self.base.0.wrapping_add(self.size - 1)
    }

    /// Returns whether this address space is a unified address space.
    #[inline]
    fn is_unified(&self) -> bool {
        self.pt.is_unified()
    }

    /// Helper method to allocate a PCID for this address space.
    fn allocate_pcid(&self) -> Result<(), Status> {
        debug_assert!(feature::x86_feature_pcid_enabled());
        let Ok(pcid) = PCID_ALLOCATOR.try_alloc() else {
            // TODO(https://fxbug.dev/42075323): Implement some kind of PCID recycling.
            ltracef!("X86: ran out of PCIDs when assigning new aspace\n");
            return Err(Status::NO_RESOURCES);
        };
        // Relaxed suffices: written once during single-threaded `init*` before object publication.
        self.pcid.store(pcid, Ordering::Relaxed);
        debug_assert!(pcid != MMU_X86_UNUSED_PCID && pcid < 4096);

        // Start off with all cpus marked as dirty so the first context switch on any cpu
        // invalidates the entire PCID when it's loaded.
        self.mark_pcid_dirty_cpus(CPU_MASK_ALL);
        Ok(())
    }

    /// Fill in the high level x86 arch aspace structure and allocate a top level page table.
    ///
    /// # Safety
    ///
    /// - Must be called at most once on a newly constructed, uninitialized `X86ArchVmAspace` with
    ///   no concurrent accesses, after [`early_init`] has completed.
    /// - `self` must have been constructed with a non-empty (`size > 0`), non-aliased canonical
    ///   range (not the `(VAddr(0), 0)` unified sentinel).
    /// - If `(self.flags & ARCH_ASPACE_FLAG_KERNEL) != 0`, [`handoff_page_tables_from_physboot`]
    ///   must have completed so `root_page_table_phys()` is backed by a PMM `VmPage` in
    ///   `VmPageState::MMU` state.
    /// - `self` must remain pinned and live until after `self.destroy()` completes.
    pub(super) unsafe fn init(&self) -> Result<(), Status> {
        self.canary.assert();

        ltracef!(
            "aspace {:p}, base {:#x}, size {:#x}, mmu_flags {:#x}\n",
            self,
            self.base.0,
            self.size,
            self.flags
        );

        // Relaxed suffices: single-threaded initialization before object publication.
        self.initialized.store(true, Ordering::Relaxed);

        if (self.flags & ARCH_ASPACE_FLAG_KERNEL) != 0 {
            let mmu = self.pt.as_mmu().expect("kernel aspace must be MMU");
            // SAFETY: Caller guarantees single-threaded kernel initialization after `early_init`
            // and `handoff_page_tables_from_physboot`, with `self` remaining live.
            unsafe { mmu.init_kernel(ptr::from_ref(self)) };
            ltracef!("kernel aspace: pt phys {:#x}, virt {:p}\n", mmu.phys().0, mmu.virt());
        } else if (self.flags & ARCH_ASPACE_FLAG_GUEST) != 0 {
            let ept = self.pt.as_ept().expect("guest aspace must be EPT");
            // SAFETY: Caller guarantees single-threaded initialization and liveness of `self`.
            unsafe { ept.init(ptr::from_ref(self)) }?;
            ltracef!("guest aspace: pt phys {:#x}, virt {:p}\n", ept.phys().0, ept.virt());
        } else {
            let mmu = self.pt.as_mmu().expect("user aspace must be MMU");
            if feature::x86_feature_pcid_enabled() {
                self.allocate_pcid()?;
            }

            // SAFETY: Caller guarantees single-threaded initialization and liveness of `self`.
            unsafe { mmu.init(ptr::from_ref(self)) }?;
            // SAFETY: Caller guarantees `early_init` has completed and `mmu` is freshly
            // initialized with no concurrent accesses.
            unsafe { mmu.alias_kernel_mappings() };

            ltracef!(
                "user aspace: pt phys {:#x}, virt {:p}, pcid {:#x}\n",
                mmu.phys().0,
                mmu.virt(),
                self.pcid()
            );
        }

        Ok(())
    }

    /// Initializes a restricted user address space.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::init`], and `self` must be a user aspace (`flags == 0`)
    /// constructed with a non-empty (`size > 0`), non-aliased range (not the `(VAddr(0), 0)`
    /// unified sentinel).
    pub(super) unsafe fn init_restricted(&self) -> Result<(), Status> {
        self.canary.assert();
        // Restricted ArchVmAspaces are only allowed with user address spaces.
        debug_assert_eq!(self.flags, 0);

        // Relaxed suffices: single-threaded initialization before object publication.
        self.initialized.store(true, Ordering::Relaxed);

        let mmu = self.pt.as_mmu().expect("restricted aspace must be MMU");
        if feature::x86_feature_pcid_enabled() {
            self.allocate_pcid()?;
        }

        // SAFETY: Caller guarantees single-threaded initialization and liveness of `self`.
        unsafe { mmu.init_restricted(ptr::from_ref(self)) }?;
        // SAFETY: Caller guarantees `early_init` has completed and `mmu` is freshly initialized
        // with no concurrent accesses.
        unsafe { mmu.alias_kernel_mappings() };

        ltracef!(
            "user restricted aspace: pt phys {:#x}, virt {:p}, pcid {:#x}\n",
            mmu.phys().0,
            mmu.virt(),
            self.pcid()
        );
        Ok(())
    }

    /// Initializes a shared user address space.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::init`], and `self` must be a user aspace (`flags == 0`)
    /// constructed with a non-empty (`size > 0`), non-aliased range (not the `(VAddr(0), 0)`
    /// unified sentinel).
    pub(super) unsafe fn init_shared(&self) -> Result<(), Status> {
        self.canary.assert();
        // Shared ArchVmAspaces are only allowed with user address spaces.
        debug_assert_eq!(self.flags, 0);

        // Relaxed suffices: single-threaded initialization before object publication.
        self.initialized.store(true, Ordering::Relaxed);

        let mmu = self.pt.as_mmu().expect("shared aspace must be MMU");
        if feature::x86_feature_pcid_enabled() {
            self.allocate_pcid()?;
        }

        // SAFETY: Caller guarantees single-threaded initialization, `size > 0`, and liveness of
        // `self`.
        unsafe { mmu.init_shared(ptr::from_ref(self), self.base, self.size) }?;
        // SAFETY: Caller guarantees `early_init` has completed and `mmu` is freshly initialized
        // with no concurrent accesses.
        unsafe { mmu.alias_kernel_mappings() };

        ltracef!(
            "user shared aspace: pt phys {:#x}, virt {:p}, pcid {:#x}\n",
            mmu.phys().0,
            mmu.virt(),
            self.pcid()
        );
        Ok(())
    }

    /// Initializes a unified user address space composed of `shared` and `restricted`.
    ///
    /// # Safety
    ///
    /// - Must be called at most once on a newly constructed, uninitialized user `X86ArchVmAspace`
    ///   (`flags == 0`, which may use the `(VAddr(0), 0)` unified sentinel) with no concurrent
    ///   accesses, after [`early_init`] has completed, and `self` must remain pinned and live
    ///   until after `self.destroy()` completes.
    /// - `shared` and `restricted` must have been initialized via `init_shared` and
    ///   `init_restricted` respectively (and not yet destroyed), with non-overlapping PML4 ranges
    ///   (`restricted_end < shared_start`) and non-zero sizes.
    /// - `restricted` must not already be attached to another unified address space and must have
    ///   no present PML4 entries in its range.
    /// - `shared` and `restricted` must remain live and undestroyed until after `self.destroy()`
    ///   completes.
    pub(super) unsafe fn init_unified(
        &self,
        shared: &Self,
        restricted: &Self,
    ) -> Result<(), Status> {
        self.canary.assert();
        // Unified ArchVmAspaces are only allowed with user address spaces.
        debug_assert_eq!(self.flags, 0);

        // Relaxed suffices: single-threaded initialization before object publication.
        self.initialized.store(true, Ordering::Relaxed);

        let mmu = self.pt.as_mmu().expect("unified aspace must be MMU");
        if feature::x86_feature_pcid_enabled() {
            self.allocate_pcid()?;
        }

        // Validate that the shared and restricted aspaces are correctly initialized; as this can
        // only be done on MMU aspaces this tells us their page tables are MMU page tables.
        assert!(shared.pt.is_shared());
        assert!(restricted.pt.is_restricted());
        let shared_mmu = shared.pt.as_mmu().expect("shared aspace must be MMU");
        let restricted_mmu = restricted.pt.as_mmu().expect("restricted aspace must be MMU");
        // SAFETY: Roles were validated above; caller guarantees disjoint PML4 ranges, an
        // unattached empty `restricted` aspace, and that `shared` and `restricted` remain live
        // until after `self.destroy()` completes.
        unsafe {
            mmu.init_unified(
                ptr::from_ref(self),
                shared_mmu,
                shared.base,
                shared.size,
                restricted_mmu,
                restricted.base,
                restricted.size,
            )?;
        }
        // SAFETY: Caller guarantees `early_init` has completed and `self` (and thus `mmu`) is not
        // yet concurrently destroyed, and `mmu.init_unified` above initialized `mmu`. Although
        // `mmu.init_unified` already published `mmu` into `restricted.referenced_pt`, concurrent
        // `restricted` operations only access lower-half PML4 entries (`< NO_OF_PT_ENTRIES / 2`),
        // while `alias_kernel_mappings` atomically writes upper-half entries
        // (`(NO_OF_PT_ENTRIES / 2)..NO_OF_PT_ENTRIES`), so no concurrent writers modify those
        // entries.
        unsafe { mmu.alias_kernel_mappings() };

        ltracef!(
            "user aspace: pt phys {:#x}, virt {:p}, pcid {:#x}\n",
            mmu.phys().0,
            mmu.virt(),
            self.pcid()
        );
        Ok(())
    }

    /// Destroys the page tables and PCID owned by this address space.
    ///
    /// # Safety
    ///
    /// `self` must not be active on any CPU, must have no concurrent operations running on it,
    /// any unified aspaces referencing `self` must already be destroyed, and if `self` is unified
    /// its constituent `shared` and `restricted` aspaces must still be live.
    pub(super) unsafe fn destroy(&self) -> Result<(), Status> {
        self.canary.assert();
        debug_assert_eq!(self.active_cpus.load(Ordering::SeqCst), 0);

        // Relaxed suffices: `destroy` runs single-threaded after all concurrent operations have
        // ceased.
        if self.initialized.load(Ordering::Relaxed) {
            self.initialized.store(false, Ordering::Relaxed);
            match self.pt.as_ref() {
                PageTableRef::Ept(ept) => {
                    // SAFETY: Caller guarantees exclusive teardown and unified lifecycle ordering,
                    // clearing `initialized` above ensures `ept.destroy` runs at most once, and
                    // EPT page tables are never `Shared`.
                    unsafe { ept.destroy(self.base, self.size) };
                }
                PageTableRef::Mmu(mmu) => {
                    // SAFETY: Caller guarantees exclusive teardown and unified lifecycle ordering,
                    // clearing `initialized` above ensures `mmu.destroy` runs at most once, and
                    // immutable `(self.base, self.size)` matches the range passed to
                    // `init_shared` when `mmu.is_shared()`.
                    unsafe { mmu.destroy(self.base, self.size) };
                    // Relaxed suffices: `destroy` runs single-threaded after all concurrent
                    // operations have ceased.
                    let pcid = self.pcid.load(Ordering::Relaxed);
                    self.pcid.store(MMU_X86_UNUSED_PCID, Ordering::Relaxed);
                    if pcid != MMU_X86_UNUSED_PCID {
                        let status = PCID_ALLOCATOR.free(pcid);
                        debug_assert!(status.is_ok());
                    }
                }
            }
        }
        Ok(())
    }

    /// Unmaps `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified address space,
    ///   and must satisfy [`PageTablePolicy::tlb_invalidate`]'s hardware and context preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased canonical
    ///   bounds.
    /// - If `(unmap_options & ARCH_UNMAP_OPTION_HARVEST) != 0`, every mapped RAM `VmPage` in
    ///   `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO in `VmPageState::OBJECT`
    ///   state.
    pub(super) unsafe fn unmap(
        &self,
        vaddr: VAddr,
        count: usize,
        unmap_options: ArchUnmapOptions,
    ) -> Result<(), Status> {
        debug_assert!(!self.is_unified());
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.pt.unmap_pages(vaddr, count, unmap_options) }
    }

    /// Maps `count` physically contiguous pages starting at `paddr` to `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified address space,
    ///   and must satisfy [`PageTablePolicy::tlb_invalidate`]'s hardware and context preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased canonical
    ///   bounds, and the contiguous physical range `[paddr, paddr + count * page::SIZE)` must be
    ///   valid physical pages suitable for mapping with `mmu_flags` in this address space.
    pub(super) unsafe fn map_contiguous(
        &self,
        vaddr: VAddr,
        paddr: PAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        debug_assert!(!self.is_unified());
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Preconditions forwarded from caller.
        let result = unsafe { self.pt.map_pages_contiguous(vaddr, paddr, count, mmu_flags) };
        self.accessed_since_last_check.store(true, Ordering::SeqCst);
        result
    }

    /// Maps `phys` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified address space,
    ///   and must satisfy [`PageTablePolicy::tlb_invalidate`]'s hardware and context preconditions.
    /// - Every physical address in `phys` must be a valid physical page suitable for mapping with
    ///   `mmu_flags` in this address space.
    /// - `phys.len() * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + phys.len() * page::SIZE)` must lie within `self`'s own non-aliased
    ///   canonical bounds.
    pub(super) unsafe fn map(
        &self,
        vaddr: VAddr,
        phys: &[PAddr],
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        debug_assert!(!self.is_unified());
        debug_assert!(
            (self.flags & ARCH_ASPACE_FLAG_KERNEL) == 0
                || existing_action != ExistingEntryAction::Upgrade
        );
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Preconditions forwarded from caller.
        let result = unsafe { self.pt.map_pages(vaddr, phys, mmu_flags, existing_action) };
        self.accessed_since_last_check.store(true, Ordering::SeqCst);
        result
    }

    /// Changes the permissions/caching of `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified address space,
    ///   and must satisfy [`PageTablePolicy::tlb_invalidate`]'s hardware and context preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased canonical
    ///   bounds, and `mmu_flags` must be valid for all present mappings in that range.
    pub(super) unsafe fn protect(
        &self,
        vaddr: VAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
        _enlarge: ArchUnmapOptions,
    ) -> Result<(), Status> {
        debug_assert!(!self.is_unified());
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.pt.protect_pages(vaddr, count, mmu_flags) }
    }

    /// Queries the physical address and/or MMU flags mapped at `vaddr`.
    pub(super) fn query(
        &self,
        vaddr: VAddr,
        out_paddr: Option<&mut MaybeUninit<PAddr>>,
        out_flags: Option<&mut MaybeUninit<ArchMmuFlags>>,
    ) -> Result<(), Status> {
        // Relaxed suffices: `initialized` is set during single-threaded `init*` before publication.
        let initialized = self.initialized.load(Ordering::Relaxed);
        debug_assert!(initialized);
        if !initialized {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        debug_assert!(!self.is_unified());
        if self.is_unified() {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Runtime checks above guarantee `self` is initialized and `!self.is_unified()`,
        // and `is_valid_vaddr(vaddr)` rejects `self.size == 0` (the `(VAddr(0), 0)` unified
        // sentinel) and, together with `X86ArchVmAspace::new_init`'s `(base, size, mmu_flags)`
        // invariant, ensures `vaddr` lies within `self`'s own non-aliased range. If a non-unified
        // `init*` failed mid-way leaving `self.pt`'s `virt` null, `query_vaddr` returns
        // `Err(Status::BAD_STATE)` before dereferencing `virt`.
        unsafe { self.pt.query_vaddr(vaddr, out_paddr, out_flags) }
    }

    /// Harvests accessed flags across `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be initialized and not yet destroyed, must not be a unified address space,
    ///   and must satisfy [`PageTablePolicy::tlb_invalidate`]'s hardware and context preconditions.
    /// - `count * page::SIZE` must not overflow `usize`, and the full virtual address range
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased canonical
    ///   bounds.
    /// - Every mapped RAM `VmPage` in `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO
    ///   in `VmPageState::OBJECT` state.
    pub(super) unsafe fn harvest_accessed(
        &self,
        vaddr: VAddr,
        count: usize,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) -> Result<(), Status> {
        debug_assert!(!self.is_unified());
        if !self.is_valid_vaddr(vaddr) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: Preconditions forwarded from caller.
        unsafe { self.pt.harvest_accessed(vaddr, count, non_terminal_action, terminal_action) }
    }

    /// Returns whether this address space has been accessed since the last check, optionally
    /// clearing the sticky flag if no CPUs are presently executing in it.
    pub(super) fn accessed_since_last_check(&self, clear: bool) -> bool {
        // Read whether any CPUs are presently executing.
        // Relaxed suffices: advisory check for active execution during page-queue aging.
        let currently_active = self.active_cpus.load(Ordering::Relaxed) != 0;
        // When clearing `accessed_since_last_check` we cannot just exchange with 'false' since the
        // hardware page table walker can directly update accessed information asynchronously and
        // so new accessed information could become available without any further aspace calls.
        // Therefore if there are presently any CPUs executing this aspace we must assume that they
        // could be generating new accesses. This is equivalent to the idea that we set
        // `accessed_since_last_check` whenever we context switch to, i.e. begin executing, an
        // aspace.
        // Relaxed suffices: advisory accessed hint without synchronizing dependent memory.
        if clear {
            self.accessed_since_last_check.swap(currently_active, Ordering::Relaxed)
        } else {
            self.accessed_since_last_check.load(Ordering::Relaxed)
        }
    }

    /// Picks a page-aligned virtual address spot starting at `base`.
    pub(super) fn pick_spot(
        &self,
        base: VAddr,
        _end: VAddr,
        _align: usize,
        _size: usize,
        _mmu_flags: ArchMmuFlags,
    ) -> VAddr {
        self.canary.assert();
        VAddr(page::round_up(base.0))
    }

    /// Returns the physical address of the root translation table, or `PAddr(0)` if uninitialized.
    #[inline]
    pub(super) fn arch_table_phys(&self) -> PAddr {
        // Relaxed suffices: `initialized` is set during single-threaded `init*` before publication.
        if self.initialized.load(Ordering::Relaxed) { self.pt.phys() } else { PAddr(0) }
    }

    /// Switches the active user address space hardware context on the current CPU.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`), `%gs.base` must be initialized for the
    ///   current CPU, and CPL must be 0.
    /// - `old_aspace` (if `Some`) must be the user address space currently active on this CPU.
    /// - `aspace` (if `Some`) must be an initialized, undestroyed user `X86ArchVmAspace` that is
    ///   not destroyed while loaded on this CPU (with `pcid < 4096` and `CR4.PCIDE == 1` whenever
    ///   `pcid != 0`, and if unified its constituent `shared` and `restricted` aspaces must remain
    ///   live while loaded).
    /// - When `aspace` is `None`, [`early_init`] must have completed so `root_page_table_phys()`
    ///   holds the valid kernel root PML4 physical address.
    pub(super) unsafe fn context_switch(
        old_aspace: Option<&X86ArchVmAspace>,
        aspace: Option<&X86ArchVmAspace>,
    ) {
        debug_assert!(crate::arch_rs::ints_disabled());

        let cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());

        CONTEXT_SWITCHES.add(1);

        if let Some(aspace) = aspace {
            // Switching to another user aspace.
            aspace.canary.assert();

            let phys = aspace.pt.phys();
            ltracef_level!(3, "switching to aspace {:p}, pt {:#X}\n", aspace, phys.0);

            if let Some(old_aspace) = old_aspace {
                let prev = old_aspace.active_cpus.fetch_and(!cpu_bit, Ordering::SeqCst);
                // Make sure we were actually previously running on this CPU.
                debug_assert!((prev & cpu_bit) != 0);
            }
            // Set ourselves as active on this CPU prior to clearing the dirty bit. This ensures
            // that TLB invalidation code will either see us as active, and know to IPI us, or we
            // will see the dirty bit and clear the tlb here. See comment in
            // `MmuPolicy::tlb_invalidate` for more details.
            let prev = aspace.active_cpus.fetch_or(cpu_bit, Ordering::SeqCst);
            // Should not already be running on this CPU.
            debug_assert!((prev & cpu_bit) == 0);

            // Load the new cr3, add in the pcid if it's supported.
            let pcid = aspace.pcid();
            if pcid != MMU_X86_UNUSED_PCID {
                debug_assert!(feature::x86_feature_pcid_enabled());
                debug_assert!(pcid < 4096);
                let mut cr3 = ControlRegister3Pcid::from(0);

                // If the new aspace is marked as dirty for this cpu, force a TLB invalidate
                // when loading the new cr3. Clear the dirty flag while we're at it. If
                // another cpu sets the dirty flag after this point but before we load the cr3
                // and invalidate it, we'll at most end up with an extraneous dirty flag set.
                let dirty_mask = aspace.pcid_dirty_cpus.fetch_and(!cpu_bit, Ordering::SeqCst);
                if (dirty_mask & cpu_bit) != 0 {
                    // This is a double negative, and noflush=0 -> flush.
                    cr3.set_noflush(false);
                } else {
                    cr3.set_noflush(true);
                    CONTEXT_SWITCHES_PCID.add(1);
                }
                cr3.set_base(phys.0 as u64);
                cr3.set_pcid(pcid & 0xfff);
                // SAFETY: Caller guarantees CPL 0, `CR4.PCIDE == 1`, and `phys` is a valid PML4.
                unsafe { CR3_PCID.write(cr3) };
            } else {
                // SAFETY: Caller guarantees CPL 0 and `phys` is a valid PML4.
                unsafe { CR3.write(ControlRegister3::from(phys.0 as u64)) };
            }

            // When switching to an aspace we have to assume that the hardware walker is marking
            // items as accessed.
            // Relaxed suffices: advisory accessed hint without synchronizing dependent memory.
            aspace.accessed_since_last_check.store(true, Ordering::Relaxed);
            // If we are switching to a unified aspace, we need to mark the associated shared and
            // restricted aspaces as accessed since the last check as well.
            // SAFETY: Caller guarantees `aspace` is an initialized, undestroyed user aspace whose
            // constituent shared and restricted aspaces remain live while loaded.
            if let Some((shared_pt, restricted_pt)) = unsafe { aspace.pt.unified_constituents() } {
                // SAFETY: `shared_pt` and `restricted_pt` are live constituent page tables whose
                // `ctx()` pointers point to their live owning `X86ArchVmAspace`s.
                unsafe {
                    let shared = &*shared_pt.ctx();
                    let restricted = &*restricted_pt.ctx();
                    // Relaxed suffices: advisory accessed hint without synchronizing dependent
                    // memory.
                    shared.accessed_since_last_check.store(true, Ordering::Relaxed);
                    restricted.accessed_since_last_check.store(true, Ordering::Relaxed);
                }
            }
        } else {
            // Switching to the kernel aspace.
            let root_phys = root_page_table_phys();
            ltracef_level!(3, "switching to kernel aspace, pt {:#x}\n", root_phys.0);

            // Write the kernel top level page table. Note: even when using PCID we do not
            // need to do anything special here since we are intrinsically loading PCID 0 with
            // the noflush bit clear which is fine since the kernel uses global pages.
            // SAFETY: Caller guarantees CPL 0 and `root_phys` is the valid kernel PML4.
            unsafe { CR3.write(ControlRegister3::from(root_phys.0 as u64)) };
            if let Some(old_aspace) = old_aspace {
                let prev = old_aspace.active_cpus.fetch_and(!cpu_bit, Ordering::SeqCst);
                // Make sure we were actually previously running on this CPU.
                debug_assert!((prev & cpu_bit) != 0);
            }
        }

        // Cleanup io bitmap entries from previous thread.
        if let Some(old_aspace) = old_aspace {
            // SAFETY: Caller guarantees `%gs.base` is initialized and interrupts are disabled.
            unsafe { clear_tss_io_bitmap(&old_aspace.io_bitmap) };
        }

        // Set the io bitmap for this thread.
        if let Some(aspace) = aspace {
            // SAFETY: Caller guarantees `%gs.base` is initialized and interrupts are disabled.
            unsafe { set_tss_io_bitmap(&aspace.io_bitmap) };
        }
    }
}

/// Manages instruction cache consistency across modified code mappings on x86-64.
#[repr(C)]
#[derive(Default, pin_init::Zeroable)]
pub(super) struct X86VmICacheConsistencyManager {
    serialize: bool,
}

impl Drop for X86VmICacheConsistencyManager {
    fn drop(&mut self) {
        self.finish();
    }
}

impl X86VmICacheConsistencyManager {
    /// Marks that instruction serialization is required before executing newly written code.
    #[inline]
    pub(super) fn sync_addr(&mut self, _start: usize, _len: usize) {
        self.serialize = true;
    }

    /// Executes a serializing instruction if any ranges were queued via [`Self::sync_addr`].
    #[inline]
    pub(super) fn finish(&mut self) {
        if !self.serialize {
            return;
        }
        serialize_instructions();
        self.serialize = false;
    }
}

zr::static_assert_size_and_align!(
    X86VmICacheConsistencyManager,
    aspace_bindings::kX86VmICacheConsistencyManagerStateSize,
    aspace_bindings::kX86VmICacheConsistencyManagerStateAlign,
);

/// Transfers ownership of physboot-constructed kernel page tables to the MMU subsystem, setting
/// each page's state to `MMU`, populating its `num_mappings` count, and tallying the total number
/// of handoff page table pages.
///
/// # Safety
///
/// Every page in `mmu_pages` must be a valid physmap-mapped boot page table page exclusively
/// owned during single-threaded early boot handoff before SMP bringup and before kernel
/// [`X86ArchVmAspace::init`] (which reads [`num_handoff_mmu_pages`]).
pub unsafe fn handoff_page_tables_from_physboot(mut mmu_pages: Pin<&mut VmPageDoublyLinkedList>) {
    let mut count: u64 = 0;
    while let Some(page_nn) = mmu_pages.as_mut().pop_front() {
        let page = VmPagePtr::new(page_nn);
        // SAFETY: Caller guarantees exclusive ownership of every page in `mmu_pages` during
        // single-threaded early boot handoff.
        unsafe { page.set_state(VmPageState::MMU) };

        // SAFETY: Caller guarantees `page` is a valid `VmPage` owned during early boot handoff.
        let paddr = unsafe { page.paddr() };
        let pt_ptr: *const AtomicU64 = paddr_to_physmap_ptr(paddr);
        assert!(!pt_ptr.is_null());
        // SAFETY: `pt_ptr` was checked non-null above, and caller guarantees `page` is a valid
        // physmap-mapped `page::SIZE`-byte (4096-byte) boot page table page, so `pt_ptr` is
        // 8-byte aligned and valid for reading `page::SIZE / size_of::<AtomicU64>()` entries.
        // Using `&[AtomicU64]` prevents data races with hardware page table walker A/D updates
        // on the live boot page tables.
        let entries =
            unsafe { core::slice::from_raw_parts(pt_ptr, page::SIZE / size_of::<AtomicU64>()) };
        let mut num_mappings: u32 = 0;
        for entry in entries {
            // Relaxed suffices: present bits in boot page tables are immutable during handoff
            // and atomic loads only prevent data races with hardware A/D updates.
            if (entry.load(Ordering::Relaxed) & X86_MMU_PG_P) != 0 {
                num_mappings += 1;
            }
        }
        // SAFETY: Caller guarantees `page` is a valid live `VmPage` with exclusive ownership during
        // single-threaded early boot handoff, and its state was set to `VmPageState::MMU` above.
        unsafe { page.set_num_mappings(num_mappings) };
        count += 1;
    }
    // SAFETY: Caller guarantees single-threaded early boot handoff before SMP bringup and before
    // any reader of `NUM_HANDOFF_MMU_PAGES`, so CPU 0 has exclusive access.
    unsafe {
        *NUM_HANDOFF_MMU_PAGES.get() += count;
    }
}

/// Reports supported user address tagging hardware features (none on x86-64).
pub fn arch_address_tagging_features() -> u32 {
    0
}

/// Initializes early x86 MMU state on the boot CPU before the VM and heap are initialized.
///
/// # Safety
///
/// The caller must ensure that:
/// - This function is called once on CPU 0 during single-threaded early boot before SMP bringup
///   and before any concurrent access to the MMU globals or `PCID_ALLOCATOR`.
/// - The current privilege level is CPL 0 and interrupts are disabled (`ints_disabled()`).
/// - `post_handoff_bootstrap` (so the physmap maps `CR3.base()` and `%gs.base` is initialized)
///   and `feature::early_init_percpu` (populating the boot CPUID cache) have completed, and this
///   runs before `feature::cpu_feature_init` (so PCID is still disabled and `cpu_feature_init` is
///   not running concurrently).
/// - Architectural MTRR and PAT MSRs are accessible on CPU 0.
/// - No executing code, active stack, or live Rust references reside in the lower 512 GiB
///   identity mapping (`PML4[0]`), which is unmapped by this function.
pub(super) unsafe fn early_init() {
    let root_phys = CR3.read().base() as usize;
    // SAFETY: Caller guarantees single-threaded early boot on CPU 0 before SMP bringup.
    unsafe { ROOT_PAGE_TABLE_PHYS.get().write(root_phys) };

    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`) on CPU 0 after
    // `feature::early_init_percpu` and before `feature::cpu_feature_init` (so PCID is still
    // disabled and `cpu_feature_init` is not running concurrently).
    unsafe { percpu_init() };

    // SAFETY: Caller guarantees single-threaded early boot on CPU 0 at CPL 0 with architectural
    // MTRR and PAT MSRs accessible.
    unsafe { mmu_mem_type_init() };

    // Unmap the lower identity mapping.
    // SAFETY: `ROOT_PAGE_TABLE_PHYS` was initialized from `CR3.base()` above, caller guarantees
    // the physmap maps `CR3.base()` and no executing code, stack, or live Rust references reside
    // in `PML4[0]`, and during single-threaded early boot CPU 0 exclusively owns entry 0 of the
    // live root PML4 table in the physmap.
    // Relaxed suffices: `tlb_global_invalidate` immediately below serializes the unmap.
    unsafe { (*root_page_table()).store(0, Ordering::Relaxed) };

    // As we are still in early init code we cannot use the general page invalidation mechanisms,
    // specifically ones that might use `mp::sync_exec` or kcounters, so just drop the entire tlb.
    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`) after
    // `feature::early_init_percpu`, and `percpu_init` just enabled `CR4.PGE`.
    unsafe { tlb_global_invalidate() };

    // Get the address width from the CPU.
    let addr_size_info = feature::x86_get_cpuid_leaf(X86CpuidLeafNum::ExtAddressSizes)
        .map_or(AddressSizeInfo::from(0), |leaf| AddressSizeInfo::from(leaf.a));
    let vaddr_width = addr_size_info.linear_addr_bits();
    let paddr_width = addr_size_info.phys_addr_bits();

    let huge_pages = feature::x86_feature_test(X86_FEATURE_HUGE_PAGE);
    // SAFETY: Caller guarantees single-threaded early boot on CPU 0 before SMP bringup.
    unsafe { SUPPORTS_HUGE_PAGES.get().write(huge_pages) };

    // If we got something meaningful, override the defaults.
    // Some combinations of CPUs on certain emulators seem to return
    // nonsense paddr widths (1), so trim it.
    if paddr_width > max_paddr_width() {
        // SAFETY: Caller guarantees single-threaded early boot on CPU 0 before SMP bringup.
        unsafe { G_MAX_PADDR_WIDTH.get().write(paddr_width) };
    }

    if vaddr_width > max_vaddr_width() {
        // SAFETY: Caller guarantees single-threaded early boot on CPU 0 before SMP bringup.
        unsafe { G_MAX_VADDR_WIDTH.get().write(vaddr_width) };
    }

    ltracef!("paddr_width {} vaddr_width {}\n", max_paddr_width(), max_vaddr_width());

    // SAFETY: Caller guarantees single-threaded early boot on CPU 0 before any concurrent access
    // to `PCID_ALLOCATOR`.
    unsafe {
        Pin::static_ref(&PCID_ALLOCATOR)
            .init_pin(GlobalPcidAllocator::init())
            .expect("PCID allocator init");
    }
}

/// Logs detected x86 MMU capabilities and validates virtual address width assumptions.
pub(super) fn init() {
    let max_paddr_width = max_paddr_width();
    let max_vaddr_width = max_vaddr_width();
    kprintln!(
        "MMU: max physical address bits {max_paddr_width:u} max virtual address bits \
         {max_vaddr_width:u}"
    );
    if feature::x86_feature_pcid_enabled() {
        kprintln!("MMU: Using PCID + INVPCID");
    } else if feature::x86_feature_invpcid() {
        kprintln!("MMU: Using INVPCID");
    }

    assert!(
        max_vaddr_width >= X86_VADDR_BITS,
        "Maximum number of virtual address bits ({max_vaddr_width}) is less than the assumed \
         number of bits being used ({X86_VADDR_BITS})"
    );
}

/// Called once on the BSP after CPU feature init has been completed.
///
/// # Safety
///
/// The caller must ensure that:
/// - This function is called once at CPL 0 on CPU 0 with interrupts disabled (`ints_disabled()`).
/// - `feature::cpu_feature_init` has completed (and is not running concurrently) so PCID
///   availability is finalized.
/// - If PCID is enabled, the CPU is in 64-bit mode with `CR3[11:0] == 0`.
pub(super) unsafe fn prevm_init() {
    // Use of PCID is detected late and on the boot cpu this happens after `percpu_init`
    // and so we enable it again here. For other CPUs, and when coming in and out of suspend, it
    // will happen correctly in `percpu_init`.
    let mut cr4 = CR4.read();
    cr4.set_pcide(feature::x86_feature_pcid_enabled());
    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`) after
    // `cpu_feature_init` has completed, and `CR3[11:0] == 0` in 64-bit mode when enabling
    // `PCIDE`; `PCIDE` is only enabled when supported by the CPU and enabled in boot options.
    unsafe { CR4.write(cr4) };
}

/// Initializes per-CPU x86 MMU control registers (`CR0`, `CR4`, and `IA32_EFER`).
///
/// # Safety
///
/// The caller must ensure that:
/// - The current privilege level is CPL 0 and interrupts are disabled (`ints_disabled()`).
/// - `feature::early_init_percpu` has populated the boot CPUID cache and SMAP feature flag, and
///   this call does not run concurrently with `feature::cpu_feature_init`.
/// - If `feature::x86_feature_pcid_enabled()` is true (enabling `CR4.PCIDE`), the CPU is in
///   64-bit mode with `CR3[11:0] == 0`.
pub(super) unsafe fn percpu_init() {
    let mut cr0 = CR0.read();
    cr0.set_wp(true) // Set write protect.
        .set_nw(false) // Clear not-write-through.
        .set_cd(false); // Clear cache-disable.
    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`); enabling WP
    // and normal caching preserves paging and protected-mode invariants.
    unsafe { CR0.write(cr0) };

    // Set or clear the SMEP & SMAP & PCIDE bits in CR4 based on features we've detected.
    // Make sure global pages are enabled.
    let mut cr4 = CR4.read();
    cr4.set_smep(feature::x86_feature_test(X86_FEATURE_SMEP));
    cr4.set_smap(feature::x86_feature_has_smap());
    cr4.set_pcide(feature::x86_feature_pcid_enabled());
    cr4.set_pge(true);
    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`), feature
    // detection is not racing with `cpu_feature_init`, each feature bit is only enabled if
    // supported by the CPU, and `CR3[11:0] == 0` in 64-bit mode when enabling `PCIDE`.
    unsafe { CR4.write(cr4) };

    // Set NXE bit in X86_MSR_IA32_EFER.
    // SAFETY: Caller guarantees CPL 0 with interrupts disabled (`ints_disabled()`); `IA32_EFER` is
    // an architectural MSR on x86-64 and setting `NXE` preserves long-mode operation.
    unsafe {
        let mut efer_msr = read_msr(X86_MSR_IA32_EFER);
        efer_msr |= X86_EFER_NXE;
        write_msr(X86_MSR_IA32_EFER, efer_msr);
    }
}

#[cfg(ktest)]
/// x86 mmu tests
#[unittest::suite(name = "x86_mmu")]
mod tests {
    use kprint::kformat;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok,
    };

    use super::super::USER_ASPACE_BASE;
    use crate::kernel::bits::bits_shift;
    use crate::top::handoff::{physmap_base, physmap_size};
    use crate::vm::arch_vm_aspace::ARCH_UNMAP_OPTION_ENLARGE;
    use crate::vm::pmm;
    use crate::vm::vm_aspace::VmAspace;

    /// One gibibyte in bytes.
    const GB: usize = 1024 * 1024 * 1024;
    /// Bit shift of the PML4 page table level.
    const PML4_SHIFT: usize = aspace_bindings::kX86Pml4Shift;
    /// Physical frame mask for 4 KiB pages and non-terminal page table entries.
    const X86_PG_FRAME: u64 = aspace_bindings::kX86PgFrame;

    /// # Safety
    ///
    /// `pml4` must point to a valid `NO_OF_PT_ENTRIES`-entry PML4 page table in the physmap.
    /// Every present non-leaf entry along the walk for `va` must be non-large
    /// (`X86_MMU_PG_PS == 0`) and point to a valid `NO_OF_PT_ENTRIES`-entry page table in the
    /// physmap, and all visited page tables must remain live for the duration of the walk.
    unsafe fn check_virtual_address_mapped(pml4: *const AtomicU64, va: usize) -> bool {
        const PAGE_TABLE_LEVELS: usize = 4;

        // Virtual Address is split at [47:39], [38:30], [29:21], [20:12]
        let va64 = va as u64;
        let offsets: [usize; PAGE_TABLE_LEVELS] = [
            bits_shift(va64, 47, 39) as usize,
            bits_shift(va64, 38, 30) as usize,
            bits_shift(va64, 29, 21) as usize,
            bits_shift(va64, 20, 12) as usize,
        ];
        let mut current_level = pml4;
        for (i, &index) in offsets.iter().enumerate() {
            // SAFETY: Caller guarantees `current_level` points to a valid `NO_OF_PT_ENTRIES`-entry
            // page table in the physmap, and `index < NO_OF_PT_ENTRIES` (9-bit slice). Acquire
            // synchronizes-with Release child page-table publication (and lowers to a plain `mov`
            // on x86-64).
            let pte = unsafe { (*current_level.add(index)).load(Ordering::Acquire) };
            if (pte & X86_MMU_PG_P) == 0 {
                return false;
            }

            if i + 1 < PAGE_TABLE_LEVELS {
                current_level = paddr_to_physmap_ptr(PAddr((pte & X86_PG_FRAME) as usize));
            }
        }
        true
    }

    /// user-aspace page table tests
    #[test]
    fn user_aspace_page_table_tests() {
        const PT_PER_PAGE_TABLE: usize = page::SIZE / size_of::<u64>();
        const USER_PT_PER_PAGE_TABLE: usize = PT_PER_PAGE_TABLE / 2;
        {
            const TEST_ASPACE_SIZE: usize = 4 * 1024 * 1024 * 1024;
            const TEST_VIRTUAL_ADDRESS: usize = TEST_ASPACE_SIZE - page::SIZE;
            // Basic test - make an aspace, map something, query it, check page tables, unmap
            // SAFETY: `[0, TEST_ASPACE_SIZE)` is a valid non-empty (`size > 0`), non-overflowing,
            // non-aliased canonical lower-half user range for `mmu_flags == 0`, and `test_paf` is
            // `None`.
            let aspace_init =
                unsafe { X86ArchVmAspace::new_init(VAddr(0), TEST_ASPACE_SIZE, 0, None) };
            stack_pin_init!(let aspace = aspace_init);
            let mut destroy_aspace = zr::defer(|| {
                // SAFETY: `aspace` is a local, standalone, inactive aspace with no concurrent
                // operations and no unified aspaces referencing it; early exit only happens before
                // `map` (if `init` or `pmm::alloc_page` fails), so no mappings remain.
                let _ = unsafe { aspace.destroy() };
            });
            // SAFETY: `aspace` is a freshly constructed, pinned, non-kernel (`flags == 0`) user
            // aspace with non-empty canonical range `[0, TEST_ASPACE_SIZE)`, initialized once with
            // no concurrent accesses after `early_init`, and kept pinned/live until after
            // `aspace.destroy()` completes (directly or via `destroy_aspace`).
            assert_ok!(unsafe { aspace.init() });
            let pml4: *const AtomicU64 = paddr_to_physmap_ptr(aspace.arch_table_phys());
            // Expect no user mode mappings in an empty address space.
            for i in 0..USER_PT_PER_PAGE_TABLE {
                // SAFETY: `aspace` was initialized above so `pml4` points to a valid
                // `NO_OF_PT_ENTRIES`-entry PML4 page table in the physmap, and
                // `i < USER_PT_PER_PAGE_TABLE < NO_OF_PT_ENTRIES`. Relaxed suffices: `aspace` is
                // local and inactive, and atomic load avoids data races on page table memory.
                let entry = unsafe { (*pml4.add(i)).load(Ordering::Relaxed) };
                expect_eq!(0u64, entry);
            }

            let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
            // SAFETY: `aspace` is initialized, non-unified, and local/inactive in the booted
            // kernel (CPL 0 after MMU init); `pa` is a valid PMM-allocated physical page owned by
            // this test; `1 * page::SIZE` does not overflow; and
            // `[TEST_VIRTUAL_ADDRESS, TEST_ASPACE_SIZE)` lies within `aspace`'s owned non-aliased
            // canonical range `[0, TEST_ASPACE_SIZE)`.
            expect_ok!(unsafe {
                aspace.map(
                    VAddr(TEST_VIRTUAL_ADDRESS),
                    &[pa],
                    ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
                    ExistingEntryAction::Error,
                )
            });
            // Directly examine page tables to ensure there's a mapping.
            // SAFETY: `pml4` is the live root PML4 table in the physmap of the local, inactive
            // `aspace`; only a single 4 KiB page was mapped above, so every present non-leaf entry
            // along the walk for `TEST_VIRTUAL_ADDRESS` is non-large (`X86_MMU_PG_PS == 0`) and
            // points to a live physmap-backed page table for the duration of the walk.
            expect_true!(unsafe { check_virtual_address_mapped(pml4, TEST_VIRTUAL_ADDRESS) });

            // Use `query()` interface to find a mapping.
            let mut retrieved_pa = MaybeUninit::<PAddr>::uninit();
            let mut mmu_flags = MaybeUninit::<ArchMmuFlags>::uninit();
            let query_res = aspace.query(
                VAddr(TEST_VIRTUAL_ADDRESS),
                Some(&mut retrieved_pa),
                Some(&mut mmu_flags),
            );
            expect_ok!(query_res);
            if query_res.is_ok() {
                // SAFETY: `query` returned `Ok(())`, initializing `retrieved_pa`.
                let retrieved_pa = unsafe { retrieved_pa.assume_init() };
                expect_eq!(pa.0, retrieved_pa.0);
            }

            // SAFETY: `aspace` is initialized, non-unified, and local/inactive in the booted
            // kernel (CPL 0 after MMU init); `1 * page::SIZE` does not overflow;
            // `[TEST_VIRTUAL_ADDRESS, TEST_ASPACE_SIZE)` lies within `aspace`'s owned non-aliased
            // canonical range `[0, TEST_ASPACE_SIZE)`; and `ARCH_UNMAP_OPTION_ENLARGE` does not
            // set `ARCH_UNMAP_OPTION_HARVEST`.
            expect_ok!(unsafe {
                aspace.unmap(VAddr(TEST_VIRTUAL_ADDRESS), 1, ARCH_UNMAP_OPTION_ENLARGE)
            });
            // SAFETY: `pml4` is the live root PML4 table in the physmap of the local, inactive
            // `aspace`; all user mappings were unmapped above so the walk terminates at the empty
            // PML4 entry while `pml4` remains live.
            expect_false!(unsafe { check_virtual_address_mapped(pml4, TEST_VIRTUAL_ADDRESS) });
            // Expect no user mode mappings after the user mapping was removed.
            for i in 0..USER_PT_PER_PAGE_TABLE {
                // SAFETY: `pml4` points to a valid `NO_OF_PT_ENTRIES`-entry PML4 page table in the
                // physmap, and `i < USER_PT_PER_PAGE_TABLE < NO_OF_PT_ENTRIES`. Relaxed suffices:
                // `aspace` is local and inactive, and atomic load avoids data races on page table
                // memory.
                let entry = unsafe { (*pml4.add(i)).load(Ordering::Relaxed) };
                expect_eq!(0u64, entry);
            }
            // SAFETY: `vm_page` was freshly allocated by `pmm::alloc_page` (non-loaned, not in any
            // page queue), exclusively owned by this test, unmapped above, and freed once here.
            unsafe { pmm::free_page(vm_page) };

            destroy_aspace.cancel();
            // SAFETY: `aspace` is a local, standalone, inactive aspace with no concurrent
            // operations, no unified aspaces referencing it, and all mappings unmapped above.
            expect_ok!(unsafe { aspace.destroy() });
        }
    }

    /// Returns `(ok, pte, step)` where `ok` is true if there was a valid translation or if the
    /// page was not present and the translation path had a safe `phys_addr`.
    ///
    /// Returns the terminal page table entry in `pte` and amount to increment address to get the
    /// next page table entry in `step`.
    ///
    /// # Safety
    ///
    /// `pml4` must point to a valid `NO_OF_PT_ENTRIES`-entry PML4 page table in the physmap.
    /// Every present non-large (`X86_MMU_PG_PS == 0`) non-leaf entry along the walk for `va` must
    /// point to a valid `NO_OF_PT_ENTRIES`-entry page table in the physmap, and all visited page
    /// tables must remain live for the duration of the walk.
    unsafe fn check_virtual_address_l1tf_invariant(
        pml4: *const AtomicU64,
        va: usize,
    ) -> (bool, u64, usize) {
        const PAGE_TABLE_LEVELS: usize = 4;

        // Virtual Address is split at [47:39], [38:30], [29:21], [20:12]
        let va64 = va as u64;
        let offsets: [usize; PAGE_TABLE_LEVELS] = [
            bits_shift(va64, 47, 39) as usize,
            bits_shift(va64, 38, 30) as usize,
            bits_shift(va64, 29, 21) as usize,
            bits_shift(va64, 20, 12) as usize,
        ];
        let mut current_level = pml4;
        let mut next_step: usize = 512 * GB;
        let mut last_pte: u64 = 0;
        let mut last_step: usize = 0;
        // Walk the page tables down for address `va` until we hit a leaf PTE or a not-present PTE.
        for (i, &index) in offsets.iter().enumerate() {
            // SAFETY: Caller guarantees `current_level` points to a valid `NO_OF_PT_ENTRIES`-entry
            // page table in the physmap, and `index < NO_OF_PT_ENTRIES` (9-bit slice). Acquire
            // synchronizes-with Release child page-table publication (and lowers to a plain `mov`
            // on x86-64).
            let pte = unsafe { (*current_level.add(index)).load(Ordering::Acquire) };

            last_pte = pte;
            last_step = next_step;
            // L1TF Invariant: If P == 0, then the address must be zero or some safe address.
            if (pte & X86_MMU_PG_P) == 0 {
                return ((pte & X86_PG_FRAME) == 0, last_pte, last_step);
            }
            if i == 0 {
                debug_assert!((pte & X86_MMU_PG_PS) == 0); // No 512 GB pages.
            }
            // On finding a large page, terminate the walk early.
            if (pte & X86_MMU_PG_PS) != 0 {
                return (true, last_pte, last_step);
            }

            if i + 1 < PAGE_TABLE_LEVELS {
                current_level = paddr_to_physmap_ptr(PAddr((pte & X86_PG_FRAME) as usize));
                next_step >>= ADDR_OFFSET; // next_step steps by the address space under this PTE
            }
        }
        (true, last_pte, last_step)
    }

    /// l1tf test
    #[test]
    fn l1tf_test() {
        // Mitigating L1TF requires that no PTE with the present bit set to false points to a page
        // frame. Check the page tables for the kernel physmap and for the bottom 512 GB of the
        // user address space of the current address space.
        //
        // A complete check would check every valid address of every address space, which could
        // take too long to be included in a kernel unit test; based on examination of code and
        // this unit test, we have some confidence the kernel is not breaking this invariant.
        const USER_MEMORY_TO_CHECK: usize = 512 * GB;

        // Check all page tables for the physmap, to make sure there are no page table entries with
        // a valid address but the present bit not set.
        let pml4: *const AtomicU64 =
            paddr_to_physmap_ptr(VmAspace::kernel_aspace().arch_aspace().arch_table_phys());
        let mut addr = physmap_base();
        let physmap_end = addr + physmap_size();
        while addr < physmap_end {
            // SAFETY: `pml4` is the live kernel PML4 table in the physmap; every present non-large
            // non-leaf entry along the physmap walk points to a valid `NO_OF_PT_ENTRIES`-entry
            // kernel page table in the physmap that remains live for the kernel's lifetime.
            let (ok, pte, step) = unsafe { check_virtual_address_l1tf_invariant(pml4, addr) };
            debug_assert!(step > 0);
            if !ok {
                let mut error_address = [0u8; 64];
                let msg =
                    core::str::from_utf8(kformat!(&mut error_address, "{addr:#x} pte={pte:x}"))
                        .unwrap_or("");
                expect_true!(ok, msg);
            }
            addr += step;
        }

        // Check `USER_MEMORY_TO_CHECK` addresses, to make sure there are no page tables with a
        // valid address but with the present bit not set.
        let mut addr = USER_ASPACE_BASE;
        let user_end = USER_ASPACE_BASE + USER_MEMORY_TO_CHECK;
        while addr < user_end {
            // SAFETY: `pml4` is the live kernel PML4 table in the physmap; `early_init` clears the
            // boot identity map (`PML4[0]`) and `kernel_aspace` has no lower-half mappings (nor
            // dynamically freed page tables), so no non-leaf entries are present in this range and
            // `pml4` remains live for the kernel's lifetime.
            let (ok, pte, step) = unsafe { check_virtual_address_l1tf_invariant(pml4, addr) };
            if !ok {
                let mut error_address = [0u8; 64];
                let msg =
                    core::str::from_utf8(kformat!(&mut error_address, "{addr:#x} pte={pte:x}"))
                        .unwrap_or("");
                expect_true!(ok, msg);
            }
            addr += step;
        }
    }

    /// Ensure the physmap is marked no-execute.
    #[test]
    fn physmap_nx() {
        let kernel_arch_aspace = VmAspace::kernel_aspace().arch_aspace();
        let base = physmap_base();
        let end = base + physmap_size();
        for addr in (base..end).step_by(page::SIZE) {
            let res = kernel_arch_aspace.query(addr);
            if let Ok((_paddr, mmu_flags)) = res {
                expect_eq!(0, mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE);
            } else {
                expect_err!(res, Status::NOT_FOUND);
            }
        }
    }

    // TODO(https://fxbug.dev/42083004): Move this to the arch-agnostic tests in
    // zircon/kernel/tests/mmu_tests.rs once unified aspaces are supported on all architectures.
    /// Ensure that `destroy` works on unified aspaces without triggering lockdep.
    #[test]
    fn destroy_unified() {
        // Create a shared and restricted aspace that do not share a PML4 entry.
        const TEST_ASPACE_SIZE: usize = 4 * page::SIZE;
        const TEST_SHARED_ASPACE_BASE: usize = 1usize << PML4_SHIFT;
        // SAFETY: `[0, TEST_ASPACE_SIZE)` is a valid non-empty (`size > 0`), non-overflowing,
        // non-aliased canonical lower-half user range for `mmu_flags == 0`, and `test_paf` is
        // `None`.
        let restricted_init =
            unsafe { X86ArchVmAspace::new_init(VAddr(0), TEST_ASPACE_SIZE, 0, None) };
        stack_pin_init!(let restricted = restricted_init);
        let mut destroy_restricted = zr::defer(|| {
            // SAFETY: `restricted` is local, inactive, empty, has no concurrent operations, and
            // any unified aspace referencing it is destroyed first by LIFO drop order.
            let _ = unsafe { restricted.destroy() };
        });
        // SAFETY: `restricted` is a freshly constructed, pinned user aspace (`flags == 0`) with
        // non-empty canonical range `[0, TEST_ASPACE_SIZE)`, initialized once with no concurrent
        // accesses after `early_init`, and kept pinned/live until after `restricted.destroy()`
        // completes (directly or via `destroy_restricted`).
        assert_ok!(unsafe { restricted.init_restricted() });
        // SAFETY: `[TEST_SHARED_ASPACE_BASE, TEST_SHARED_ASPACE_BASE + TEST_ASPACE_SIZE)` is a
        // valid non-empty (`size > 0`), non-overflowing, non-aliased canonical lower-half user
        // range (PML4 index 1) for `mmu_flags == 0`, and `test_paf` is `None`.
        let shared_init = unsafe {
            X86ArchVmAspace::new_init(VAddr(TEST_SHARED_ASPACE_BASE), TEST_ASPACE_SIZE, 0, None)
        };
        stack_pin_init!(let shared = shared_init);
        let mut destroy_shared = zr::defer(|| {
            // SAFETY: `shared` is local, inactive, empty, has no concurrent operations, any
            // unified aspace referencing it is destroyed first by LIFO drop order, and its
            // immutable `(base, size)` matches what `init_shared` used.
            let _ = unsafe { shared.destroy() };
        });
        // SAFETY: `shared` is a freshly constructed, pinned user aspace (`flags == 0`) with
        // non-empty canonical range `[TEST_SHARED_ASPACE_BASE, TEST_SHARED_ASPACE_BASE +
        // TEST_ASPACE_SIZE)`, initialized once with no concurrent accesses after `early_init`, and
        // kept pinned/live until after `shared.destroy()` completes (directly or via
        // `destroy_shared`).
        assert_ok!(unsafe { shared.init_shared() });

        // Create a unified aspace consisting of the above aspaces.
        // SAFETY: `[0, TEST_ASPACE_SIZE)` is a valid non-empty (`size > 0`), non-overflowing,
        // non-aliased canonical lower-half user range for `mmu_flags == 0`, and `test_paf` is
        // `None`.
        let unified_init =
            unsafe { X86ArchVmAspace::new_init(VAddr(0), TEST_ASPACE_SIZE, 0, None) };
        stack_pin_init!(let unified = unified_init);
        let mut destroy_unified = zr::defer(|| {
            // SAFETY: `unified` is local, inactive, and has no concurrent operations; no unified
            // aspace references it, and `shared`/`restricted` remain live until after this defer
            // runs in LIFO drop order.
            let _ = unsafe { unified.destroy() };
        });
        // SAFETY: `unified` is a freshly constructed, pinned user aspace (`flags == 0`)
        // initialized once with no concurrent accesses after `early_init`; `shared` and
        // `restricted` were initialized via `init_shared`/`init_restricted` with non-zero sizes
        // and disjoint PML4 ranges (`restricted` in PML4[0] < `shared` in PML4[1]); `restricted`
        // is empty and not attached to any other unified aspace; and all three remain pinned/live
        // until `unified.destroy()` completes before `restricted`/`shared` are destroyed.
        assert_ok!(unsafe { unified.init_unified(&shared, &restricted) });

        // Destroy all 3 and make sure it succeeds.
        destroy_unified.cancel();
        // SAFETY: `unified` is local, inactive, and has no concurrent operations, and its
        // constituent `shared` and `restricted` aspaces are still live.
        expect_ok!(unsafe { unified.destroy() });
        destroy_restricted.cancel();
        // SAFETY: `restricted` is local, inactive, empty, has no concurrent operations, and
        // `unified` was destroyed above.
        expect_ok!(unsafe { restricted.destroy() });
        destroy_shared.cancel();
        // SAFETY: `shared` is local, inactive, empty, has no concurrent operations, `unified` was
        // destroyed above, and its immutable `(base, size)` matches what `init_shared` used.
        expect_ok!(unsafe { shared.destroy() });
    }
}
