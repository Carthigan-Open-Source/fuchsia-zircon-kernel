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
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering, fence};

use debug::{ltracef, ltracef_level};
use id_allocator::IdAllocator;
use kprint::kprintln;
use ksync::LockToken;
use lazy_init::LazyInit;
use libarch::x86::cpuid::AddressSizeInfo;
use libarch::x86::{CR0, CR3, CR4, ControlRegister3, ControlRegister3Pcid, serialize_instructions};
use pin_init::{PinInit, pin_data, pin_init, pin_init_from_closure, pinned_drop};
use zx_status::Status;

use super::aspace_bindings;
use super::feature::{
    self, BootStatic, X86_FEATURE_HUGE_PAGE, X86_FEATURE_SMEP, X86_FEATURE_SVM, X86_FEATURE_SVM_NP,
    X86_FEATURE_VMX, X86CpuidLeafNum,
};
use super::hypervisor::svm::cpu_state::broadcast_svm_tlb_shootdown;
use super::hypervisor::vmx::cpu_state::{broadcast_invept, vmx_ept_supports_large_pages};
use super::hypervisor::vmx::invalidate::ept_pointer_from_pml4;
use super::ioport::{IoBitmap, clear_tss_io_bitmap, set_tss_io_bitmap};
use super::mmu_mem_types::mmu_mem_type_init;
use super::mp::arch_curr_cpu_num;
use super::page_tables::{
    IntermediatePtFlags, PageTableLevel, PageTablePolicy, PtFlags, PteKind, TlbTracker,
    X86PageTable, X86PageTableLockClass,
};
use super::registers::{X86_EFER_NXE, X86_MSR_IA32_EFER};
use super::vm::is_vaddr_canonical;
use super::x86::{read_msr, write_msr, x86_set_cr3};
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
// Count of the number of times an NPT TLB invalidation got performed.
define_kcounter!(NPT_TLB_INVALIDATIONS, "mmu.npt_tlb_invalidations", Sum);
// Count the total number of context switches on the cpu
define_kcounter!(CONTEXT_SWITCHES, "mmu.context_switches", Sum);
// Count the total number of fast context switches on the cpu (using PCID feature)
define_kcounter!(CONTEXT_SWITCHES_PCID, "mmu.context_switches_pcid", Sum);

zr::static_assert!(page::SIZE == 4096);

/// Number of entries per x86-64 page table page.
pub const NO_OF_PT_ENTRIES: usize = aspace_bindings::kX86NoOfPtEntries;
/// Bit shift of the Page Map Level 4 (PML4) level.
pub const PML4_SHIFT: usize = aspace_bindings::kX86Pml4Shift;
/// Bit shift of the Page Directory Pointer (PDP) level.
pub const PDP_SHIFT: usize = aspace_bindings::kX86PdpShift;
/// Bit shift of the Page Directory (PD) level.
pub const PD_SHIFT: usize = aspace_bindings::kX86PdShift;
/// Bit shift of the Page Table (PT) level.
pub const PT_SHIFT: usize = aspace_bindings::kX86PtShift;
/// Number of virtual address bits indexed at each page table level.
pub const ADDR_OFFSET: usize = aspace_bindings::kX86AddrOffset;

/// Page table entry present bit (`P`).
pub const X86_MMU_PG_P: u64 = aspace_bindings::kX86MmuPgP;
/// Page table entry read/write bit (`R/W`).
pub const X86_MMU_PG_RW: u64 = aspace_bindings::kX86MmuPgRw;
/// Page table entry user/supervisor bit (`U/S`).
const X86_MMU_PG_U: u64 = aspace_bindings::kX86MmuPgU;
/// Page table entry accessed bit (`A`).
pub(super) const X86_MMU_PG_A: u64 = aspace_bindings::kX86MmuPgA;
/// Page table entry dirty bit (`D`).
pub(super) const X86_MMU_PG_D: u64 = aspace_bindings::kX86MmuPgD;
/// Page table entry page size bit (`PS`).
pub const X86_MMU_PG_PS: u64 = aspace_bindings::kX86MmuPgPs;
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
/// Bitmask of x86-64 large-page entry flag bits (including the large PAT bit).
pub(super) const X86_LARGE_FLAGS_MASK: u64 = aspace_bindings::kX86LargeFlagsMask;
/// Physical address mask for 32-bit PAE `CR3` (32-byte aligned PDPT base).
pub const X86_PDPT_ADDR_MASK: u64 = aspace_bindings::kX86PdptAddrMask;
/// Physical frame mask for 4 KiB pages and non-terminal page table entries.
pub const X86_PG_FRAME: u64 = aspace_bindings::kX86PgFrame;
/// Physical frame mask for 2 MiB large page entries.
pub const X86_LARGE_PAGE_FRAME: u64 = aspace_bindings::kX86LargePageFrame;
/// Physical frame mask for 1 GiB huge page entries.
pub const X86_HUGE_PAGE_FRAME: u64 = aspace_bindings::kX86HugePageFrame;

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
/// EPT accessed bit (`A`).
const X86_EPT_A: u64 = aspace_bindings::kX86EptA;
/// EPT dirty bit (`D`).
const X86_EPT_D: u64 = aspace_bindings::kX86EptD;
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
zr::static_assert!(
    super::vm::X86_CANONICAL_ADDRESS_MASK == !((1usize << (X86_VADDR_BITS - 1)) - 1)
);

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

mod mmu_tlb_tracker {
    use core::mem::{MaybeUninit, offset_of, size_of};

    use super::super::page_tables::{PageTableLevel, PteKind, TlbTracker};
    use crate::kernel::types::VAddr;

    /// High-level invalidation behavior of an [`super::MmuPolicy`] page table.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum MmuTrackerKind {
        /// Kernel address space (`MmuPolicy::Kernel`): global leaves, non-global paging-structure
        /// caches aliased into all user PCIDs.
        Kernel,
        /// Shared user address space: aliased into many unified PCIDs, always full non-global.
        Shared,
        /// Independent or restricted user address space.
        User,
    }

    /// Borrowed view of the pending invalidation state inside [`MmuTlbTracker`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum PendingBatch<'a> {
        /// No entries modified yet.
        Empty,
        /// Individual virtual addresses queued in `addrs`.
        Addrs(&'a [VAddr]),
        /// Full TLB invalidation for this address space context.
        Full,
    }

    /// Policy-owned TLB invalidation tracker for [`super::MmuPolicy`].
    // Keep 1-byte `kind` and `state` metadata ahead of `addrs` for 1-byte `disp8` addressing
    // inside `ConsistencyManager`.
    #[repr(C)]
    pub(super) struct MmuTlbTracker {
        kind: MmuTrackerKind,
        // Safety invariant: `state` is `Self::STATE_EMPTY` (`0`), `Self::STATE_FULL` (`u8::MAX`),
        // or a queued count in `1..=Self::MAX_ITEMS as u8`. Whenever `1 <= state <=
        // Self::MAX_ITEMS as u8`, `addrs[..usize::from(state)]` are initialized `VAddr` values
        // previously passed to `TlbTracker::record` since construction or the last `clear()`.
        state: u8,
        addrs: [MaybeUninit<VAddr>; Self::MAX_ITEMS],
    }

    zr::static_assert!(MmuTlbTracker::MAX_ITEMS > 0);
    zr::static_assert!(MmuTlbTracker::MAX_ITEMS < u8::MAX as usize);
    zr::static_assert!(offset_of!(MmuTlbTracker, addrs) == 8);
    zr::static_assert!(
        size_of::<MmuTlbTracker>() == 8 + MmuTlbTracker::MAX_ITEMS * size_of::<VAddr>()
    );

    impl MmuTlbTracker {
        /// Maximum number of individual virtual addresses queued before promoting to a full
        /// shootdown.
        pub(super) const MAX_ITEMS: usize = 32;

        const STATE_EMPTY: u8 = 0;
        const STATE_FULL: u8 = u8::MAX;

        #[inline]
        pub(super) fn new(kind: MmuTrackerKind) -> Self {
            // Invariant: `state` is `STATE_EMPTY`, so no slots in `addrs` need initialization.
            Self {
                kind,
                state: Self::STATE_EMPTY,
                addrs: [const { MaybeUninit::uninit() }; Self::MAX_ITEMS],
            }
        }

        #[inline]
        pub(super) fn kind(&self) -> MmuTrackerKind {
            self.kind
        }

        /// Returns a borrowed view of the pending invalidations queued in `self`.
        ///
        /// # Safety-usable invariant
        ///
        /// When returning `PendingBatch::Addrs(addrs)`:
        ///
        /// - `1 <= addrs.len() <= Self::MAX_ITEMS`.
        /// - Every `VAddr` in `addrs` was previously passed to [`TlbTracker::record`] on `self`
        ///   since construction or the last [`TlbTracker::clear`].
        #[inline]
        pub(super) fn pending(&self) -> PendingBatch<'_> {
            match self.state {
                Self::STATE_EMPTY => PendingBatch::Empty,
                Self::STATE_FULL => PendingBatch::Full,
                len => {
                    let len = usize::from(len);
                    debug_assert!(len <= Self::MAX_ITEMS);
                    // SAFETY:
                    // - By `MmuTlbTracker`'s safety invariant on `state`, `self.state` is
                    //   `STATE_EMPTY`, `STATE_FULL`, or in `1..=Self::MAX_ITEMS as u8`; the
                    //   preceding match arms rule out `STATE_EMPTY` and `STATE_FULL`, so
                    //   `1 <= len <= Self::MAX_ITEMS == self.addrs.len()`, discharging
                    //   `slice::get_unchecked`'s bounds precondition.
                    // - By the same invariant, every element in `self.addrs[..len]` was
                    //   initialized via `MaybeUninit::write` with a valid `VAddr`, discharging
                    //   `MaybeUninit::assume_init_ref`'s initialization precondition.
                    let addrs = unsafe { self.addrs.get_unchecked(..len).assume_init_ref() };
                    PendingBatch::Addrs(addrs)
                }
            }
        }
    }

    impl TlbTracker for MmuTlbTracker {
        fn record(&mut self, vaddr: VAddr, level: PageTableLevel, kind: PteKind) {
            debug_assert!(!(level == PageTableLevel::PtL && kind == PteKind::NonTerminal));
            debug_assert!(!(level == PageTableLevel::Pml4L && kind == PteKind::Terminal));

            // Promote immediately to a full shootdown when:
            // - already marked `Full`;
            // - this is a shared aspace (which always performs a full non-global shootdown);
            // - a `Pml4L` entry was modified (always expensive to flush per-page); or
            // - a non-terminal kernel paging-structure entry (`PDE`, `PDPTE`, or `PML4E`) was
            //   modified or unlinked. Non-terminal paging-structure entries have no Global (`G`)
            //   bit, so CPU paging-structure caches (e.g., PDE/PDPTE caches) tag aliased kernel
            //   entries with the active PCID. Under `CR4.PCIDE == 1`, `INVLPG` only invalidates
            //   paging-structure caches for the current PCID, leaving non-current PCIDs holding
            //   stale pointers to freed kernel page-table pages until a cross-PCID invalidation
            //   (`INVPCID` mode 2 / `CR4.PGE` toggle) flushes all PCIDs. Non-PCID
            //   (`CR4.PCIDE == 0`) intentionally shares this unconditional promotion for
            //   simplicity because kernel paging-structure unlinks are rare.
            if self.state == Self::STATE_FULL
                || self.kind == MmuTrackerKind::Shared
                || level == PageTableLevel::Pml4L
                || (self.kind == MmuTrackerKind::Kernel && kind == PteKind::NonTerminal)
            {
                // Invariant: `STATE_FULL` requires no initialized slots in `addrs`.
                self.state = Self::STATE_FULL;
                return;
            }

            let len = usize::from(self.state);
            if len >= Self::MAX_ITEMS {
                core::hint::cold_path();
                // Invariant: `STATE_FULL` requires no initialized slots in `addrs`.
                self.state = Self::STATE_FULL;
                return;
            }
            // Invariant: Prior state was `STATE_EMPTY` (`0`) or in `1..Self::MAX_ITEMS`, so
            // `addrs[..len]` are already initialized with prior `record` values; writing
            // `addrs[len]` initializes `addrs[..len + 1]` and `1 <= len + 1 <= Self::MAX_ITEMS`.
            self.addrs[len].write(vaddr);
            self.state = (len + 1) as u8;
        }

        #[inline]
        fn set_full_shootdown(&mut self) {
            // Invariant: `STATE_FULL` requires no initialized slots in `addrs`.
            self.state = Self::STATE_FULL;
        }

        #[inline]
        fn is_pending(&self) -> bool {
            self.state != Self::STATE_EMPTY
        }

        #[inline]
        fn clear(&mut self) {
            // Invariant: `STATE_EMPTY` requires no initialized slots in `addrs`.
            self.state = Self::STATE_EMPTY;
        }
    }
}

use mmu_tlb_tracker::{MmuTlbTracker, MmuTrackerKind, PendingBatch};

/// Concrete per-CPU target for a single PCID-tagged user or unified address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PcidTarget {
    /// PCID (`< 4096`) assigned to the target address space.
    pcid: u16,
    /// Physical address of the target address space's root PML4 table.
    root_phys: PAddr,
    /// CPUs that were active (or racing entry) and therefore not marked dirty.
    cpu_mask: cpu_mask_t,
}

/// Resolved per-CPU hardware invalidation action executed inside `mp::sync_exec`.
///
/// Flat variants avoid nested scope switches, keep `CR3.read()` off full-flush paths, and pack
/// within 48 bytes without niche bit-slicing so `tlb_invalidate_impl` stays within a 48-byte
/// SafeStack frame.
#[derive(Clone, Copy)]
enum ShootdownAction<'a> {
    /// Full kernel shootdown across all PCIDs including globals (`INVPCID` mode 2 / `CR4.PGE`).
    KernelFullGlobal,
    /// Kernel leaf-only shootdown (`INVLPG` per address).
    KernelAddrs(&'a [VAddr]),
    /// Full non-global shootdown across all PCIDs (`INVPCID` mode 3 / `CR3` reload).
    AllNonGlobal,
    /// Full user/restricted shootdown with PCID + INVPCID enabled (`unified_mask == 0` if none).
    UserPcidFull {
        primary_mask: cpu_mask_t,
        unified_mask: cpu_mask_t,
        primary_pcid: u16,
        unified_pcid: u16,
    },
    /// Per-address user/restricted shootdown with PCID + INVPCID enabled (`unified_mask == 0` if
    /// none).
    UserPcidAddrs {
        primary_root: PAddr,
        unified_root: PAddr,
        addrs: &'a [VAddr],
        primary_mask: cpu_mask_t,
        unified_mask: cpu_mask_t,
        primary_pcid: u16,
        unified_pcid: u16,
    },
    /// Full user/restricted shootdown with PCID disabled (`unified_phys == PAddr(0)` if none).
    UserNoPcidFull { root_phys: PAddr, unified_phys: PAddr },
    /// Per-address user/restricted shootdown with PCID disabled (`unified_phys == PAddr(0)` if
    /// none).
    UserNoPcidAddrs { root_phys: PAddr, unified_phys: PAddr, addrs: &'a [VAddr] },
}

zr::static_assert!(size_of::<ShootdownAction<'_>>() <= 48);

/// Initiator-computed cross-CPU TLB shootdown plan.
#[derive(Clone, Copy)]
struct ShootdownPlan<'a> {
    target: MpIpiTarget,
    mask: cpu_mask_t,
    action: ShootdownAction<'a>,
}

/// Invalidates `addrs` for a single PCID target on the current CPU, choosing a tight `invlpg` loop
/// when `root_phys` matches `current_root_ptable` and a tight `invpcid_va_pcid` loop otherwise.
///
/// # Safety
///
/// The caller must ensure CPL is 0, `INVPCID` is supported, `CR4.PCIDE == 1`, `pcid < 4096`, and
/// every queued virtual address in `addrs` is canonical.
#[inline]
unsafe fn flush_pcid_addrs(
    root_phys: PAddr,
    pcid: u16,
    current_root_ptable: PAddr,
    addrs: &[VAddr],
) {
    if root_phys == current_root_ptable {
        for &addr in addrs {
            // SAFETY: Caller guarantees CPL 0.
            unsafe { invlpg(addr.0) };
        }
    } else {
        for &addr in addrs {
            // SAFETY: Caller guarantees CPL 0, `INVPCID` support, `CR4.PCIDE == 1`, `pcid < 4096`,
            // and canonical `addr`.
            unsafe { invpcid_va_pcid(addr.0, pcid) };
        }
    }
}
/// Computes the active CPU mask for a user or unified aspace under PCID and marks all other CPUs
/// dirty using the double-read `SeqCst` protocol so inactive CPUs flush on their next switch in.
///
/// # Safety-usable invariant
///
/// On return:
///
/// - `returned.pcid == aspace.pcid()` and `returned.root_phys == root_phys`.
/// - Every CPU bit absent from `returned.cpu_mask` was marked dirty in `aspace.pcid_dirty_cpus`
///   with `Ordering::SeqCst` before the second `aspace.active_cpus()` load, so skipping
///   `mp::sync_exec` for CPUs outside `returned.cpu_mask` cannot leave stale translations on
///   inactive CPUs.
fn prepare_pcid_target(aspace: &X86ArchVmAspace, root_phys: PAddr) -> PcidTarget {
    let pcid = aspace.pcid();
    // Only the kernel aspace uses PCID 0, and `MmuPolicy::Kernel` always broadcasts to all CPUs.
    debug_assert!(pcid != MMU_X86_UNUSED_PCID && pcid < 4096);

    // Mark all CPUs not currently active as dirty so they flush this PCID on their next context
    // switch into `aspace`.
    let initial = aspace.active_cpus();
    aspace.mark_pcid_dirty_cpus(!initial);

    // Re-read `active_cpus` to catch any CPU that became active after reading `initial` and before
    // `mark_pcid_dirty_cpus` became visible. We may both IPI a racing CPU and leave its dirty bit
    // set, which is harmless and rare. Any CPU that entered and exited in this window still has its
    // dirty bit set and will flush on next entry.
    let cpu_mask = initial | aspace.active_cpus();
    PcidTarget { pcid, root_phys, cpu_mask }
}

impl ShootdownAction<'_> {
    /// Executes this invalidation action on the current CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - The current privilege level is CPL 0, interrupts are disabled (`ints_disabled()`),
    ///   `%gs.base` is initialized, `feature::early_init_percpu` has completed, and `CR4.PGE == 1`.
    /// - If `self` is `Self::UserPcidFull` or `Self::UserPcidAddrs`, `INVPCID` is supported,
    ///   `CR4.PCIDE == 1`, `primary_pcid < 4096`, and whenever `unified_mask != 0`,
    ///   `unified_pcid < 4096`.
    /// - Every queued virtual address is canonical.
    #[inline]
    unsafe fn execute_local(&self) {
        debug_assert!(crate::arch_rs::ints_disabled());
        TLB_INVALIDATIONS_RECEIVED.add(1);

        match *self {
            Self::KernelFullGlobal => {
                TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.add(1);
                // SAFETY: Caller guarantees CPL 0, interrupts disabled, `early_init_percpu`
                // completed, and `CR4.PGE == 1`.
                unsafe { tlb_global_invalidate() };
            }
            Self::KernelAddrs(addrs) => {
                for &addr in addrs {
                    // SAFETY: Caller guarantees CPL 0.
                    unsafe { invlpg(addr.0) };
                }
            }
            Self::AllNonGlobal => {
                TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED.add(1);
                // SAFETY: Caller guarantees CPL 0, interrupts disabled, and `early_init_percpu`
                // completed.
                unsafe { tlb_nonglobal_invalidate(MMU_X86_UNUSED_PCID) };
            }
            Self::UserPcidFull { primary_mask, unified_mask, primary_pcid, unified_pcid } => {
                let curr_cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());
                TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED.add(1);
                if (curr_cpu_bit & primary_mask) != 0 {
                    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, `CR4.PCIDE == 1`, and
                    // `primary_pcid < 4096`.
                    unsafe { invpcid_pcid_all(primary_pcid) };
                }
                if (curr_cpu_bit & unified_mask) != 0 {
                    // SAFETY: `unified_mask != 0`, so caller guarantees CPL 0, `INVPCID` support,
                    // `CR4.PCIDE == 1`, and `unified_pcid < 4096`.
                    unsafe { invpcid_pcid_all(unified_pcid) };
                }
            }
            Self::UserPcidAddrs {
                primary_root,
                unified_root,
                addrs,
                primary_mask,
                unified_mask,
                primary_pcid,
                unified_pcid,
            } => {
                let current_root_ptable = PAddr(CR3.read().base() as usize);
                let curr_cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());
                if (curr_cpu_bit & primary_mask) != 0 {
                    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, `CR4.PCIDE == 1`,
                    // `primary_pcid < 4096`, and canonical virtual addresses.
                    unsafe {
                        flush_pcid_addrs(primary_root, primary_pcid, current_root_ptable, addrs);
                    }
                }
                if (curr_cpu_bit & unified_mask) != 0 {
                    // SAFETY: `unified_mask != 0`, so caller guarantees CPL 0, `INVPCID` support,
                    // `CR4.PCIDE == 1`, `unified_pcid < 4096`, and canonical virtual addresses.
                    unsafe {
                        flush_pcid_addrs(unified_root, unified_pcid, current_root_ptable, addrs);
                    }
                }
            }
            Self::UserNoPcidFull { root_phys, unified_phys } => {
                let current_root_ptable = PAddr(CR3.read().base() as usize);
                if root_phys != current_root_ptable && unified_phys != current_root_ptable {
                    core::hint::cold_path();
                    TLB_INVALIDATIONS_RECEIVED_INVALID.add(1);
                    return;
                }
                TLB_INVALIDATIONS_FULL_NONGLOBAL_RECEIVED.add(1);
                // SAFETY: Caller guarantees CPL 0, interrupts disabled, and `early_init_percpu`
                // completed.
                unsafe { tlb_nonglobal_invalidate(MMU_X86_UNUSED_PCID) };
            }
            Self::UserNoPcidAddrs { root_phys, unified_phys, addrs } => {
                let current_root_ptable = PAddr(CR3.read().base() as usize);
                if root_phys != current_root_ptable && unified_phys != current_root_ptable {
                    core::hint::cold_path();
                    TLB_INVALIDATIONS_RECEIVED_INVALID.add(1);
                    return;
                }
                for &addr in addrs {
                    // SAFETY: Caller guarantees CPL 0.
                    unsafe { invlpg(addr.0) };
                }
            }
        }
    }
}

/// Policy for standard x86-64 CPU page tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MmuPolicy {
    /// Kernel address space: terminal mappings have the Global (`G`) bit set and upper-half PML4
    /// entries are aliased into every user address space.
    Kernel,
    /// User address space (independent, shared, restricted, or unified): non-global mappings.
    User,
}

impl MmuPolicy {
    #[inline]
    fn from_use_global(use_global_mappings: bool) -> Self {
        if use_global_mappings { Self::Kernel } else { Self::User }
    }

    /// Computes the cross-CPU shootdown plan for `pending`, updating lazy `pcid_dirty_cpus` masks
    /// for inactive CPUs when PCID is enabled. Returns `None` if no CPUs need an IPI.
    ///
    /// # Safety
    ///
    /// Caller must hold `pt.lock`, guarantee `pt` is initialized with `pt.ctx()` pointing to a
    /// live `X86ArchVmAspace` (and, if `pt.is_restricted()`, any associated unified page table's
    /// `ctx()` pointing to a live `X86ArchVmAspace` kept alive while `pt.lock` is held), and pass
    /// a `pending` created by `self.new_tlb_tracker(pt)` after `pt`'s initialization.
    ///
    /// # Safety-usable invariant
    ///
    /// When returning `Some(plan)`:
    ///
    /// - `plan.target` is either `MpIpiTarget::All` or `MpIpiTarget::Mask` (never
    ///   `MpIpiTarget::AllButLocal`).
    /// - If `plan.action` is `ShootdownAction::UserPcidFull` or `ShootdownAction::UserPcidAddrs`,
    ///   `feature::x86_feature_pcid_enabled()` is true, `primary_pcid` was read from `pt.ctx()`,
    ///   and whenever `unified_mask != 0`, `unified_pcid` was read from its unified aspace.
    /// - Any address slice inside `plan.action` comes directly from `PendingBatch::Addrs` returned
    ///   by `pending.pending()`.
    #[inline(always)]
    unsafe fn plan_shootdown<'a>(
        &self,
        pt: &X86PageTable<Self>,
        pending: &'a MmuTlbTracker,
    ) -> Option<ShootdownPlan<'a>> {
        let addrs = match pending.pending() {
            PendingBatch::Empty => {
                core::hint::cold_path();
                return None;
            }
            PendingBatch::Full => None,
            PendingBatch::Addrs(addrs) => Some(addrs),
        };

        match pending.kind() {
            MmuTrackerKind::Kernel => {
                debug_assert!(*self == Self::Kernel);
                let action = match addrs {
                    None => ShootdownAction::KernelFullGlobal,
                    Some(addrs) => ShootdownAction::KernelAddrs(addrs),
                };
                Some(ShootdownPlan { target: MpIpiTarget::All, mask: 0, action })
            }
            MmuTrackerKind::Shared => {
                debug_assert!(*self == Self::User && pt.is_shared());
                debug_assert!(addrs.is_none());
                // We must broadcast to all CPUs for shared aspaces because `active_cpus` does not
                // reflect CPUs running unified aspaces that alias these shared mappings.
                // TODO(https://fxbug.dev/319324081): Replace this global broadcast for shared
                // aspaces with a more targeted one once shared aspaces track the CPUs they run on.
                Some(ShootdownPlan {
                    target: MpIpiTarget::All,
                    mask: 0,
                    action: ShootdownAction::AllNonGlobal,
                })
            }
            MmuTrackerKind::User => {
                debug_assert!(*self == Self::User && !pt.is_shared());

                // SAFETY: Caller guarantees `pt` is initialized with `pt.ctx()` pointing to a live
                // `X86ArchVmAspace` for the duration of this call.
                let aspace = unsafe { &*pt.ctx() };
                let root_phys = pt.phys();
                let unified = if pt.is_restricted()
                    // SAFETY: `pt.is_restricted()` holds and caller guarantees `pt.lock` is held.
                    && let Some(unified_pt) = unsafe { pt.unified_pt_locked() }
                {
                    // SAFETY: Caller guarantees `unified_pt` and its `ctx()` remain live while
                    // `pt.lock` is held.
                    Some((unsafe { &*unified_pt.ctx() }, unified_pt.phys()))
                } else {
                    None
                };

                if feature::x86_feature_pcid_enabled() {
                    let primary = prepare_pcid_target(aspace, root_phys);
                    let unified =
                        unified.map(|(u_aspace, u_phys)| prepare_pcid_target(u_aspace, u_phys));
                    let (unified_root, unified_mask, unified_pcid) = match unified {
                        Some(u) => (u.root_phys, u.cpu_mask, u.pcid),
                        None => (PAddr(0), 0, MMU_X86_UNUSED_PCID),
                    };
                    let mask = primary.cpu_mask | unified_mask;
                    if mask == 0 {
                        return None;
                    }
                    let action = match addrs {
                        None => ShootdownAction::UserPcidFull {
                            primary_mask: primary.cpu_mask,
                            unified_mask,
                            primary_pcid: primary.pcid,
                            unified_pcid,
                        },
                        Some(addrs) => ShootdownAction::UserPcidAddrs {
                            primary_root: primary.root_phys,
                            unified_root,
                            addrs,
                            primary_mask: primary.cpu_mask,
                            unified_mask,
                            primary_pcid: primary.pcid,
                            unified_pcid,
                        },
                    };
                    Some(ShootdownPlan { target: MpIpiTarget::Mask, mask, action })
                } else {
                    // Order preceding `Relaxed`/`Release` PTE stores before loading
                    // `active_cpus()` (`mov` on x86-64) so a CPU concurrently entering this aspace
                    // via `context_switch` (`active_cpus.fetch_or(SeqCst)` followed by
                    // `CR3.write`) either observes the updated PTEs or is seen in `mask` and
                    // receives an IPI.
                    fence(Ordering::SeqCst);
                    let mask = aspace.active_cpus()
                        | unified.map_or(0, |(u_aspace, _)| u_aspace.active_cpus());
                    if mask == 0 {
                        return None;
                    }
                    // Physical address 0 is never a valid root PML4 table, so `PAddr(0)` serves as
                    // a branchless sentinel when there is no associated unified aspace.
                    let unified_phys = unified.map_or(PAddr(0), |(_, u_phys)| u_phys);
                    let action = match addrs {
                        None => ShootdownAction::UserNoPcidFull { root_phys, unified_phys },
                        Some(addrs) => {
                            ShootdownAction::UserNoPcidAddrs { root_phys, unified_phys, addrs }
                        }
                    };
                    Some(ShootdownPlan { target: MpIpiTarget::Mask, mask, action })
                }
            }
        }
    }

    /// Out-of-line implementation of [`PageTablePolicy::tlb_invalidate`] omitting the lock token
    /// reference so callers can dead-argument-eliminate `token`.
    ///
    /// # Safety
    ///
    /// Caller must hold `pt.lock` and uphold all preconditions of
    /// [`PageTablePolicy::tlb_invalidate`].
    #[inline(never)]
    unsafe fn tlb_invalidate_impl(&self, pt: &X86PageTable<Self>, pending: &MmuTlbTracker) {
        debug_assert!(pending.is_pending());

        TLB_INVALIDATIONS_SENT.add(1);

        // SAFETY: Caller holds `pt.lock`, guarantees `pt` is initialized with a live `ctx()` (and
        // live `unified_pt.ctx()` when restricted), and guarantees `pending` came from
        // `self.new_tlb_tracker(pt)` after `pt`'s initialization.
        let Some(plan) = (unsafe { self.plan_shootdown(pt, pending) }) else {
            return;
        };

        let action = plan.action;
        let task = move || {
            // SAFETY: `mp::sync_exec` runs this callback at CPL 0 with interrupts disabled and
            // `%gs.base` initialized; caller guarantees `early_init_percpu` completed,
            // `CR4.PGE == 1`, valid PCIDs (`< 4096`) with `CR4.PCIDE == 1` + `INVPCID` when
            // `x86_feature_pcid_enabled()` is true, and that every address recorded in `pending`
            // is canonical; `plan_shootdown`'s safety-usable invariant guarantees `UserPcid*` is
            // only returned when `x86_feature_pcid_enabled()` holds with PCIDs from
            // `pt`/`unified_pt` (by `prepare_pcid_target`'s safety-usable invariant) and that any
            // address slice in `action` comes from `pending.pending()`; and
            // `MmuTlbTracker::pending`'s safety-usable invariant guarantees every address in that
            // slice was previously passed to `TlbTracker::record` on `pending` (and is therefore
            // canonical by caller precondition).
            unsafe { action.execute_local() };
        };
        // SAFETY: `plan_shootdown`'s safety-usable invariant guarantees `plan.target` is
        // `MpIpiTarget::All` or `MpIpiTarget::Mask` (never `AllButLocal`), which do not require
        // interrupts to be disabled.
        unsafe { mp::sync_exec(plan.target, plan.mask, task) };
    }
}

// Compile-time verification that x86-64 intermediate, terminal, and PAT flag masks are disjoint
// from physical frame masks at each page table level, and that `split_x86_large_flags` clears
// `PS` and `LARGE_PAT` without touching 4 KiB frame bits.
zr::static_assert!(((X86_MMU_PG_RW | X86_MMU_PG_U) & (X86_MMU_PG_PS | X86_PG_FRAME)) == 0);
zr::static_assert!(
    ((X86_MMU_PG_RW | X86_MMU_PG_U | X86_MMU_PG_G | X86_MMU_PG_NX | X86_MMU_PTE_PAT_MASK)
        & X86_PG_FRAME)
        == 0
);
zr::static_assert!(
    ((X86_MMU_PG_RW | X86_MMU_PG_U | X86_MMU_PG_G | X86_MMU_PG_NX | X86_MMU_LARGE_PAT_MASK)
        & X86_LARGE_PAGE_FRAME)
        == 0
);
zr::static_assert!(
    ((X86_MMU_PG_RW | X86_MMU_PG_U | X86_MMU_PG_G | X86_MMU_PG_NX | X86_MMU_LARGE_PAT_MASK)
        & X86_HUGE_PAGE_FRAME)
        == 0
);
zr::static_assert!((X86_MMU_PTE_PAT_WRITEBACK & !X86_MMU_PTE_PAT_MASK) == 0);
zr::static_assert!((X86_MMU_PTE_PAT_UNCACHABLE & !X86_MMU_PTE_PAT_MASK) == 0);
zr::static_assert!((X86_MMU_PTE_PAT_WRITE_COMBINING & !X86_MMU_PTE_PAT_MASK) == 0);
zr::static_assert!((X86_MMU_LARGE_PAT_WRITEBACK & !X86_MMU_LARGE_PAT_MASK) == 0);
zr::static_assert!((X86_MMU_LARGE_PAT_UNCACHABLE & !X86_MMU_LARGE_PAT_MASK) == 0);
zr::static_assert!((X86_MMU_LARGE_PAT_WRITE_COMBINING & !X86_MMU_LARGE_PAT_MASK) == 0);
zr::static_assert!(X86_MMU_PG_PS == X86_MMU_PG_PTE_PAT);
zr::static_assert!((X86_MMU_PG_PTE_PAT & X86_PG_FRAME) == 0);
zr::static_assert!((X86_LARGE_FLAGS_MASK & !X86_MMU_PG_LARGE_PAT & X86_PG_FRAME) == 0);
zr::static_assert!((X86_LARGE_FLAGS_MASK & X86_LARGE_PAGE_FRAME) == 0);

/// Encodes `ARCH_MMU_FLAG_CACHE_*` flags into x86-64 PAT PTE bits for `level`
/// (shared by [`MmuPolicy`] and [`NptPolicy`]).
///
/// # Safety-usable invariant
///
/// For `PageTableLevel::PtL`, every bit set in the returned value lies within
/// `X86_MMU_PTE_PAT_MASK` (disjoint from `X86_PG_FRAME`). For larger levels (`PdL`/`PdpL`), every
/// bit set lies within `X86_MMU_LARGE_PAT_MASK` (disjoint from `X86_LARGE_PAGE_FRAME` and
/// `X86_HUGE_PAGE_FRAME`).
#[inline]
fn pat_flags_from_mmu_flags(level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
    if level != PageTableLevel::PtL {
        match flags & ARCH_MMU_FLAG_CACHE_MASK {
            ARCH_MMU_FLAG_CACHED => X86_MMU_LARGE_PAT_WRITEBACK,
            ARCH_MMU_FLAG_UNCACHED_DEVICE | ARCH_MMU_FLAG_UNCACHED => X86_MMU_LARGE_PAT_UNCACHABLE,
            ARCH_MMU_FLAG_WRITE_COMBINING => X86_MMU_LARGE_PAT_WRITE_COMBINING,
            _ => panic_unexpected_flags(PtFlags::from(flags)),
        }
    } else {
        match flags & ARCH_MMU_FLAG_CACHE_MASK {
            ARCH_MMU_FLAG_CACHED => X86_MMU_PTE_PAT_WRITEBACK,
            ARCH_MMU_FLAG_UNCACHED_DEVICE | ARCH_MMU_FLAG_UNCACHED => X86_MMU_PTE_PAT_UNCACHABLE,
            ARCH_MMU_FLAG_WRITE_COMBINING => X86_MMU_PTE_PAT_WRITE_COMBINING,
            _ => panic_unexpected_flags(PtFlags::from(flags)),
        }
    }
}

/// Decodes x86-64 PAT bits in `flags` for `level` into `ARCH_MMU_FLAG_*` cache flags
/// (shared by [`MmuPolicy`] and [`NptPolicy`]).
#[inline]
fn mmu_cache_flags_from_pat(level: PageTableLevel, flags: PtFlags) -> ArchMmuFlags {
    if level != PageTableLevel::PtL {
        match flags & X86_MMU_LARGE_PAT_MASK {
            X86_MMU_LARGE_PAT_WRITEBACK => ARCH_MMU_FLAG_CACHED,
            X86_MMU_LARGE_PAT_UNCACHABLE => ARCH_MMU_FLAG_UNCACHED,
            X86_MMU_LARGE_PAT_WRITE_COMBINING => ARCH_MMU_FLAG_WRITE_COMBINING,
            _ => panic_unexpected_flags(flags),
        }
    } else {
        match flags & X86_MMU_PTE_PAT_MASK {
            X86_MMU_PTE_PAT_WRITEBACK => ARCH_MMU_FLAG_CACHED,
            X86_MMU_PTE_PAT_UNCACHABLE => ARCH_MMU_FLAG_UNCACHED,
            X86_MMU_PTE_PAT_WRITE_COMBINING => ARCH_MMU_FLAG_WRITE_COMBINING,
            _ => panic_unexpected_flags(flags),
        }
    }
}

/// Relocates x86-64 large-page flags when splitting a `PdL` (2 MiB) or `PdpL` (1 GiB) entry
/// (shared by [`MmuPolicy`] and [`NptPolicy`]).
///
/// # Safety-usable invariant
///
/// For `PageTableLevel::PdL`, the returned value `out` satisfies
/// `(out & !((flags & !(X86_MMU_PG_PS | X86_MMU_PG_LARGE_PAT)) | X86_MMU_PG_PTE_PAT)) == 0`
/// (i.e. `out` is a bitmask subset of `(flags & !(PS | LARGE_PAT)) | PTE_PAT`: `LARGE_PAT` bit 12
/// in `X86_PG_FRAME` is cleared and bit 7 `PS == PTE_PAT` is at most set). For
/// `PageTableLevel::PdpL`, `out == flags`.
#[inline]
fn split_x86_large_flags(level: PageTableLevel, mut flags: PtFlags) -> PtFlags {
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

// SAFETY:
// - `intermediate_flags()` returns `X86_MMU_PG_RW | X86_MMU_PG_U`, statically asserted disjoint
//   from `X86_MMU_PG_PS | X86_PG_FRAME`.
// - `terminal_flags()` sets only statically verified non-frame permission/global/NX bits plus
//   `pat_flags_from_mmu_flags()` (whose safety-usable invariant guarantees non-overlap with
//   level frame masks), and `split_flags()` delegates to `split_x86_large_flags()` (whose
//   safety-usable invariant restricts outputs to `(flags & !(PS | LARGE_PAT)) | PTE_PAT` at `PdL`
//   and `flags` at `PdpL`; since `X86PageTable` masks caller inputs with `X86_LARGE_FLAGS_MASK`
//   and static assertions guarantee `(X86_LARGE_FLAGS_MASK & !X86_MMU_PG_LARGE_PAT & X86_PG_FRAME)
//   == 0`, `(X86_LARGE_FLAGS_MASK & X86_LARGE_PAGE_FRAME) == 0`, and
//   `(X86_MMU_PG_PTE_PAT & X86_PG_FRAME) == 0`, no child physical frame bits can be corrupted).
// - `ACCESSED_DIRTY_FLAGS` contains only the regular x86 MMU accessed/dirty bits (bits 5..=6).
// - `new_tlb_tracker()` configures `MmuTlbTracker` for `self` and `pt.is_shared()`, and
//   `MmuTlbTracker` keeps `is_pending() == true` after any `record()` or `set_full_shootdown()`
//   until `clear()`, preserving every recorded address or promoting to `PendingBatch::Full`.
// - `tlb_invalidate()` marks inactive CPUs' PCIDs dirty (via `prepare_pcid_target`'s safety-usable
//   invariant) and calls `mp::sync_exec` whenever any target CPU is active (or broadcasting for
//   kernel/shared aspaces), synchronously invalidating all queued entries (or performing a full
//   shootdown, including cross-PCID global shootdowns whenever a non-terminal kernel
//   paging-structure entry is modified or unlinked) on all affected CPUs before returning.
unsafe impl PageTablePolicy for MmuPolicy {
    type Context = X86ArchVmAspace;
    type TlbTracker = MmuTlbTracker;
    const ACCESSED_DIRTY_FLAGS: PtFlags = X86_MMU_PG_A | X86_MMU_PG_D;

    #[inline]
    fn new_tlb_tracker(&self, pt: &X86PageTable<Self>) -> Self::TlbTracker {
        let kind = match self {
            Self::Kernel => MmuTrackerKind::Kernel,
            Self::User if pt.is_shared() => MmuTrackerKind::Shared,
            Self::User => MmuTrackerKind::User,
        };
        MmuTlbTracker::new(kind)
    }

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
        if *self == Self::Kernel {
            terminal_flags |= X86_MMU_PG_G;
        }
        if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) == 0 {
            terminal_flags |= X86_MMU_PG_NX;
        }

        terminal_flags | pat_flags_from_mmu_flags(level, flags)
    }

    #[inline]
    fn split_flags(&self, level: PageTableLevel, flags: PtFlags) -> PtFlags {
        split_x86_large_flags(level, flags)
    }

    /// # Safety
    ///
    /// Caller must uphold the preconditions of [`PageTablePolicy::tlb_invalidate`].
    #[inline]
    unsafe fn tlb_invalidate(
        &self,
        pt: &X86PageTable<Self>,
        _token: &LockToken<'_, X86PageTableLockClass<Self>>,
        pending: &Self::TlbTracker,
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

        mmu_flags | mmu_cache_flags_from_pat(level, flags)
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

/// Returns whether `vaddr` is a page-aligned unsigned 48-bit guest physical address in
/// `[0, 1 << MMU_GUEST_SIZE_SHIFT)` (shared by both EPT and NPT guest policies, where bit 47 is
/// the top PML4 index bit without canonical sign-extension).
#[inline]
const fn guest_check_vaddr(vaddr: VAddr) -> bool {
    // Both `EptPolicy::top_level()` and `NptPolicy::top_level()` are 4-level (`Pml4L`, 48-bit).
    zr::static_assert!(super::MMU_GUEST_SIZE_SHIFT == 48);
    page::is_page_rounded(vaddr.0) && vaddr.0 < (1usize << super::MMU_GUEST_SIZE_SHIFT)
}

/// Policy-owned TLB invalidation tracker shared by guest page table policies ([`EptPolicy`] and
/// [`NptPolicy`]).
///
/// Both Intel VT-x `INVEPT` and AMD SVM ASID/NPT shootdowns invalidate the entire guest paging
/// context rather than individual guest physical addresses, so guest policies only need a single
/// dirty flag.
#[derive(Default)]
struct GuestTlbTracker {
    dirty: bool,
}

zr::static_assert!(size_of::<GuestTlbTracker>() == 1);

impl TlbTracker for GuestTlbTracker {
    #[inline]
    fn record(&mut self, _vaddr: VAddr, _level: PageTableLevel, _kind: PteKind) {
        self.dirty = true;
    }

    #[inline]
    fn set_full_shootdown(&mut self) {
        self.dirty = true;
    }

    #[inline]
    fn is_pending(&self) -> bool {
        self.dirty
    }

    #[inline]
    fn clear(&mut self) {
        self.dirty = false;
    }
}

/// Policy for Intel's Extended Page Tables (EPT), for use in virtualization.
struct EptPolicy;

impl EptPolicy {
    /// Out-of-line implementation of [`PageTablePolicy::tlb_invalidate`] omitting the lock token
    /// and pending tracker references so callers can dead-argument-eliminate them.
    #[inline(never)]
    fn tlb_invalidate_impl(&self, pt: &X86PageTable<Self>) {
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
// - `ACCESSED_DIRTY_FLAGS` contains only the EPT accessed/dirty bits (bits 8..=9), disjoint from
//   the EPT memory-type field (bits 3..=5).
// - `GuestTlbTracker` sets `dirty = true` on every `record()`/`set_full_shootdown()` until
//   `clear()`, and `tlb_invalidate()` calls `broadcast_invept`, which synchronously invalidates
//   the EPT context across all CPUs whenever any guest exists (`NUM_GUESTS != 0`). When
//   `NUM_GUESTS == 0`, VMX is disabled on all CPUs so no EPT translations are active, and
//   re-enabling VMX performs a global context invalidation before any guest runs.
unsafe impl PageTablePolicy for EptPolicy {
    type Context = ();
    type TlbTracker = GuestTlbTracker;
    const SUPPORTS_UNIFIED: bool = false;
    const ACCESSED_DIRTY_FLAGS: PtFlags = X86_EPT_A | X86_EPT_D;

    #[inline]
    fn new_tlb_tracker(&self, _pt: &X86PageTable<Self>) -> Self::TlbTracker {
        GuestTlbTracker::default()
    }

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
        guest_check_vaddr(vaddr)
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
        pending: &Self::TlbTracker,
    ) {
        debug_assert!(pending.is_pending());
        self.tlb_invalidate_impl(pt);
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

/// Policy for AMD's Nested Page Tables (NPT), for use in SVM virtualization.
struct NptPolicy;

impl NptPolicy {
    /// Out-of-line implementation of [`PageTablePolicy::tlb_invalidate`] taking no arguments so
    /// callers need not pass unused registers.
    #[inline(never)]
    fn tlb_invalidate_impl() {
        NPT_TLB_INVALIDATIONS.add(1);

        // AMD SVM has no host-mode INVEPT equivalent; guest NPT translations are tagged by ASID
        // and flushed on VMRUN. Broadcast an IPI to all CPUs when any SVM guest exists to force
        // running VCPUs out of VMRUN and invalidate every CPU's per-CPU ASID generation.
        //
        // Like `EptPolicy`, this targets all online CPUs because we do not know which CPUs hold
        // active or ASID-cached translations for this NPT (`active_cpus()` is only updated by
        // `context_switch`, which does not run for guest aspaces, and NPT translations can remain
        // cached under stale ASIDs even while a VCPU is not executing). NPT unmap/protect
        // operations should be rare and off hot paths, so invalidating all CPUs avoids per-NPT
        // active-CPU tracking for now.
        // Future optimization: track which CPUs the VCPUs using this NPT have run on and only IPI
        // that subset (same trade-off as `EptPolicy::tlb_invalidate_impl`).
        broadcast_svm_tlb_shootdown();
    }
}

// SAFETY:
// - `SUPPORTS_UNIFIED` is `false`, and `NptPolicy` page tables are never initialized as
//   `Restricted`, `Shared`, or `Unified`.
// - `intermediate_flags()` returns `X86_MMU_PG_RW | X86_MMU_PG_U`, statically asserted disjoint
//   from `X86_MMU_PG_PS | X86_PG_FRAME`.
// - `terminal_flags()` sets only statically verified non-frame bits (`X86_MMU_PG_U`,
//   `X86_MMU_PG_RW`, `X86_MMU_PG_NX`; `X86_MMU_PG_G` is intentionally left clear) plus
//   `pat_flags_from_mmu_flags()` (whose safety-usable invariant guarantees non-overlap with
//   level frame masks), and `split_flags()` delegates to `split_x86_large_flags()` (whose
//   safety-usable invariant restricts outputs to `(flags & !(PS | LARGE_PAT)) | PTE_PAT` at `PdL`
//   and `flags` at `PdpL`; since `X86PageTable` masks caller inputs with `X86_LARGE_FLAGS_MASK`
//   and static assertions guarantee `(X86_LARGE_FLAGS_MASK & !X86_MMU_PG_LARGE_PAT & X86_PG_FRAME)
//   == 0`, `(X86_LARGE_FLAGS_MASK & X86_LARGE_PAGE_FRAME) == 0`, and
//   `(X86_MMU_PG_PTE_PAT & X86_PG_FRAME) == 0`, no child physical frame bits can be corrupted).
// - `ACCESSED_DIRTY_FLAGS` contains only the regular x86 MMU accessed/dirty bits (bits 5..=6),
//   disjoint from all permission, PAT, `U/S`, `NX`, and frame bits.
// - `tlb_invalidate()` calls `broadcast_svm_tlb_shootdown()`. Provided SVM guests and VCPUs uphold
//   `broadcast_svm_tlb_shootdown()`'s `# Safety-usable invariant` (`svm/cpu_state.rs`) and
//   `svm_enter_asm`'s `# Safety` preconditions (`svm/state.rs`):
//   - SVM is enabled on all online CPUs via `alloc_svm_state()` with no CPU unplug or
//     hotplug-online until `free_svm_state()`;
//   - every guest VMCB enables `INTERCEPT_MISC1_INTR` and `IntCtl::V_INTR_MASKING` (so
//     `sync_exec(All)` forces running VCPUs out of `VMRUN`);
//   - every `VMRUN` holds interrupts disabled continuously from `assign_asid()` through
//     `clgi`/`vmrun`, clears `VMCB_CLEAN_ASID` / `control.clean` per `clean_all`, calls
//     `note_tlb_flushed()` only after non-`INVALID`/`BUSY` exits, and re-enables host interrupts
//     on `ExitCode::INTR`; and
//   - the guest lifecycle ensures `NUM_GUESTS` transitions `0 -> 1` in `alloc_svm_state()` before
//     any guest can enter `VMRUN` with no concurrent NPT unmap during that transition on the same
//     NPT.
//   Under those conditions, `broadcast_svm_tlb_shootdown()` guarantees upon return that no online
//   CPU is executing a guest using pre-call NPT translations and every future `VMRUN` programs
//   `TlbControl::FLUSH_ASID` (`0x03`) or `TlbControl::FLUSH_ALL` (`0x01`), invalidating both
//   nested TLBs and nested paging-structure caches (AMD APM Vol. 2 Sections 15.16 and 15.25)
//   before executing any guest instruction, while host mode uses ASID 0 without NPT so
//   `DeferredPageFreeList` can safely free queued pages once `ConsistencyManager` drops and
//   `pt.lock` is released. `GuestTlbTracker` keeps `is_pending() == true` after any
//   `record()`/`set_full_shootdown()` until `clear()`.
unsafe impl PageTablePolicy for NptPolicy {
    type Context = ();
    type TlbTracker = GuestTlbTracker;
    const SUPPORTS_UNIFIED: bool = false;
    const ACCESSED_DIRTY_FLAGS: PtFlags = X86_MMU_PG_A | X86_MMU_PG_D;

    #[inline]
    fn new_tlb_tracker(&self, _pt: &X86PageTable<Self>) -> Self::TlbTracker {
        GuestTlbTracker::default()
    }

    #[inline]
    fn top_level(&self) -> PageTableLevel {
        // AMD APM Vol. 2 Section 15.25.3: nested paging always uses the host paging depth (4-level
        // today; 5-level if host `CR4.LA57` is enabled).
        debug_assert!(!CR4.read().la57());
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
        guest_check_vaddr(vaddr)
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
        // AMD APM Vol. 2 Section 15.25.5: all nested page-table walks are treated as user-mode
        // accesses, so `U/S = 1` is mandatory on every intermediate and terminal entry.
        X86_MMU_PG_RW | X86_MMU_PG_U
    }

    fn terminal_flags(&self, level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
        // AMD APM Vol. 2 Section 15.25.5: `U/S = 1` is mandatory on all nested PTEs. `G` is
        // meaningless for per-ASID nested translations and is intentionally left clear.
        let mut terminal_flags: PtFlags = X86_MMU_PG_U;

        if (flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
            terminal_flags |= X86_MMU_PG_RW;
        }
        if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) == 0 {
            terminal_flags |= X86_MMU_PG_NX;
        }

        terminal_flags | pat_flags_from_mmu_flags(level, flags)
    }

    #[inline]
    fn split_flags(&self, level: PageTableLevel, flags: PtFlags) -> PtFlags {
        split_x86_large_flags(level, flags)
    }

    /// # Safety
    ///
    /// Caller must uphold the preconditions of [`PageTablePolicy::tlb_invalidate`].
    #[inline]
    unsafe fn tlb_invalidate(
        &self,
        _pt: &X86PageTable<Self>,
        _token: &LockToken<'_, X86PageTableLockClass<Self>>,
        pending: &Self::TlbTracker,
    ) {
        debug_assert!(pending.is_pending());
        Self::tlb_invalidate_impl();
    }

    #[inline]
    fn pt_flags_to_mmu_flags(&self, flags: PtFlags, level: PageTableLevel) -> ArchMmuFlags {
        // Omit `ARCH_MMU_FLAG_PERM_USER` even though `X86_MMU_PG_U` is unconditionally set in
        // hardware NPT entries so `ArchVmAspace::query()` round-trips mapped flags cleanly.
        let mut mmu_flags: ArchMmuFlags = ARCH_MMU_FLAG_PERM_READ;

        if (flags & X86_MMU_PG_RW) != 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE;
        }
        if (flags & X86_MMU_PG_NX) == 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
        }

        mmu_flags | mmu_cache_flags_from_pat(level, flags)
    }
}

/// Computes the guest [`PageTableKind`] (`Ept` or `Npt`) from cached CPU feature flags.
///
/// Prefer Intel VMX/EPT whenever `vmx` is true so page-table formatting matches the VMX backend on
/// CPUs advertising both `VMX` and `SVM`. Require both `svm` and `svm_np` (Nested Paging) so CPUs
/// exposing base SVM without nested paging fall back to `Ept`.
#[inline]
const fn guest_page_table_kind(vmx: bool, svm: bool, svm_np: bool) -> PageTableKind {
    if !vmx && svm && svm_np { PageTableKind::Npt } else { PageTableKind::Ept }
}

/// Returns the guest [`PageTableKind`] (`Npt` or `Ept`) used on this CPU.
///
/// Short-circuits `X86_FEATURE_SVM` behind `!X86_FEATURE_VMX` and `X86_FEATURE_SVM_NP` behind
/// `X86_FEATURE_SVM` because CPUID leaf `0x8000_000A` is reserved when `X86_FEATURE_SVM == 0`
/// (see `feature.rs`). When enabling AMD SVM, the hypervisor backend **must** reject guest
/// creation if mandatory SVM features are absent while VMX is also unsupported, so `VMCB.n_cr3` /
/// VMCS `EPTP` always match [`X86ArchVmAspace`].
#[inline]
fn host_guest_page_table_kind() -> PageTableKind {
    let vmx = feature::x86_feature_test(X86_FEATURE_VMX);
    let svm = !vmx && feature::x86_feature_test(X86_FEATURE_SVM);
    let svm_np = svm && feature::x86_feature_test(X86_FEATURE_SVM_NP);
    guest_page_table_kind(vmx, svm, svm_np)
}

/// Returns whether guest address spaces use AMD NPT rather than Intel EPT on this CPU.
///
/// When enabling AMD SVM, the hypervisor backend **must** dispatch on this predicate (or assert
/// `PageTableKind::Npt`) and reject guest creation if mandatory SVM features are absent while VMX
/// is also unsupported, so `VMCB.n_cr3` / VMCS `EPTP` always match [`X86ArchVmAspace`].
#[inline]
pub(super) fn guest_uses_npt() -> bool {
    host_guest_page_table_kind() == PageTableKind::Npt
}

/// Active translation table flavor stored inside [`PageTableStorage`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageTableKind {
    Mmu = 0,
    Ept = 1,
    Npt = 2,
}

/// Embedded storage holding an MMU, Intel EPT, or AMD NPT page table in place.
union PageTableStorage {
    mmu: ManuallyDrop<X86PageTable<MmuPolicy>>,
    ept: ManuallyDrop<X86PageTable<EptPolicy>>,
    npt: ManuallyDrop<X86PageTable<NptPolicy>>,
}

/// Borrowed typed view into a [`PageTable`]'s active MMU, EPT, or NPT variant.
enum PageTableRef<'a> {
    Mmu(&'a X86PageTable<MmuPolicy>),
    Ept(&'a X86PageTable<EptPolicy>),
    Npt(&'a X86PageTable<NptPolicy>),
}

/// Dispatches an operation on [`PageTable`]'s active variant via [`PageTable::as_ref`], keeping
/// the rare guest (`Ept`/`Npt`) arms marked cold so LLVM keeps `Mmu` on the fall-through path.
macro_rules! dispatch_pt {
    ($pt:expr, |$binding:ident| $body:expr) => {{
        match $pt.as_ref() {
            PageTableRef::Mmu($binding) => $body,
            PageTableRef::Ept($binding) => {
                core::hint::cold_path();
                $body
            }
            PageTableRef::Npt($binding) => {
                core::hint::cold_path();
                $body
            }
        }
    }};
}

/// Tagged, pinned in-place container for an MMU, EPT, or NPT [`X86PageTable`].
#[pin_data(PinnedDrop)]
struct PageTable {
    // Safety invariant: `storage.<variant>` is initialized iff `kind == PageTableKind::<Variant>`
    // (`mmu` for `Mmu`, `ept` for `Ept`, `npt` for `Npt`), and remains live and pinned in place
    // from `PageTable::init` until dropped once in `PinnedDrop::drop`.
    #[pin]
    storage: PageTableStorage,
    // Safety invariant: Identifies the initialized union variant in `storage` and is never mutated
    // after `PageTable::init` completes until `PinnedDrop::drop`.
    kind: PageTableKind,
    /// Ensures `PageTable` is `!Unpin` independently of `PageTableStorage`'s union fields while
    /// remaining FFI-safe (`PhantomData<PhantomPinned>` inherits `!Unpin` from `PhantomPinned`).
    #[pin]
    _pinned: PhantomData<PhantomPinned>,
}

impl PageTable {
    /// Initializes an MMU, EPT, or NPT [`X86PageTable`] strictly in place based on `kind`.
    ///
    /// # Safety
    ///
    /// `test_paf` must satisfy [`X86PageTable::new_init`]'s PMM page-allocation contract.
    unsafe fn init(
        kind: PageTableKind,
        use_global_mappings: bool,
        test_paf: Option<PageAllocFn>,
    ) -> impl PinInit<Self> {
        // SAFETY: `pin_init_from_closure` guarantees `slot` is valid, properly aligned storage for
        // `Self` that remains pinned until `PinnedDrop::drop` runs, and caller guarantees
        // `test_paf` satisfies `X86PageTable::new_init`'s PMM contract. Because `ManuallyDrop<T>`
        // is `#[repr(transparent)]`, casting `*mut ManuallyDrop<X86PageTable<P>>` to
        // `*mut X86PageTable<P>` yields a valid, aligned pointer to the selected union variant's
        // inner storage. All fields (`kind`, `_pinned`, and the selected union variant) are
        // initialized in place before returning `Ok(())`.
        unsafe {
            pin_init_from_closure(move |slot: *mut Self| {
                (&raw mut (*slot).kind).write(kind);
                (&raw mut (*slot)._pinned).write(PhantomData);
                let storage_ptr = &raw mut (*slot).storage;
                match kind {
                    PageTableKind::Mmu => {
                        let field: *mut X86PageTable<MmuPolicy> =
                            (&raw mut (*storage_ptr).mmu).cast();
                        let Ok(()) = X86PageTable::new_init(
                            MmuPolicy::from_use_global(use_global_mappings),
                            test_paf,
                        )
                        .__pinned_init(field);
                    }
                    PageTableKind::Ept => {
                        core::hint::cold_path();
                        let field: *mut X86PageTable<EptPolicy> =
                            (&raw mut (*storage_ptr).ept).cast();
                        let Ok(()) =
                            X86PageTable::new_init(EptPolicy, test_paf).__pinned_init(field);
                    }
                    PageTableKind::Npt => {
                        core::hint::cold_path();
                        let field: *mut X86PageTable<NptPolicy> =
                            (&raw mut (*storage_ptr).npt).cast();
                        let Ok(()) =
                            X86PageTable::new_init(NptPolicy, test_paf).__pinned_init(field);
                    }
                }
                Ok(())
            })
        }
    }

    /// Returns a borrowed typed view of the active page table variant.
    #[inline]
    fn as_ref(&self) -> PageTableRef<'_> {
        match self.kind {
            // SAFETY: `PageTable`'s safety invariant guarantees `self.kind` matches the
            // initialized union variant.
            PageTableKind::Mmu => PageTableRef::Mmu(unsafe { &self.storage.mmu }),
            PageTableKind::Ept => {
                core::hint::cold_path();
                // SAFETY: `PageTable`'s safety invariant guarantees `self.kind` matches the
                // initialized union variant.
                PageTableRef::Ept(unsafe { &self.storage.ept })
            }
            PageTableKind::Npt => {
                core::hint::cold_path();
                // SAFETY: `PageTable`'s safety invariant guarantees `self.kind` matches the
                // initialized union variant.
                PageTableRef::Npt(unsafe { &self.storage.npt })
            }
        }
    }

    /// Returns a shared reference to the inner MMU page table if this is an MMU page table.
    #[inline]
    fn as_mmu(&self) -> Option<&X86PageTable<MmuPolicy>> {
        match self.as_ref() {
            PageTableRef::Mmu(mmu) => Some(mmu),
            PageTableRef::Ept(_) | PageTableRef::Npt(_) => {
                core::hint::cold_path();
                None
            }
        }
    }

    /// Returns the root physical address of the active page table.
    #[inline]
    fn phys(&self) -> PAddr {
        dispatch_pt!(self, |pt| pt.phys())
    }

    /// Returns whether the active page table has role `Shared`.
    #[inline]
    fn is_shared(&self) -> bool {
        dispatch_pt!(self, |pt| pt.is_shared())
    }

    /// Returns whether the active page table has role `Restricted`.
    #[inline]
    fn is_restricted(&self) -> bool {
        dispatch_pt!(self, |pt| pt.is_restricted())
    }

    /// Returns whether the active page table has role `Unified`.
    #[inline]
    fn is_unified(&self) -> bool {
        dispatch_pt!(self, |pt| pt.is_unified())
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
        dispatch_pt!(self, |pt| unsafe { pt.map_pages(vaddr, phys, mmu_flags, existing_action) })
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
        dispatch_pt!(self, |pt| unsafe { pt.map_pages_contiguous(vaddr, paddr, count, mmu_flags) })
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
        dispatch_pt!(self, |pt| unsafe { pt.unmap_pages(vaddr, count, unmap_options) })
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
        dispatch_pt!(self, |pt| unsafe { pt.protect_pages(vaddr, count, mmu_flags) })
    }

    /// Queries the physical address and/or MMU flags mapped at `vaddr`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::query_vaddr`] preconditions (`!self.is_unified()` and,
    /// when initialized with a non-null root table, `vaddr` within this page table's own
    /// non-aliased range).
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(())`, every `Some` `MaybeUninit` out-parameter (`out_paddr` and/or
    /// `out_flags`) has been initialized with the queried value (so callers may safely call
    /// `MaybeUninit::assume_init`).
    #[inline]
    unsafe fn query_vaddr(
        &self,
        vaddr: VAddr,
        out_paddr: Option<&mut MaybeUninit<PAddr>>,
        out_flags: Option<&mut MaybeUninit<ArchMmuFlags>>,
    ) -> Result<(), Status> {
        // SAFETY: Preconditions forwarded from caller.
        dispatch_pt!(self, |pt| unsafe { pt.query_vaddr(vaddr, out_paddr, out_flags) })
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
        dispatch_pt!(self, |pt| unsafe {
            pt.harvest_accessed(vaddr, count, non_terminal_action, terminal_action)
        })
    }

    /// Destroys the active page table.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`X86PageTable::destroy`] preconditions.
    #[inline]
    unsafe fn destroy(&self, base: VAddr, size: usize) {
        // SAFETY: Preconditions forwarded from caller.
        dispatch_pt!(self, |pt| unsafe { pt.destroy(base, size) })
    }
}

#[pinned_drop]
impl PinnedDrop for PageTable {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: `PageTable`'s safety invariant guarantees `self.kind` identifies the initialized
        // union variant, and `PinnedDrop::drop` runs at most once with exclusive access. Calling
        // `this.storage.get_unchecked_mut()` upholds `Pin`'s invariant because `storage` is never
        // moved or overwritten; the active `!Unpin` `X86PageTable` is dropped strictly in place
        // via `ManuallyDrop::drop` and never accessed again.
        unsafe {
            let this = self.project();
            let storage = this.storage.get_unchecked_mut();
            match *this.kind {
                PageTableKind::Mmu => ManuallyDrop::drop(&mut storage.mmu),
                PageTableKind::Ept => {
                    core::hint::cold_path();
                    ManuallyDrop::drop(&mut storage.ept);
                }
                PageTableKind::Npt => {
                    core::hint::cold_path();
                    ManuallyDrop::drop(&mut storage.npt);
                }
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

    /// Backing page table (normal MMU, guest EPT, or guest NPT, selected from `flags`).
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
    check::<X86PageTable<NptPolicy>, _>();
};

impl X86ArchVmAspace {
    /// Creates an in-place pinned initializer for [`X86ArchVmAspace`].
    ///
    /// # Safety
    ///
    /// - `(base, size, mmu_flags)` must satisfy one of the following:
    ///   - `size > 0`, `base.0.checked_add(size - 1)` does not overflow `usize`, and either:
    ///     - for guest EPT/NPT aspaces (`ARCH_ASPACE_FLAG_GUEST` without
    ///       `ARCH_ASPACE_FLAG_KERNEL`), `[base, base + size)` lies within the guest physical
    ///       range `[0, 1 << MMU_GUEST_SIZE_SHIFT)`; or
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
        let kind = if !use_global_mappings && (mmu_flags & ARCH_ASPACE_FLAG_GUEST) != 0 {
            core::hint::cold_path();
            host_guest_page_table_kind()
        } else {
            PageTableKind::Mmu
        };
        // SAFETY: Caller guarantees `test_paf` satisfies `X86PageTable::new_init`'s PMM contract.
        let pt_init = unsafe { PageTable::init(kind, use_global_mappings, test_paf) };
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
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces (`ARCH_ASPACE_FLAG_GUEST`
    ///   without `ARCH_ASPACE_FLAG_KERNEL`) or within the non-aliased canonical host virtual range
    ///   for MMU aspaces, or `(base, size) == (VAddr(0), 0)` with `mmu_flags == 0` when the aspace
    ///   will only be initialized via [`Self::init_unified`].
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
        // Per `ArchVmAspace::x86_state_ptr`'s `# Safety-usable invariant`, the returned pointer
        // lies at byte offset `size_of::<usize>()` within `ArchVmAspace`; check that `Self` fits
        // there and is suitably aligned by the enclosing allocation.
        zr::static_assert!(
            size_of::<ArchVmAspace>() >= size_of::<usize>() + size_of::<X86ArchVmAspace>()
        );
        zr::static_assert!(align_of::<ArchVmAspace>() >= align_of::<X86ArchVmAspace>());
        zr::static_assert!(align_of::<X86ArchVmAspace>() <= size_of::<usize>());

        let ptr = aspace.x86_state_ptr().cast::<Self>();
        // SAFETY: `ArchVmAspace::x86_state_ptr`'s `# Safety-usable invariant` guarantees `ptr` is
        // non-null, aligned to `align_of::<Self>()`, carries provenance over the enclosing
        // `ArchVmAspace` allocation derived from `self.opaque`'s `UnsafeCell`, is dereferenceable
        // for reads of `size_of::<Self>()` bytes for the lifetime of `aspace`, points to a live,
        // initialized `Self`, and has no `&mut Self` aliases (all post-construction mutation uses
        // interior mutability). The `zr::static_assert!`s above independently verify `Self`'s size
        // and alignment against the documented `size_of::<usize>()` offset.
        let state: &Self = unsafe { &*ptr };
        // SAFETY: `&Self` is a standard shared reference whose `Deref` implementation returns the
        // same pointee without moving it. `aspace: Pin<&ArchVmAspace>` and
        // `ArchVmAspace::x86_state_ptr`'s `# Safety-usable invariant` guarantee that the inline
        // `Self` subobject is structurally pinned inside the non-movable C++ `X86ArchVmAspace` and
        // will not be moved or deallocated without `~X86ArchVmAspace` running
        // `rust_x86_aspace_destruct`.
        unsafe { Pin::new_unchecked(state) }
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
    /// - `self` must have been constructed with a non-empty (`size > 0`), non-aliased policy-valid
    ///   range (canonical for host MMU aspaces, or unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for
    ///   guest EPT/NPT aspaces; not the `(VAddr(0), 0)` unified sentinel).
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

        match self.pt.as_ref() {
            PageTableRef::Mmu(mmu) if (self.flags & ARCH_ASPACE_FLAG_KERNEL) != 0 => {
                core::hint::cold_path();
                // SAFETY: Caller guarantees single-threaded kernel initialization after
                // `early_init` and `handoff_page_tables_from_physboot`, with `self` remaining
                // live.
                unsafe { mmu.init_kernel(ptr::from_ref(self)) };
                ltracef!("kernel aspace: pt phys {:#x}, virt {:p}\n", mmu.phys().0, mmu.virt());
            }
            PageTableRef::Mmu(mmu) => {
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
            PageTableRef::Ept(ept) => {
                core::hint::cold_path();
                // SAFETY: Caller guarantees single-threaded initialization, and `ptr::dangling()`
                // is a valid non-null aligned pointer to zero-sized `EptPolicy::Context = ()`
                // valid for `'static`.
                unsafe { ept.init(ptr::dangling()) }?;
                ltracef!("guest EPT aspace: pt phys {:#x}, virt {:p}\n", ept.phys().0, ept.virt());
            }
            PageTableRef::Npt(npt) => {
                core::hint::cold_path();
                // SAFETY: Caller guarantees single-threaded initialization, and `ptr::dangling()`
                // is a valid non-null aligned pointer to zero-sized `NptPolicy::Context = ()`
                // valid for `'static`.
                unsafe { npt.init(ptr::dangling()) }?;
                ltracef!("guest NPT aspace: pt phys {:#x}, virt {:p}\n", npt.phys().0, npt.virt());
            }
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
            // SAFETY: Caller guarantees exclusive teardown and unified lifecycle ordering,
            // clearing `initialized` above ensures `destroy` runs at most once, and immutable
            // `(self.base, self.size)` matches the range passed to `init_shared` when
            // `self.pt.is_shared()`.
            unsafe { self.pt.destroy(self.base, self.size) };
            // Guest and kernel aspaces never allocate a PCID, so checking against
            // `MMU_X86_UNUSED_PCID` preserves identical behavior across `Mmu`, `Ept`, and `Npt`.
            // Relaxed suffices: `destroy` runs single-threaded after all concurrent operations
            // have ceased.
            let pcid = self.pcid.load(Ordering::Relaxed);
            if pcid != MMU_X86_UNUSED_PCID {
                self.pcid.store(MMU_X86_UNUSED_PCID, Ordering::Relaxed);
                let status = PCID_ALLOCATOR.free(pcid);
                debug_assert!(status.is_ok());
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
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased
    ///   policy-valid bounds (canonical for host MMU aspaces, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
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
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased
    ///   policy-valid bounds (canonical for host MMU aspaces, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces), and the contiguous physical
    ///   range `[paddr, paddr + count * page::SIZE)` must be valid physical pages suitable for
    ///   mapping with `mmu_flags` in this address space.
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
    ///   policy-valid bounds (canonical for host MMU aspaces, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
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
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased
    ///   policy-valid bounds (canonical for host MMU aspaces, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces), and `mmu_flags` must be
    ///   valid for all present mappings in that range.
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
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(())`, every `Some` `MaybeUninit` out-parameter (`out_paddr` and/or
    /// `out_flags`) has been initialized with the queried value (so callers may safely call
    /// `MaybeUninit::assume_init`).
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
    ///   `[vaddr, vaddr + count * page::SIZE)` must lie within `self`'s own non-aliased
    ///   policy-valid bounds (canonical for host MMU aspaces, or unsigned
    ///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
    /// - Every 4-KiB (`PtL`) leaf RAM `VmPage` mapped in `[vaddr, vaddr + count * page::SIZE)`
    ///   must be owned by a VMO in `VmPageState::OBJECT` state (large `PdL`/`PdpL` leaf entries
    ///   only clear hardware accessed bits in place without invoking `PageQueues::mark_accessed`).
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

    /// Returns whether this address space uses AMD Nested Page Tables (`NptPolicy`).
    #[inline]
    pub(super) fn is_npt(&self) -> bool {
        matches!(self.pt.as_ref(), PageTableRef::Npt(_))
    }

    /// Returns the physical address of the root translation table, or `PAddr(0)` if uninitialized.
    #[inline]
    pub(super) fn arch_table_phys(&self) -> PAddr {
        // Relaxed suffices: `initialized` is set during single-threaded `init*` before publication.
        if self.initialized.load(Ordering::Relaxed) { self.pt.phys() } else { PAddr(0) }
    }

    /// Switches the active user address space hardware context on the current CPU.
    ///
    /// Callers should skip same-aspace switches (neither both `None` nor `Some` referring to the
    /// same `X86ArchVmAspace`).
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`), `%gs.base` must be initialized for the
    ///   current CPU, and CPL must be 0.
    /// - `old_aspace` must be the user address space currently active on this CPU (or `None` if no
    ///   user address space is loaded).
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
        // SAFETY: Caller guarantees interrupts are disabled, `%gs.base` is initialized, and CPL is
        // 0; `old_aspace` matches the user address space currently loaded on this CPU (so if
        // `Some`, this CPU's bit is set in `old_aspace.active_cpus`); `aspace` (if `Some`) is an
        // initialized, undestroyed user aspace with valid `pcid`/`CR4.PCIDE` and live unified
        // constituents that remains undestroyed while loaded; and when `aspace` is `None`,
        // `early_init` has completed so `root_page_table_phys()` is valid. `HardwareCr3` satisfies
        // `Cr3Writer` via an inlined serializing `mov cr3` compiler barrier.
        unsafe { Self::context_switch_with_writer(old_aspace, aspace, &HardwareCr3) };
    }

    /// Inner implementation of [`Self::context_switch`] parameterized over [`Cr3Writer`] so unit
    /// tests can observe `active_cpus` and `pcid_dirty_cpus` at the exact point of the `CR3` write.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`), `%gs.base` must be initialized for the
    ///   current CPU, and CPL must be 0.
    /// - `old_aspace` (if `Some`) must have this CPU's bit set in `active_cpus` and, when writing
    ///   hardware `CR3`, match the user address space currently loaded on this CPU (or be `None`
    ///   if no user address space is loaded).
    /// - `aspace` (if `Some`) must be an initialized, undestroyed user `X86ArchVmAspace` that is
    ///   not destroyed while active on this CPU (with `pcid < 4096` and, when writing hardware
    ///   `CR3`, `CR4.PCIDE == 1` whenever `pcid != 0`; if unified, its constituent `shared` and
    ///   `restricted` aspaces must remain live while active).
    /// - When `aspace` is `None`, [`early_init`] must have completed so `root_page_table_phys()`
    ///   holds the valid kernel root PML4 physical address.
    #[inline(always)]
    unsafe fn context_switch_with_writer(
        old_aspace: Option<&X86ArchVmAspace>,
        aspace: Option<&X86ArchVmAspace>,
        cr3_writer: &impl Cr3Writer,
    ) {
        debug_assert!(crate::arch_rs::ints_disabled());

        if ptr::eq(
            old_aspace.map_or(ptr::null(), ptr::from_ref),
            aspace.map_or(ptr::null(), ptr::from_ref),
        ) {
            core::hint::cold_path();
            debug_assert!(false, "context_switch called with identical old and new aspace");
            return;
        }

        let cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());

        CONTEXT_SWITCHES.add(1);

        if let Some(aspace) = aspace {
            // Switching to another user aspace.
            aspace.canary.assert();

            let phys = aspace.pt.phys();
            ltracef_level!(3, "switching to aspace {:p}, pt {:#X}\n", aspace, phys.0);

            // Set ourselves as active on this CPU prior to clearing the dirty bit. This ensures
            // that TLB invalidation code will either see us as active, and know to IPI us, or we
            // will see the dirty bit and clear the tlb here. See comment in
            // `prepare_pcid_target` for more details.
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
                // SAFETY: Caller guarantees CPL 0, interrupts disabled, `CR4.PCIDE == 1` (when
                // targeting hardware `CR3`), and `aspace` is an initialized user aspace whose
                // 4-KiB-aligned `MAXPHYADDR`-bounded kernel-aliasing PML4 (`phys`) remains live
                // until replaced by a subsequent serializing `CR3` load. `cr3` starts at zero so
                // reserved bits `[62:52]` are zero, and `noflush` is only set when
                // `pcid_dirty_cpus` was clear for `cpu_bit` after publishing `active_cpus` (so
                // cached TLB entries for `pcid` remain valid for `phys`). `Cr3Writer`'s contract
                // guarantees a non-panicking, non-reentrant compiler barrier (and serializing
                // load for hardware `CR3`).
                unsafe { cr3_writer.write_pcid(cr3) };
            } else {
                // SAFETY: Caller guarantees CPL 0, interrupts disabled, and `aspace` is an
                // initialized user aspace whose 4-KiB-aligned `MAXPHYADDR`-bounded kernel-aliasing
                // PML4 (`phys`) remains live until replaced by a subsequent serializing `CR3`
                // load (leaving bits `[63:52]` and `[11:0]` zero). `Cr3Writer`'s contract
                // guarantees a non-panicking, non-reentrant compiler barrier (and serializing
                // load for hardware `CR3`).
                unsafe { cr3_writer.write(ControlRegister3::from(phys.0 as u64)) };
            }
        } else {
            // Switching to the kernel aspace.
            let root_phys = root_page_table_phys();
            ltracef_level!(3, "switching to kernel aspace, pt {:#x}\n", root_phys.0);

            // Write the kernel top level page table. Note: even when using PCID we do not
            // need to do anything special here since we are intrinsically loading PCID 0 with
            // the noflush bit clear which is fine since the kernel uses global pages.
            // SAFETY: Caller guarantees CPL 0, interrupts disabled, and `early_init` completed so
            // `root_phys` is the 4-KiB-aligned `MAXPHYADDR`-bounded kernel PML4 live for the
            // kernel's lifetime, with bits `[63:52]` and `[11:0]` zero (selecting PCID 0 with
            // `noflush == 0` under `CR4.PCIDE == 1`). `Cr3Writer`'s contract guarantees a
            // non-panicking, non-reentrant compiler barrier (and serializing load for hardware
            // `CR3`).
            unsafe { cr3_writer.write(ControlRegister3::from(root_phys.0 as u64)) };
        }

        // Clear `cpu_bit` from `old_aspace.active_cpus` only after the serializing `CR3` write
        // above has switched hardware away from `old_aspace`'s PML4. Clearing it earlier would
        // allow a concurrent `unmap` + `plan_shootdown` to skip this CPU and free unlinked
        // page-table pages while speculative page-table walks against `old_aspace` remain
        // architecturally permitted (Intel SDM Vol. 3A Section 4.10.2.3).
        if let Some(old_aspace) = old_aspace {
            let prev = old_aspace.active_cpus.fetch_and(!cpu_bit, Ordering::SeqCst);
            // Make sure we were actually previously running on this CPU.
            debug_assert!((prev & cpu_bit) != 0);

            // Cleanup io bitmap entries from previous thread.
            // SAFETY: Caller guarantees `%gs.base` is initialized and interrupts are disabled.
            unsafe { clear_tss_io_bitmap(&old_aspace.io_bitmap) };
        }

        if let Some(aspace) = aspace {
            // When switching to an aspace we have to assume that the hardware walker is marking
            // items as accessed. Perform these stores after clearing `old_aspace.active_cpus` so
            // RFOs on cache line 2 (and any shared unified constituent) do not widen the
            // dual-active shootdown window between `mov cr3` and `lock and`; `aspace.active_cpus`
            // already includes `cpu_bit` from above.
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

            // Set the io bitmap for this thread.
            // SAFETY: Caller guarantees `%gs.base` is initialized and interrupts are disabled.
            unsafe { set_tss_io_bitmap(&aspace.io_bitmap) };
        }
    }
}

/// Abstraction over x86-64 `CR3` writes used by [`X86ArchVmAspace::context_switch_with_writer`]
/// so unit tests can observe `active_cpus` and `pcid_dirty_cpus` at the exact point of the `CR3`
/// write without disturbing hardware state.
///
/// # Safety
///
/// Implementors must ensure that [`Self::write_pcid`] and [`Self::write`]:
///
/// - never panic, never re-enable interrupts, never re-enter
///   [`X86ArchVmAspace::context_switch_with_writer`], and never mutate or invalidate any
///   [`X86ArchVmAspace`];
/// - act as a compiler memory barrier so surrounding `active_cpus` and `pcid_dirty_cpus` atomic
///   operations cannot be reordered across the write; and
/// - when targeting hardware `CR3`, execute a serializing `CR3` load (draining prior hardware
///   page-table walks before subsequent instructions execute).
unsafe trait Cr3Writer {
    /// Writes a PCID-enabled `CR3` value (`CR4.PCIDE == 1`).
    ///
    /// # Safety
    ///
    /// When targeting hardware `CR3`, the caller must guarantee CPL 0, interrupts disabled,
    /// `CR4.PCIDE == 1`, reserved bits `[62:52]` of `u64::from(val)` are zero, `val.base()` is a
    /// 4-KiB-aligned physical address within `MAXPHYADDR` of a valid kernel-aliasing PML4 table
    /// that remains live until replaced by a subsequent serializing `CR3` load, and if
    /// `val.noflush()` is `true`, any cached TLB entries for `val.pcid()` on this CPU are valid
    /// for `val.base()`.
    unsafe fn write_pcid(&self, val: ControlRegister3Pcid);

    /// Writes a non-PCID (or kernel PCID 0) `CR3` value.
    ///
    /// # Safety
    ///
    /// When targeting hardware `CR3`, the caller must guarantee CPL 0, interrupts disabled,
    /// reserved bits `[63:52]` and low bits `[11:0]` of `u64::from(val)` are zero (selecting
    /// PCID 0 with `noflush == 0` when `CR4.PCIDE == 1`), and `val.base()` is a 4-KiB-aligned
    /// physical address within `MAXPHYADDR` of a valid kernel-aliasing PML4 table that remains
    /// live until replaced by a subsequent serializing `CR3` load.
    unsafe fn write(&self, val: ControlRegister3);
}

/// Hardware `CR3` writer executing a serializing `mov cr3` via [`x86_set_cr3`].
///
/// Delegates to [`x86_set_cr3`] rather than `regio::traits::UnsafeWriteReg` / `CrIo<3>`,
/// guaranteeing `#[inline(always)]` hot-path codegen, an explicit compiler memory barrier (by
/// omitting `nomem` and `readonly`), and omitting `nostack` and `preserves_flags` regardless of
/// `regio`'s internal `asm!` options.
struct HardwareCr3;

// SAFETY: Both methods delegate to `x86_set_cr3`, whose `# Safety` postcondition guarantees a
// single serializing `mov cr3` instruction without `nomem`, `readonly`, `nostack`, or
// `preserves_flags`, providing a compiler memory barrier across surrounding `active_cpus` /
// `pcid_dirty_cpus` atomics and hardware serialization while never panicking, re-enabling
// interrupts, re-entering callers, or mutating or invalidating any `X86ArchVmAspace`.
unsafe impl Cr3Writer for HardwareCr3 {
    #[inline(always)]
    unsafe fn write_pcid(&self, val: ControlRegister3Pcid) {
        // SAFETY: `Cr3Writer::write_pcid` guarantees CPL 0, `CR4.PCIDE == 1`, reserved bits
        // `[62:52]` zero, `val.base()` is a 4-KiB-aligned `MAXPHYADDR`-bounded kernel-aliasing
        // PML4 live until replaced by a subsequent serializing `CR3` load, and valid cached TLB
        // entries for `val.pcid()` when `val.noflush()` is `true`, discharging all `x86_set_cr3`
        // preconditions.
        unsafe { x86_set_cr3(u64::from(val)) };
    }

    #[inline(always)]
    unsafe fn write(&self, val: ControlRegister3) {
        // SAFETY: `Cr3Writer::write` guarantees CPL 0, reserved bits `[63:52]` and low bits
        // `[11:0]` zero (so `NOFLUSH == 0` when `CR4.PCIDE == 1`), and `val.base()` is a
        // 4-KiB-aligned `MAXPHYADDR`-bounded kernel-aliasing PML4 live until replaced by a
        // subsequent serializing `CR3` load, discharging all `x86_set_cr3` preconditions.
        unsafe { x86_set_cr3(u64::from(val)) };
    }
}

/// Manages instruction cache consistency across modified code mappings on x86-64.
#[repr(C)]
#[derive(Default, pin_init::Zeroable)]
pub struct X86VmICacheConsistencyManager {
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
    pub fn sync_addr(&mut self, _start: usize, _len: usize) {
        self.serialize = true;
    }

    /// Executes a serializing instruction if any ranges were queued via [`Self::sync_addr`].
    #[inline]
    pub fn finish(&mut self) {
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
    use core::cell::Cell;
    use core::sync::atomic::{AtomicU32, AtomicUsize, compiler_fence};

    use kprint::kformat;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_ok, assert_true, expect_eq, expect_err, expect_false, expect_ge,
        expect_ok, expect_true, subtest, unwrap_ok, unwrap_some,
    };

    use super::super::{MMU_GUEST_SIZE_SHIFT, USER_ASPACE_BASE};
    use crate::kernel::bits::bits_shift;
    use crate::top::handoff::{physmap_base, physmap_size};
    use crate::vm::arch_vm_aspace::{ARCH_UNMAP_OPTION_ENLARGE, ARCH_UNMAP_OPTION_NONE};
    use crate::vm::page::VmPage;
    use crate::vm::pmm;
    use crate::vm::vm_aspace::VmAspace;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;

    /// One gibibyte in bytes.
    const GB: usize = 1024 * 1024 * 1024;

    /// Four x86-64 page table hierarchy levels ordered from root to leaf.
    const WALK_LEVELS: [PageTableLevel; 4] =
        [PageTableLevel::Pml4L, PageTableLevel::PdpL, PageTableLevel::PdL, PageTableLevel::PtL];

    /// Queries both the physical address and MMU flags mapped at `vaddr` in `pt`.
    ///
    /// # Safety
    ///
    /// Caller must uphold [`PageTable::query_vaddr`] preconditions on `pt` and `vaddr`.
    unsafe fn query_pt(pt: &PageTable, vaddr: VAddr) -> Result<(PAddr, ArchMmuFlags), Status> {
        let mut out_pa = MaybeUninit::<PAddr>::uninit();
        let mut out_flags = MaybeUninit::<ArchMmuFlags>::uninit();
        // SAFETY: Preconditions forwarded from caller.
        unsafe { pt.query_vaddr(vaddr, Some(&mut out_pa), Some(&mut out_flags)) }?;
        // SAFETY: `PageTable::query_vaddr`'s safety-usable invariant guarantees both out-parameters
        // are initialized on `Ok(())`.
        Ok(unsafe { (out_pa.assume_init(), out_flags.assume_init()) })
    }

    /// Walks `DEPTH` levels (`1..=4`) of a 4-level page table from `pml4` for `vaddr`, returning
    /// the raw PTE loaded at each level, or `None` if an intermediate level is non-present or
    /// marked large (`X86_MMU_PG_PS != 0`).
    ///
    /// # Safety
    ///
    /// - `pml4` must be non-null, 8-byte aligned, have valid read provenance covering a single
    ///   allocation of `NO_OF_PT_ENTRIES` initialized `AtomicU64` entries, and point to a live
    ///   `NO_OF_PT_ENTRIES`-entry `AtomicU64` PML4 table in the physmap belonging exclusively to an
    ///   inactive local page table with no concurrent walker or mutator for the duration of the
    ///   walk.
    /// - Every present non-large entry reached along the walk for `vaddr` must contain the
    ///   physical address of a live, 8-byte-aligned, initialized `NO_OF_PT_ENTRIES`-entry
    ///   `AtomicU64` table in the physmap belonging exclusively to that same inactive local page
    ///   table, with valid read provenance covering a single allocation of `NO_OF_PT_ENTRIES`
    ///   entries and no concurrent walker or mutator for the duration of the walk.
    unsafe fn walk_pt_entries<const DEPTH: usize>(
        pml4: *const AtomicU64,
        vaddr: VAddr,
    ) -> Option<[u64; DEPTH]> {
        const { assert!(DEPTH >= 1 && DEPTH <= 4) };
        let mut entries = [0u64; DEPTH];
        let mut table = pml4;
        for (depth, &level) in WALK_LEVELS.iter().enumerate().take(DEPTH) {
            let idx = X86PageTable::<MmuPolicy>::vaddr_to_index(level, vaddr);
            // SAFETY: Caller guarantees `table` is non-null, 8-byte aligned, and has valid read
            // provenance covering a single allocation of `NO_OF_PT_ENTRIES` initialized `AtomicU64`
            // entries in the physmap belonging to a local inactive page table with no concurrent
            // walker or mutator for the duration of the walk.
            let slots = unsafe { core::slice::from_raw_parts(table, NO_OF_PT_ENTRIES) };
            // Single-threaded test on a local inactive table; no concurrent walker or mutator.
            let entry = slots[idx].load(Ordering::Relaxed);
            entries[depth] = entry;
            if depth + 1 < DEPTH {
                if (entry & X86_MMU_PG_P) == 0 || (entry & X86_MMU_PG_PS) != 0 {
                    return None;
                }
                table = paddr_to_physmap_ptr(PAddr((entry & X86_PG_FRAME) as usize));
            }
        }
        Some(entries)
    }

    /// Walks `DEPTH` levels (`1..=4`) of an initialized, inactive [`PageTable`] for `vaddr`.
    ///
    /// # Safety
    ///
    /// `pt` must be initialized (with a non-zero root table physical address), not yet destroyed,
    /// not unified, and belong exclusively to a local inactive page table with no concurrent walker
    /// or mutator for the duration of the walk.
    unsafe fn walk_pt<const DEPTH: usize>(pt: &PageTable, vaddr: VAddr) -> Option<[u64; DEPTH]> {
        debug_assert!(!pt.is_unified() && pt.phys().0 != 0);
        let pml4: *const AtomicU64 = paddr_to_physmap_ptr(pt.phys());
        // SAFETY: Since `pt` is initialized, non-destroyed, non-unified, local, and inactive,
        // `pt.phys()` and every present non-large intermediate entry installed by `X86PageTable`
        // refer to a live PMM-allocated 4-KiB (`NO_OF_PT_ENTRIES`-entry, 8-byte-aligned)
        // `VmPageState::MMU` page table page in the physmap with valid read provenance covering
        // all `NO_OF_PT_ENTRIES` entries and no concurrent walker or mutator for the duration of
        // the walk.
        unsafe { walk_pt_entries::<DEPTH>(pml4, vaddr) }
    }

    /// Sets `X86_MMU_PG_A` on `DEPTH` levels (`1..=4`) along the walk for `vaddr` from `pml4` to
    /// simulate hardware accessed-bit updates on a local inactive test page table.
    ///
    /// Returns `false` without mutating the failing entry if any visited entry is non-present or
    /// any intermediate entry (`depth + 1 < DEPTH`) is marked large (`X86_MMU_PG_PS != 0`).
    ///
    /// # Safety
    ///
    /// - `pml4` must be non-null, 8-byte aligned, have valid read/write provenance covering a
    ///   single allocation of `NO_OF_PT_ENTRIES` initialized `AtomicU64` entries, and point to a
    ///   live `NO_OF_PT_ENTRIES`-entry `AtomicU64` PML4 table in the physmap belonging exclusively
    ///   to an inactive local page table with no concurrent walker or mutator for the duration of
    ///   the walk.
    /// - Every present non-large entry reached along the walk for `vaddr` must contain the
    ///   physical address of a live, 8-byte-aligned, initialized `NO_OF_PT_ENTRIES`-entry
    ///   `AtomicU64` table in the physmap belonging exclusively to that same inactive local page
    ///   table, with valid read/write provenance covering a single allocation of `NO_OF_PT_ENTRIES`
    ///   entries and no concurrent hardware walker or page-table mutator for the duration of the
    ///   walk.
    unsafe fn mark_walk_accessed<const DEPTH: usize>(pml4: *mut AtomicU64, vaddr: VAddr) -> bool {
        const { assert!(DEPTH >= 1 && DEPTH <= 4) };
        let mut table = pml4;
        for (depth, &level) in WALK_LEVELS.iter().enumerate().take(DEPTH) {
            let idx = X86PageTable::<MmuPolicy>::vaddr_to_index(level, vaddr);
            // SAFETY: Caller guarantees `table` is non-null, 8-byte aligned, and has valid
            // read/write provenance covering a single allocation of `NO_OF_PT_ENTRIES` initialized
            // `AtomicU64` entries in the physmap belonging exclusively to a local inactive page
            // table with no concurrent walker or mutator for the duration of the walk.
            let slots = unsafe { core::slice::from_raw_parts(table, NO_OF_PT_ENTRIES) };
            let slot = &slots[idx];
            // Single-threaded test on a local inactive table; no concurrent walker or mutator.
            let entry = slot.load(Ordering::Relaxed);
            if (entry & X86_MMU_PG_P) == 0 {
                return false;
            }
            if depth + 1 < DEPTH && (entry & X86_MMU_PG_PS) != 0 {
                return false;
            }
            slot.fetch_or(X86_MMU_PG_A, Ordering::Relaxed);
            if depth + 1 < DEPTH {
                table = paddr_to_physmap_mut(PAddr((entry & X86_PG_FRAME) as usize));
            }
        }
        true
    }

    /// Sets `X86_MMU_PG_A` on `DEPTH` levels (`1..=4`) along the walk for `vaddr` in `pt`.
    ///
    /// # Safety
    ///
    /// `pt` must be initialized (with a non-zero root table physical address), not yet destroyed,
    /// not unified, and belong exclusively to a local inactive page table with no concurrent walker
    /// or mutator for the duration of the walk.
    unsafe fn mark_pt_accessed<const DEPTH: usize>(pt: &PageTable, vaddr: VAddr) -> bool {
        debug_assert!(!pt.is_unified() && pt.phys().0 != 0);
        let pml4_mut: *mut AtomicU64 = paddr_to_physmap_mut(pt.phys());
        // SAFETY: Same invariants as `walk_pt`, using `paddr_to_physmap_mut` for valid read/write
        // atomic provenance covering all `NO_OF_PT_ENTRIES` entries across all visited tables.
        unsafe { mark_walk_accessed::<DEPTH>(pml4_mut, vaddr) }
    }

    /// # Safety
    ///
    /// Caller must uphold [`walk_pt_entries`]'s preconditions for `pml4` and `VAddr(va)`.
    unsafe fn check_virtual_address_mapped(pml4: *const AtomicU64, va: usize) -> bool {
        // SAFETY: Preconditions forwarded from caller to `walk_pt_entries`.
        let Some(entries) = (unsafe { walk_pt_entries::<4>(pml4, VAddr(va)) }) else {
            return false;
        };
        (entries[3] & X86_MMU_PG_P) != 0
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
            // SAFETY: `pml4` is non-null, 8-byte aligned, has valid read provenance covering a
            // single `NO_OF_PT_ENTRIES`-entry `AtomicU64` allocation in the physmap owned by the
            // local inactive `aspace`, and because only a single 4 KiB page was mapped above,
            // every present non-leaf entry along the walk for `TEST_VIRTUAL_ADDRESS` is non-large
            // (`X86_MMU_PG_PS == 0`) and points to a live physmap-backed `NO_OF_PT_ENTRIES`-entry
            // table for the duration of the walk.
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
            // SAFETY: `pml4` is non-null, 8-byte aligned, has valid read provenance covering a
            // single `NO_OF_PT_ENTRIES`-entry `AtomicU64` allocation in the physmap owned by the
            // local inactive `aspace`; all user mappings were unmapped above so the walk terminates
            // at the empty PML4 entry while `pml4` remains live.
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

    /// Verifies `context_switch` keeps `old_aspace.active_cpus` set until after `CR3` is written.
    #[test]
    fn context_switch_active_cpus_ordering() {
        // Check both user-to-user and user-to-kernel transitions: `aspace.active_cpus` must be set
        // before clearing `pcid_dirty_cpus` and writing `CR3`, while `old_aspace.active_cpus` must
        // stay set across the `CR3` write and clear only after the write completes.
        #[derive(Clone, Copy)]
        enum Cr3Write {
            Pcid(ControlRegister3Pcid),
            NoPcid(ControlRegister3),
        }

        #[derive(Clone, Copy)]
        struct WriteSnapshot {
            write: Cr3Write,
            a_active: cpu_mask_t,
            b_active: cpu_mask_t,
            a_dirty: cpu_mask_t,
            b_dirty: cpu_mask_t,
        }

        #[derive(Clone, Copy)]
        struct TransitionRecord {
            write_count: usize,
            snap: Option<WriteSnapshot>,
            a_active_after: cpu_mask_t,
            b_active_after: cpu_mask_t,
        }

        struct RecordingCr3<'a> {
            aspace_a: &'a X86ArchVmAspace,
            aspace_b: &'a X86ArchVmAspace,
            writes: Cell<usize>,
            last: Cell<Option<WriteSnapshot>>,
        }

        impl RecordingCr3<'_> {
            fn record(&self, write: Cr3Write) {
                compiler_fence(Ordering::SeqCst);
                self.writes.set(self.writes.get().saturating_add(1));
                self.last.set(Some(WriteSnapshot {
                    write,
                    a_active: self.aspace_a.active_cpus(),
                    b_active: self.aspace_b.active_cpus(),
                    a_dirty: self.aspace_a.pcid_dirty_cpus.load(Ordering::SeqCst),
                    b_dirty: self.aspace_b.pcid_dirty_cpus.load(Ordering::SeqCst),
                }));
                compiler_fence(Ordering::SeqCst);
            }
        }

        // SAFETY: `RecordingCr3` brackets its `SeqCst` atomic loads of `active_cpus` and
        // `pcid_dirty_cpus` with `compiler_fence(Ordering::SeqCst)` (providing a full compiler
        // memory barrier), uses `saturating_add` on local `Cell` fields, never panics, never
        // re-enables interrupts, never re-enters `context_switch_with_writer`, never mutates or
        // invalidates any `X86ArchVmAspace`, and does not touch hardware `CR3`.
        unsafe impl Cr3Writer for RecordingCr3<'_> {
            unsafe fn write_pcid(&self, value: ControlRegister3Pcid) {
                self.record(Cr3Write::Pcid(value));
            }

            unsafe fn write(&self, value: ControlRegister3) {
                self.record(Cr3Write::NoPcid(value));
            }
        }

        const TEST_ASPACE_SIZE: usize = 4 * page::SIZE;
        // SAFETY: `[0, TEST_ASPACE_SIZE)` is a valid non-empty (`size > 0`), non-overflowing,
        // non-aliased canonical lower-half user range for `mmu_flags == 0`, and `test_paf` is
        // `None`.
        let aspace_a_init =
            unsafe { X86ArchVmAspace::new_init(VAddr(0), TEST_ASPACE_SIZE, 0, None) };
        stack_pin_init!(let aspace_a = aspace_a_init);
        let mut destroy_a = zr::defer(|| {
            aspace_a.active_cpus.store(0, Ordering::SeqCst);
            // SAFETY: `aspace_a` is stack-local, never published or loaded into hardware `CR3`,
            // has `active_cpus == 0` from the store above, is empty, and has no concurrent
            // operations.
            let _ = unsafe { aspace_a.destroy() };
        });
        // SAFETY: `aspace_a` is a freshly constructed, pinned, non-kernel (`flags == 0`) user
        // aspace with non-empty canonical range `[0, TEST_ASPACE_SIZE)`, initialized once with no
        // concurrent accesses after `early_init`, and kept pinned/live until after
        // `aspace_a.destroy()` completes (directly or via `destroy_a`).
        assert_ok!(unsafe { aspace_a.init() });

        // SAFETY: `[0, TEST_ASPACE_SIZE)` is a valid non-empty (`size > 0`), non-overflowing,
        // non-aliased canonical lower-half user range for `mmu_flags == 0`, and `test_paf` is
        // `None`.
        let aspace_b_init =
            unsafe { X86ArchVmAspace::new_init(VAddr(0), TEST_ASPACE_SIZE, 0, None) };
        stack_pin_init!(let aspace_b = aspace_b_init);
        let mut destroy_b = zr::defer(|| {
            aspace_b.active_cpus.store(0, Ordering::SeqCst);
            // SAFETY: `aspace_b` is stack-local, never published or loaded into hardware `CR3`,
            // has `active_cpus == 0` from the store above, is empty, and has no concurrent
            // operations.
            let _ = unsafe { aspace_b.destroy() };
        });
        // SAFETY: `aspace_b` is a freshly constructed, pinned, non-kernel (`flags == 0`) user
        // aspace with non-empty canonical range `[0, TEST_ASPACE_SIZE)`, initialized once with no
        // concurrent accesses after `early_init`, and kept pinned/live until after
        // `aspace_b.destroy()` completes (directly or via `destroy_b`).
        assert_ok!(unsafe { aspace_b.init() });

        let recorder = RecordingCr3 {
            aspace_a: &aspace_a,
            aspace_b: &aspace_b,
            writes: Cell::new(0),
            last: Cell::new(None),
        };

        struct CapturedTransitions {
            cpu_bit: cpu_mask_t,
            rec_1: TransitionRecord,
            a_accessed_after_1: bool,
            rec_2: TransitionRecord,
            rec_3: TransitionRecord,
            rec_4: TransitionRecord,
            #[cfg(not(debug_assertions))]
            same_user_rec: TransitionRecord,
            #[cfg(not(debug_assertions))]
            same_kernel_rec: TransitionRecord,
        }

        // Run all switches and capture snapshots while interrupts are disabled, without invoking
        // `unittest` assertions (whose failure path logs via `kprintln!` and can reschedule).
        let captured = {
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();
            let cpu_bit = cpu_num_to_mask(arch_curr_cpu_num());
            let run_switch = |from: Option<&X86ArchVmAspace>,
                              to: Option<&X86ArchVmAspace>|
             -> TransitionRecord {
                // SAFETY: Interrupts are disabled (`_irqd`), `%gs.base` is initialized, and
                // CPL is 0. `&recorder` does not write hardware `CR3` (so hardware-only
                // `CR3`/`CR4.PCIDE` preconditions are vacuous). `aspace_a` and `aspace_b` are
                // initialized, standalone (non-unified), undestroyed user aspaces with
                // `pcid < 4096` (from `init()`) that remain pinned and live until after this
                // block exits; `from` matches the aspace with `cpu_bit` currently set in
                // `active_cpus` by the sequential transitions below; and `early_init` has
                // completed so `root_page_table_phys()` is valid when `to` is `None`.
                unsafe { X86ArchVmAspace::context_switch_with_writer(from, to, &recorder) };
                TransitionRecord {
                    write_count: recorder.writes.get(),
                    snap: recorder.last.take(),
                    a_active_after: aspace_a.active_cpus(),
                    b_active_after: aspace_b.active_cpus(),
                }
            };

            // 1. Kernel -> user (`None` -> `aspace_a`).
            let rec_1 = run_switch(None, Some(&aspace_a));
            // Relaxed suffices: reading local test aspace on the same CPU after the switch.
            let a_accessed_after_1 = aspace_a.accessed_since_last_check.load(Ordering::Relaxed);
            // 2. User -> user (`aspace_a` -> `aspace_b`, dirty PCID path).
            let rec_2 = run_switch(Some(&aspace_a), Some(&aspace_b));
            // 3. User -> user (`aspace_b` -> `aspace_a`, clean PCID path).
            let rec_3 = run_switch(Some(&aspace_b), Some(&aspace_a));
            // In release builds (where the same-aspace `debug_assert!` is compiled out), verify
            // same-aspace user switches return early without clearing `active_cpus` or writing
            // `CR3`.
            #[cfg(not(debug_assertions))]
            let same_user_rec = run_switch(Some(&aspace_a), Some(&aspace_a));
            // 4. User -> kernel (`aspace_a` -> `None`).
            let rec_4 = run_switch(Some(&aspace_a), None);
            // In release builds, verify kernel-to-kernel `(None, None)` also returns early.
            #[cfg(not(debug_assertions))]
            let same_kernel_rec = run_switch(None, None);

            CapturedTransitions {
                cpu_bit,
                rec_1,
                a_accessed_after_1,
                rec_2,
                rec_3,
                rec_4,
                #[cfg(not(debug_assertions))]
                same_user_rec,
                #[cfg(not(debug_assertions))]
                same_kernel_rec,
            }
        };
        // Neither stack-local aspace is ever published or loaded into hardware `CR3`; clear
        // `active_cpus` after capturing all snapshots so any failed `expect_*!` below does not
        // fall through to `destroy()` with a non-zero mask and trip `debug_assert_eq!`.
        aspace_a.active_cpus.store(0, Ordering::SeqCst);
        aspace_b.active_cpus.store(0, Ordering::SeqCst);
        let cpu_bit = captured.cpu_bit;

        let pcid_enabled = feature::x86_feature_pcid_enabled();
        let verify_transition =
            subtest!(|rec: TransitionRecord,
                      expected_writes: usize,
                      expected_a_during: cpu_mask_t,
                      expected_b_during: cpu_mask_t,
                      expected_to: Option<&X86ArchVmAspace>,
                      expected_noflush: bool,
                      expected_a_after: cpu_mask_t,
                      expected_b_after: cpu_mask_t| {
                expect_eq!(expected_writes, rec.write_count);
                let snap = unwrap_some!(rec.snap, "expected CR3 write snapshot");
                expect_eq!(expected_a_during, snap.a_active);
                expect_eq!(expected_b_during, snap.b_active);
                match expected_to {
                    Some(target) => {
                        if pcid_enabled {
                            let target_dirty = if ptr::eq(target, &*aspace_a) {
                                snap.a_dirty
                            } else {
                                snap.b_dirty
                            };
                            expect_eq!(0u32, target_dirty & cpu_bit);
                            match snap.write {
                                Cr3Write::Pcid(val) => {
                                    expect_eq!(target.arch_table_phys().0 as u64, val.base());
                                    expect_eq!(target.pcid(), val.pcid());
                                    expect_eq!(expected_noflush, val.noflush());
                                }
                                Cr3Write::NoPcid(_) => {
                                    expect_true!(
                                        false,
                                        "expected PCID CR3 write when PCID is enabled"
                                    );
                                }
                            }
                        } else {
                            match snap.write {
                                Cr3Write::NoPcid(val) => {
                                    expect_eq!(target.arch_table_phys().0 as u64, u64::from(val));
                                }
                                Cr3Write::Pcid(_) => {
                                    expect_true!(false, "expected non-PCID CR3 write");
                                }
                            }
                        }
                    }
                    None => match snap.write {
                        Cr3Write::NoPcid(val) => {
                            expect_eq!(root_page_table_phys().0 as u64, u64::from(val));
                        }
                        Cr3Write::Pcid(_) => {
                            expect_true!(false, "expected non-PCID kernel CR3 write");
                        }
                    },
                }
                expect_eq!(expected_a_after, rec.a_active_after);
                expect_eq!(expected_b_after, rec.b_active_after);
            });

        expect_true!(verify_transition(
            captured.rec_1,
            1,
            cpu_bit,
            0,
            Some(&aspace_a),
            false,
            cpu_bit,
            0,
        ));
        expect_true!(captured.a_accessed_after_1);
        // On user-to-user switches, both old and new aspaces must have `cpu_bit` set during the
        // `CR3` write, with old cleared only after the write completes.
        expect_true!(verify_transition(
            captured.rec_2,
            2,
            cpu_bit,
            cpu_bit,
            Some(&aspace_b),
            false,
            0,
            cpu_bit,
        ));
        expect_true!(verify_transition(
            captured.rec_3,
            3,
            cpu_bit,
            cpu_bit,
            Some(&aspace_a),
            true,
            cpu_bit,
            0,
        ));
        #[cfg(not(debug_assertions))]
        {
            expect_eq!(3usize, captured.same_user_rec.write_count);
            expect_true!(captured.same_user_rec.snap.is_none());
            expect_eq!(cpu_bit, captured.same_user_rec.a_active_after);
            expect_eq!(0u32, captured.same_user_rec.b_active_after);
        }
        expect_true!(verify_transition(captured.rec_4, 4, cpu_bit, 0, None, false, 0, 0));
        #[cfg(not(debug_assertions))]
        {
            expect_eq!(4usize, captured.same_kernel_rec.write_count);
            expect_true!(captured.same_kernel_rec.snap.is_none());
            expect_eq!(0u32, captured.same_kernel_rec.a_active_after);
            expect_eq!(0u32, captured.same_kernel_rec.b_active_after);
        }

        destroy_b.cancel();
        // SAFETY: `aspace_b` is stack-local, never published or loaded into hardware `CR3`,
        // inactive (`active_cpus == 0` from the clear after `captured`), empty, and has no
        // concurrent operations.
        expect_ok!(unsafe { aspace_b.destroy() });
        destroy_a.cancel();
        // SAFETY: `aspace_a` is stack-local, never published or loaded into hardware `CR3`,
        // inactive (`active_cpus == 0` from the clear after `captured`), empty, and has no
        // concurrent operations.
        expect_ok!(unsafe { aspace_a.destroy() });
    }

    /// Verifies `NptPolicy` flags/PAT/split and shared `NptPolicy`/`EptPolicy` GPA bounds.
    #[test]
    fn npt_policy_flags_and_pat() {
        let npt = NptPolicy;
        let ept = EptPolicy;
        let mmu = MmuPolicy::User;

        expect_false!(NptPolicy::SUPPORTS_UNIFIED);
        expect_eq!(PageTableLevel::Pml4L as u8, npt.top_level() as u8);
        expect_true!(npt.allowed_flags(ARCH_MMU_FLAG_PERM_READ));
        expect_false!(npt.allowed_flags(ARCH_MMU_FLAG_PERM_WRITE));

        expect_true!(npt.supports_page_size(PageTableLevel::PdL));
        expect_eq!(supports_huge_pages(), npt.supports_page_size(PageTableLevel::PdpL));
        expect_false!(npt.supports_page_size(PageTableLevel::Pml4L));

        // Guest physical addresses cover unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)`
        // (`[0, 256 TiB)`), including `[128 TiB, 256 TiB)` which is non-canonical for host VAs.
        const GUEST_HALF: usize = 1usize << (MMU_GUEST_SIZE_SHIFT - 1);
        const GUEST_LIMIT: usize = 1usize << MMU_GUEST_SIZE_SHIFT;
        for va in [
            VAddr(0),
            VAddr(page::SIZE),
            VAddr(GUEST_HALF - page::SIZE),
            VAddr(GUEST_HALF),
            VAddr(GUEST_HALF + page::SIZE),
            VAddr(GUEST_LIMIT - page::SIZE),
        ] {
            expect_true!(npt.check_vaddr(va));
            expect_true!(ept.check_vaddr(va));
        }

        // Reject addresses at/above `1 << MMU_GUEST_SIZE_SHIFT` (including host upper-half
        // canonical addresses) and any unaligned address.
        for va in [
            VAddr(GUEST_LIMIT),
            VAddr(0xffff_8000_0000_0000),
            VAddr(usize::MAX & !(page::SIZE - 1)),
            VAddr(1),
            VAddr(page::SIZE - 1),
            VAddr(GUEST_HALF + 1),
            VAddr(GUEST_LIMIT - 1),
        ] {
            expect_false!(npt.check_vaddr(va));
            expect_false!(ept.check_vaddr(va));
        }

        // Intermediate entries must set RW and mandatory U/S, and never PS or G.
        let interm = npt.intermediate_flags();
        expect_eq!(X86_MMU_PG_RW | X86_MMU_PG_U, interm);
        expect_eq!(0u64, interm & (X86_MMU_PG_PS | X86_MMU_PG_G));

        let perms = [
            ARCH_MMU_FLAG_PERM_READ,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_EXECUTE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE,
        ];
        let caches = [
            (ARCH_MMU_FLAG_CACHED, ARCH_MMU_FLAG_CACHED),
            (ARCH_MMU_FLAG_UNCACHED, ARCH_MMU_FLAG_UNCACHED),
            (ARCH_MMU_FLAG_UNCACHED_DEVICE, ARCH_MMU_FLAG_UNCACHED),
            (ARCH_MMU_FLAG_WRITE_COMBINING, ARCH_MMU_FLAG_WRITE_COMBINING),
        ];
        let levels = [PageTableLevel::PtL, PageTableLevel::PdL, PageTableLevel::PdpL];

        for level in levels {
            for perm in perms {
                for (cache_in, cache_expected) in caches {
                    let flags = perm | cache_in;
                    let pte = npt.terminal_flags(level, flags);

                    // Mandatory U/S on every NPT PTE; never G.
                    expect_true!((pte & X86_MMU_PG_U) != 0);
                    expect_eq!(0u64, pte & X86_MMU_PG_G);

                    // RW and NX match requested permissions.
                    expect_eq!((perm & ARCH_MMU_FLAG_PERM_WRITE) != 0, (pte & X86_MMU_PG_RW) != 0);
                    expect_eq!(
                        (perm & ARCH_MMU_FLAG_PERM_EXECUTE) == 0,
                        (pte & X86_MMU_PG_NX) != 0
                    );

                    // PAT bits match MmuPolicy with PERM_USER set.
                    let mmu_pte = mmu.terminal_flags(level, flags | ARCH_MMU_FLAG_PERM_USER);
                    expect_eq!(mmu_pte, pte);

                    // Query round-trip omits ARCH_MMU_FLAG_PERM_USER and preserves exact flags.
                    let round_trip = npt.pt_flags_to_mmu_flags(pte, level);
                    expect_eq!(0, round_trip & ARCH_MMU_FLAG_PERM_USER);
                    expect_eq!(perm | cache_expected, round_trip);
                }
            }
        }

        // Splitting 2 MiB large pages clears `PS`, relocates `LARGE_PAT` -> `PTE_PAT`, preserves
        // `U/S`/`RW`/`NX`, keeps `G` clear, and round-trips cleanly at `PtL`.
        for (cache_flag, expect_pat) in [
            (ARCH_MMU_FLAG_WRITE_COMBINING, true),
            (ARCH_MMU_FLAG_CACHED, false),
            (ARCH_MMU_FLAG_UNCACHED, false),
        ] {
            let expected = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | cache_flag;
            let large = npt.terminal_flags(PageTableLevel::PdL, expected) | X86_MMU_PG_PS;
            expect_eq!(expect_pat, (large & X86_MMU_PG_LARGE_PAT) != 0);
            let split = npt.split_flags(PageTableLevel::PdL, large);
            expect_eq!(0u64, split & X86_MMU_PG_LARGE_PAT);
            expect_eq!(expect_pat, (split & X86_MMU_PG_PTE_PAT) != 0);
            expect_true!((split & X86_MMU_PG_U) != 0);
            expect_true!((split & X86_MMU_PG_RW) != 0);
            expect_true!((split & X86_MMU_PG_NX) != 0);
            expect_eq!(0u64, split & X86_MMU_PG_G);
            expect_eq!(expected, npt.pt_flags_to_mmu_flags(split, PageTableLevel::PtL));
        }

        // Splitting a 1 GiB huge page keeps PS and LARGE_PAT intact for child 2 MiB entries.
        let huge_wc = npt.terminal_flags(
            PageTableLevel::PdpL,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_WRITE_COMBINING,
        ) | X86_MMU_PG_PS;
        let split_2m = npt.split_flags(PageTableLevel::PdpL, huge_wc);
        expect_eq!(huge_wc, split_2m);
    }

    /// Verifies `PageTable` (`Npt`) lifecycle, dispatch, map, harvest, split, query, and unmap.
    #[test]
    fn npt_page_table_map_split_query_unmap() {
        // Exercises `PageTable::init(PageTableKind::Npt, ...)` union dispatch, role accessors,
        // `map_pages`, `map_pages_contiguous`, `protect_pages` (non-splitting and splitting),
        // `harvest_accessed`, `query_vaddr`, high GPAs, `unmap_pages`, `destroy`, and `PinnedDrop`
        // on all x86-64 hosts.
        const LARGE_VADDR: VAddr = VAddr(1usize << PD_SHIFT);
        const LARGE_PADDR: PAddr = PAddr(2usize << PD_SHIFT);
        const LARGE_PAGES: usize = NO_OF_PT_ENTRIES;
        const SINGLE_VADDR: VAddr = VAddr(3usize << PD_SHIFT);
        const HUGE_VADDR: VAddr = VAddr(1usize << PDP_SHIFT);
        const HUGE_PADDR: PAddr = PAddr(2usize << PDP_SHIFT);
        const HUGE_PAGES: usize = (1usize << PDP_SHIFT) / page::SIZE;
        // Straddles the 128 TiB boundary (`0x0000_8000_0000_0000`) into `[128 TiB, 256 TiB)`.
        const HIGH_GPA_VADDR: VAddr = VAddr((1usize << (MMU_GUEST_SIZE_SHIFT - 1)) - page::SIZE);
        const TEST_SIZE: usize = 1usize << MMU_GUEST_SIZE_SHIFT;

        let expect_npt_walk =
            subtest!(|entries: &[u64],
                      expected_pa: PAddr,
                      expect_rw: bool,
                      expect_nx: bool,
                      expected_pat: u64,
                      expect_unaccessed: bool| {
                assert_true!((2..=4).contains(&entries.len()));
                let leaf_idx = entries.len() - 1;
                for &entry in &entries[..leaf_idx] {
                    assert_true!((entry & X86_MMU_PG_P) != 0);
                    expect_true!((entry & X86_MMU_PG_U) != 0);
                    expect_true!((entry & X86_MMU_PG_RW) != 0);
                    assert_eq!(0u64, entry & X86_MMU_PG_PS);
                    expect_eq!(0u64, entry & X86_MMU_PG_G);
                    if expect_unaccessed {
                        expect_eq!(0u64, entry & X86_MMU_PG_A);
                    }
                }
                let leaf = entries[leaf_idx];
                let (is_large, frame_mask, pat_mask) = match entries.len() {
                    2 => (true, X86_HUGE_PAGE_FRAME, X86_MMU_LARGE_PAT_MASK),
                    3 => (true, X86_LARGE_PAGE_FRAME, X86_MMU_LARGE_PAT_MASK),
                    _ => (false, X86_PG_FRAME, X86_MMU_PTE_PAT_MASK),
                };
                expect_true!((leaf & X86_MMU_PG_P) != 0);
                expect_true!((leaf & X86_MMU_PG_U) != 0);
                expect_eq!(0u64, leaf & X86_MMU_PG_G);
                if is_large {
                    expect_true!((leaf & X86_MMU_PG_PS) != 0);
                }
                expect_eq!(expect_rw, (leaf & X86_MMU_PG_RW) != 0);
                expect_eq!(expect_nx, (leaf & X86_MMU_PG_NX) != 0);
                if expect_unaccessed {
                    expect_eq!(0u64, leaf & X86_MMU_PG_A);
                }
                expect_eq!(expected_pa.0 as u64, leaf & frame_mask);
                expect_eq!(expected_pat, leaf & pat_mask);
            });

        // Verifies non-canonical unsigned 48-bit GPAs straddling 128 TiB work end-to-end on both
        // `NptPolicy` and `EptPolicy`.
        let verify_high_gpa = subtest!(|kind: PageTableKind, pa_a: PAddr, pa_b: PAddr| {
            // SAFETY: `test_paf` is `None` (uses default PMM page allocator).
            stack_pin_init!(let guest_pt = unsafe { PageTable::init(kind, false, None) });
            match (kind, PageTable::as_ref(&guest_pt)) {
                (PageTableKind::Npt, PageTableRef::Npt(t)) => {
                    // SAFETY: Single-threaded test initialization; `ptr::dangling()` is a valid
                    // non-null aligned pointer to zero-sized `NptPolicy::Context = ()` valid for
                    // `'static`.
                    assert_ok!(unsafe { t.init(ptr::dangling()) });
                }
                (PageTableKind::Ept, PageTableRef::Ept(t)) => {
                    // SAFETY: Same as above for `EptPolicy::Context = ()`.
                    assert_ok!(unsafe { t.init(ptr::dangling()) });
                }
                _ => {
                    assert_true!(false);
                    return false;
                }
            }
            let mut guest_cleanup = zr::defer(|| {
                // SAFETY: `guest_pt` is initialized, non-unified, non-shared, and local/inactive
                // in the booted kernel (CPL 0 after MMU init) with `ARCH_UNMAP_OPTION_NONE` and
                // range `[HIGH_GPA_VADDR, HIGH_GPA_VADDR + 8 KiB)` inside `[0, TEST_SIZE)`.
                unsafe {
                    let _ = guest_pt.unmap_pages(HIGH_GPA_VADDR, 2, ARCH_UNMAP_OPTION_NONE);
                    guest_pt.destroy(VAddr(0), TEST_SIZE);
                }
            });
            let rw_cached =
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
            // SAFETY: `guest_pt` is initialized, non-unified, and local/inactive in the booted
            // kernel (CPL 0 after MMU init); `pa_a` and `pa_b` are valid PMM pages owned by this
            // test; and `[HIGH_GPA_VADDR, HIGH_GPA_VADDR + 8 KiB)` lies within `[0, TEST_SIZE)`.
            assert_ok!(unsafe {
                guest_pt.map_pages(
                    HIGH_GPA_VADDR,
                    &[pa_a, pa_b],
                    rw_cached,
                    ExistingEntryAction::Error,
                )
            });
            for (offset_pages, expected_pa) in [(0usize, pa_a), (1usize, pa_b)] {
                let va = VAddr(HIGH_GPA_VADDR.0 + offset_pages * page::SIZE);
                // SAFETY: `guest_pt` is initialized, non-unified, and `va` is in `[0, TEST_SIZE)`.
                let (got_pa, got_flags) = unwrap_ok!(unsafe { query_pt(&guest_pt, va) });
                expect_eq!(expected_pa.0, got_pa.0);
                expect_eq!(rw_cached, got_flags);
            }
            let get_inv = || match kind {
                PageTableKind::Npt => NPT_TLB_INVALIDATIONS.sum_across_all_cpus(),
                PageTableKind::Ept => EPT_TLB_INVALIDATIONS.sum_across_all_cpus(),
                PageTableKind::Mmu => 0,
            };
            let inv_before = get_inv();
            // SAFETY: `guest_pt` is initialized, non-unified, and local/inactive in the booted
            // kernel (CPL 0 after MMU init); `[HIGH_GPA_VADDR, HIGH_GPA_VADDR + 8 KiB)` is in
            // `[0, TEST_SIZE)`; and `ARCH_UNMAP_OPTION_NONE` does not harvest.
            assert_ok!(unsafe { guest_pt.unmap_pages(HIGH_GPA_VADDR, 2, ARCH_UNMAP_OPTION_NONE) });
            expect_true!(get_inv() > inv_before);
            // SAFETY: `guest_pt` is initialized, non-unified, and address is in `[0, TEST_SIZE)`.
            expect_err!(
                unsafe { guest_pt.query_vaddr(VAddr(HIGH_GPA_VADDR.0 + page::SIZE), None, None) },
                Status::NOT_FOUND
            );
            guest_cleanup.cancel();
            // SAFETY: Local inactive non-shared non-unified guest `PageTable` with all mappings
            // unmapped above; destroyed once before `PinnedDrop::drop`.
            unsafe { guest_pt.destroy(VAddr(0), TEST_SIZE) };
        });

        // Back `SINGLE_VADDR` with a pinned `VmObjectPaged` page (owned by a VMO in
        // `VmPageState::OBJECT` state) so `harvest_accessed` on `PtL` upholds its safety contract.
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page::SIZE as u64));
        assert_ok!(vmo.commit_range_pinned(0, page::SIZE as u64, false));
        let _unpin_vmo = zr::defer(|| vmo.unpin(0, page::SIZE as u64));
        let pa = unwrap_ok!(vmo.lookup_contiguous(0, page::SIZE as u64));

        let (vm_page2, pa2) = unwrap_ok!(pmm::alloc_page(0));
        let _free_vm_page2 = zr::defer(|| {
            // SAFETY: `vm_page2` was freshly allocated by `pmm::alloc_page` (valid, non-loaned,
            // exclusively owned by this test, not in any page queue), is unmapped before this
            // defer runs in LIFO drop order, and is freed once here.
            unsafe { pmm::free_page(vm_page2) };
        });

        // SAFETY: `test_paf` is `None` (uses default PMM page allocator).
        stack_pin_init!(let pt = unsafe { PageTable::init(PageTableKind::Npt, false, None) });
        expect_true!(matches!(PageTable::as_ref(&pt), PageTableRef::Npt(_)));
        expect_true!(pt.as_mmu().is_none());
        expect_false!(pt.is_shared());
        expect_false!(pt.is_restricted());
        expect_false!(pt.is_unified());

        let PageTableRef::Npt(npt) = PageTable::as_ref(&pt) else {
            assert_true!(false);
            return false;
        };
        // SAFETY: Single-threaded test initialization; `ptr::dangling()` is a valid non-null
        // aligned pointer to zero-sized `NptPolicy::Context = ()` valid for `'static`.
        assert_ok!(unsafe { npt.init(ptr::dangling()) });
        expect_true!(pt.phys().0 != 0);
        let mut cleanup = zr::defer(|| {
            // SAFETY: `pt` is initialized, non-unified, non-shared, and local/inactive with no
            // concurrent operations and no unified page tables referencing it; none of the
            // `count * page::SIZE` products overflow `usize`; all three ranges lie within
            // `[0, TEST_SIZE)` (`[0, 1 << MMU_GUEST_SIZE_SHIFT)`); `ARCH_UNMAP_OPTION_NONE` does
            // not set `ARCH_UNMAP_OPTION_HARVEST`; executing in the booted kernel at CPL 0 after
            // `feature::early_init_percpu` and `mmu::early_init` satisfies
            // `NptPolicy::tlb_invalidate`; and `pt.destroy` runs at most once exclusively after
            // all mappings are unmapped.
            unsafe {
                let _ = pt.unmap_pages(LARGE_VADDR, LARGE_PAGES, ARCH_UNMAP_OPTION_NONE);
                let _ = pt.unmap_pages(SINGLE_VADDR, 1, ARCH_UNMAP_OPTION_NONE);
                let _ = pt.unmap_pages(HUGE_VADDR, HUGE_PAGES, ARCH_UNMAP_OPTION_NONE);
                pt.destroy(VAddr(0), TEST_SIZE);
            }
        });

        // Map a 4 KiB page and inspect every hardware PTE level for mandatory U/S and no G.
        let single_flags = ARCH_MMU_FLAG_PERM_READ
            | ARCH_MMU_FLAG_PERM_WRITE
            | ARCH_MMU_FLAG_PERM_EXECUTE
            | ARCH_MMU_FLAG_UNCACHED;
        let ro_cached = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_CACHED;
        let rw_cached = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `pa` is a valid pinned VMO page; `1 * page::SIZE` does not
        // overflow; and `[SINGLE_VADDR, SINGLE_VADDR + 4 KiB)` lies within `[0, TEST_SIZE)`.
        assert_ok!(unsafe {
            pt.map_pages(SINGLE_VADDR, &[pa], single_flags, ExistingEntryAction::Error)
        });

        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        let entries = unwrap_some!(unsafe { walk_pt::<4>(&pt, SINGLE_VADDR) });
        expect_true!(expect_npt_walk(
            &entries,
            pa,
            /*expect_rw=*/ true,
            /*expect_nx=*/ false,
            X86_MMU_PTE_PAT_UNCACHABLE,
            /*expect_unaccessed=*/ false,
        ));

        // Verify query round-trip omits ARCH_MMU_FLAG_PERM_USER.
        // SAFETY: `pt` is initialized, non-unified, and `SINGLE_VADDR` is in `[0, TEST_SIZE)`.
        let (q_pa, q_flags) = unwrap_ok!(unsafe { query_pt(&pt, SINGLE_VADDR) });
        expect_eq!(pa.0, q_pa.0);
        expect_eq!(single_flags, q_flags);

        // Exercise `harvest_accessed` at `PtL`: clearing `X86_MMU_PG_A` must preserve `U/S`,
        // permissions, and PAT bits while keeping `G` clear and bumping `NPT_TLB_INVALIDATIONS`.
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        assert_true!(unsafe { mark_pt_accessed::<4>(&pt, SINGLE_VADDR) });
        let inv_before_pt_harvest = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `[SINGLE_VADDR, SINGLE_VADDR + 4 KiB)` is in `[0, TEST_SIZE)`
        // and its 4 KiB `PtL` leaf is backed by pinned `vmo` in `VmPageState::OBJECT` state.
        assert_ok!(unsafe {
            pt.harvest_accessed(
                SINGLE_VADDR,
                1,
                NonTerminalAction::FreeUnaccessed,
                TerminalAction::UpdateAgeAndHarvest,
            )
        });
        expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_pt_harvest);
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        let harvested_pt = unwrap_some!(unsafe { walk_pt::<4>(&pt, SINGLE_VADDR) });
        expect_true!(expect_npt_walk(
            &harvested_pt,
            pa,
            /*expect_rw=*/ true,
            /*expect_nx=*/ false,
            X86_MMU_PTE_PAT_UNCACHABLE,
            /*expect_unaccessed=*/ true,
        ));

        // Exercise non-splitting 4 KiB `protect_pages` through `PageTable` dispatch.
        let inv_before_pt_protect = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `[SINGLE_VADDR, SINGLE_VADDR + 4 KiB)` is in `[0, TEST_SIZE)`.
        assert_ok!(unsafe { pt.protect_pages(SINGLE_VADDR, 1, ro_cached) });
        expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_pt_protect);
        // SAFETY: `pt` is initialized, non-unified, and `SINGLE_VADDR` is in `[0, TEST_SIZE)`.
        let (q_pa2, q_flags2) = unwrap_ok!(unsafe { query_pt(&pt, SINGLE_VADDR) });
        expect_eq!(pa.0, q_pa2.0);
        expect_eq!(ro_cached, q_flags2);
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        let protected_pt = unwrap_some!(unsafe { walk_pt::<4>(&pt, SINGLE_VADDR) });
        expect_true!(expect_npt_walk(
            &protected_pt,
            pa,
            /*expect_rw=*/ false,
            /*expect_nx=*/ true,
            X86_MMU_PTE_PAT_WRITEBACK,
            /*expect_unaccessed=*/ false,
        ));

        for kind in [PageTableKind::Npt, PageTableKind::Ept] {
            expect_true!(verify_high_gpa(kind, pa, pa2));
        }

        // Map a 2 MiB write-combining large page on unowned synthetic `LARGE_PADDR`, harvest its
        // `PdL` accessed bit, then split it via `protect_pages` on page 0.
        let wc_ro = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_WRITE_COMBINING;
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel (CPL 0
        // after MMU init); `[LARGE_VADDR, LARGE_VADDR + 2 MiB)` lies within `[0, TEST_SIZE)`.
        // Per `X86PageTable::map_pages_contiguous`'s inactive-table contract, `LARGE_PADDR` is an
        // unowned synthetic 2 MiB-aligned `check_paddr`-valid physical address on a local `pt`
        // never loaded into hardware (`CR3`/`EPTP`/`VMCB.n_cr3`), with `harvest_accessed` below
        // run only while it is a `PdL` leaf (no 4-KiB `PtL` harvesting) and unmapped solely with
        // `ARCH_UNMAP_OPTION_NONE` after splitting to `PtL`.
        assert_ok!(unsafe {
            pt.map_pages_contiguous(LARGE_VADDR, LARGE_PADDR, LARGE_PAGES, wc_ro)
        });

        // Exercise `harvest_accessed` at `PdL` (2 MiB large page; large-page harvesting rewrites
        // the `PdL` PTE directly without invoking `PageQueues::mark_accessed` on `LARGE_PADDR`).
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        assert_true!(unsafe { mark_pt_accessed::<3>(&pt, LARGE_VADDR) });
        let inv_before_pd_harvest = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `[LARGE_VADDR, LARGE_VADDR + 2 MiB)` is a 2 MiB `PdL` leaf in
        // `[0, TEST_SIZE)` with no 4-KiB `PtL` leaf mappings, satisfying
        // `X86PageTable::harvest_accessed`'s contract.
        assert_ok!(unsafe {
            pt.harvest_accessed(
                LARGE_VADDR,
                LARGE_PAGES,
                NonTerminalAction::FreeUnaccessed,
                TerminalAction::UpdateAgeAndHarvest,
            )
        });
        expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_pd_harvest);
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        let harvested_pd = unwrap_some!(unsafe { walk_pt::<3>(&pt, LARGE_VADDR) });
        expect_true!(expect_npt_walk(
            &harvested_pd,
            LARGE_PADDR,
            /*expect_rw=*/ false,
            /*expect_nx=*/ true,
            X86_MMU_LARGE_PAT_WRITE_COMBINING,
            /*expect_unaccessed=*/ true,
        ));

        let inv_before_split = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `[LARGE_VADDR, LARGE_VADDR + 4 KiB)` is in `[0, TEST_SIZE)`.
        assert_ok!(unsafe { pt.protect_pages(LARGE_VADDR, 1, rw_cached) });
        expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_split);

        // Page 0 has the updated RW+cached flags; untouched pages (including even index `2`)
        // retain WC+RO after PAT split without corrupting physical address bit 12
        // (`X86_MMU_PG_LARGE_PAT`).
        for &idx in &[0usize, 1, 2, 255, LARGE_PAGES - 1] {
            let va = VAddr(LARGE_VADDR.0 + idx * page::SIZE);
            let expected_pa = PAddr(LARGE_PADDR.0 + idx * page::SIZE);
            let expected_flags = if idx == 0 { rw_cached } else { wc_ro };
            // SAFETY: `pt` is initialized, non-unified, and `va` is in `[0, TEST_SIZE)`.
            let (got_pa, got_flags) = unwrap_ok!(unsafe { query_pt(&pt, va) });
            expect_eq!(expected_pa.0, got_pa.0);
            expect_eq!(expected_flags, got_flags);
        }

        // Directly inspect the split 4 KiB PTE at untouched even index `2` (bit 12 == 0 in
        // `even_pa`) to verify `X86_MMU_PG_LARGE_PAT` (bit 12) was cleared and relocated to
        // `X86_MMU_PG_PTE_PAT`, `X86_MMU_PG_U` is preserved on every level, and `X86_MMU_PG_G` is
        // clear.
        let even_va = VAddr(LARGE_VADDR.0 + 2 * page::SIZE);
        let even_pa = PAddr(LARGE_PADDR.0 + 2 * page::SIZE);
        assert_eq!(0u64, even_pa.0 as u64 & X86_MMU_PG_LARGE_PAT);
        // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local, and
        // inactive with no concurrent walker or mutator.
        let split_entries = unwrap_some!(unsafe { walk_pt::<4>(&pt, even_va) });
        expect_true!(expect_npt_walk(
            &split_entries,
            even_pa,
            /*expect_rw=*/ false,
            /*expect_nx=*/ true,
            X86_MMU_PTE_PAT_WRITE_COMBINING,
            /*expect_unaccessed=*/ false,
        ));

        // Exercise 1 GiB (`PdpL`) huge-page mapping, splitting (`PdpL -> PdL -> PtL`), querying,
        // and unmapping when the CPU supports 1 GiB pages.
        if supports_huge_pages() {
            // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
            // (CPL 0 after MMU init); `[HUGE_VADDR, HUGE_VADDR + 1 GiB)` lies within
            // `[0, TEST_SIZE)`. Per `X86PageTable::map_pages_contiguous`'s inactive-table
            // contract, `HUGE_PADDR` is an unowned synthetic 1 GiB-aligned `check_paddr`-valid
            // physical address on a local `pt` never loaded into hardware
            // (`CR3`/`EPTP`/`VMCB.n_cr3`), never passed to 4-KiB `PtL` `harvest_accessed`, and
            // unmapped solely with `ARCH_UNMAP_OPTION_NONE`.
            assert_ok!(unsafe {
                pt.map_pages_contiguous(HUGE_VADDR, HUGE_PADDR, HUGE_PAGES, wc_ro)
            });

            // Verify raw `PdpL` huge-page PTE flags before splitting.
            // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local,
            // and inactive with no concurrent walker or mutator.
            let huge_entries = unwrap_some!(unsafe { walk_pt::<2>(&pt, HUGE_VADDR) });
            expect_true!(expect_npt_walk(
                &huge_entries,
                HUGE_PADDR,
                /*expect_rw=*/ false,
                /*expect_nx=*/ true,
                X86_MMU_LARGE_PAT_WRITE_COMBINING,
                /*expect_unaccessed=*/ false,
            ));

            // Query an interior offset inside the 1 GiB huge page.
            let huge_inner_off = (2usize << PD_SHIFT) + 2 * page::SIZE;
            // SAFETY: `pt` is initialized, non-unified, and address is in `[0, TEST_SIZE)`.
            let (got_pa, got_flags) =
                unwrap_ok!(unsafe { query_pt(&pt, VAddr(HUGE_VADDR.0 + huge_inner_off)) });
            expect_eq!(HUGE_PADDR.0 + huge_inner_off, got_pa.0);
            expect_eq!(wc_ro, got_flags);

            // Split the 1 GiB `PdpL` entry into 512 2 MiB `PdL` entries by protecting the first
            // 2 MiB slice.
            let inv_before_huge_split = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
            // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
            // (CPL 0 after MMU init); `[HUGE_VADDR, HUGE_VADDR + 2 MiB)` is in `[0, TEST_SIZE)`.
            assert_ok!(unsafe { pt.protect_pages(HUGE_VADDR, LARGE_PAGES, rw_cached) });
            expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_huge_split);

            // Inspect the split `PdpL` entry (now non-large) and child `PdL` entries `0` and `2`.
            let pd2_vaddr = VAddr(HUGE_VADDR.0 + (2usize << PD_SHIFT));
            let pd2_paddr = PAddr(HUGE_PADDR.0 + (2usize << PD_SHIFT));
            // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local,
            // and inactive with no concurrent walker or mutator.
            let split_pd0 = unwrap_some!(unsafe { walk_pt::<3>(&pt, HUGE_VADDR) });
            // SAFETY: `pt` is initialized (non-zero `phys()`), non-destroyed, non-unified, local,
            // and inactive with no concurrent walker or mutator.
            let split_pd2 = unwrap_some!(unsafe { walk_pt::<3>(&pt, pd2_vaddr) });
            expect_true!(expect_npt_walk(
                &split_pd0,
                HUGE_PADDR,
                /*expect_rw=*/ true,
                /*expect_nx=*/ true,
                X86_MMU_LARGE_PAT_WRITEBACK,
                /*expect_unaccessed=*/ false,
            ));
            expect_true!(expect_npt_walk(
                &split_pd2,
                pd2_paddr,
                /*expect_rw=*/ false,
                /*expect_nx=*/ true,
                X86_MMU_LARGE_PAT_WRITE_COMBINING,
                /*expect_unaccessed=*/ false,
            ));

            // Split child `PdL` index `2` down to 4 KiB (`PtL`) and query across slices.
            // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
            // (CPL 0 after MMU init); `[pd2_vaddr, pd2_vaddr + 4 KiB)` is in `[0, TEST_SIZE)`.
            assert_ok!(unsafe { pt.protect_pages(pd2_vaddr, 1, rw_cached) });
            for (off, expected_flags) in [
                (0usize, rw_cached),
                (2usize << PD_SHIFT, rw_cached),
                (huge_inner_off, wc_ro),
                ((NO_OF_PT_ENTRIES - 1) << PD_SHIFT, wc_ro),
            ] {
                // SAFETY: `pt` is initialized, non-unified, and address is in `[0, TEST_SIZE)`.
                let (got_pa, got_flags) =
                    unwrap_ok!(unsafe { query_pt(&pt, VAddr(HUGE_VADDR.0 + off)) });
                expect_eq!(HUGE_PADDR.0 + off, got_pa.0);
                expect_eq!(expected_flags, got_flags);
            }

            // Unmap the entire 1 GiB range and verify invalidation count increment and `NOT_FOUND`.
            let inv_before_huge_unmap = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
            // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
            // (CPL 0 after MMU init); `[HUGE_VADDR, HUGE_VADDR + 1 GiB)` is in `[0, TEST_SIZE)`;
            // and `ARCH_UNMAP_OPTION_NONE` does not harvest.
            assert_ok!(unsafe { pt.unmap_pages(HUGE_VADDR, HUGE_PAGES, ARCH_UNMAP_OPTION_NONE) });
            expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_huge_unmap);
            // SAFETY: `pt` is initialized, non-unified, and `HUGE_VADDR` is in `[0, TEST_SIZE)`.
            expect_err!(unsafe { pt.query_vaddr(HUGE_VADDR, None, None) }, Status::NOT_FOUND);
            // SAFETY: `pt` is initialized, non-unified, and address is in `[0, TEST_SIZE)`.
            expect_err!(
                unsafe { pt.query_vaddr(VAddr(HUGE_VADDR.0 + huge_inner_off), None, None) },
                Status::NOT_FOUND
            );
        }

        // Unmap both ranges, verify NPT invalidations increment and queries fail with NOT_FOUND.
        let inv_before_unmap = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); both ranges lie within `[0, TEST_SIZE)`; and
        // `ARCH_UNMAP_OPTION_NONE` does not harvest.
        assert_ok!(unsafe { pt.unmap_pages(LARGE_VADDR, LARGE_PAGES, ARCH_UNMAP_OPTION_NONE) });
        // SAFETY: Same as above for `[SINGLE_VADDR, SINGLE_VADDR + 4 KiB)`.
        assert_ok!(unsafe { pt.unmap_pages(SINGLE_VADDR, 1, ARCH_UNMAP_OPTION_NONE) });
        expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > inv_before_unmap);

        // SAFETY: `pt` is initialized, non-unified, and `LARGE_VADDR` is in `[0, TEST_SIZE)`.
        expect_err!(unsafe { pt.query_vaddr(LARGE_VADDR, None, None) }, Status::NOT_FOUND);
        // SAFETY: `pt` is initialized, non-unified, and `SINGLE_VADDR` is in `[0, TEST_SIZE)`.
        expect_err!(unsafe { pt.query_vaddr(SINGLE_VADDR, None, None) }, Status::NOT_FOUND);

        cleanup.cancel();
        // SAFETY: Local inactive non-shared non-unified `PageTable` with no concurrent operations,
        // no unified references, and all mappings unmapped above; destroyed once here before
        // `PinnedDrop::drop` runs on `pt` as this scope exits.
        unsafe { pt.destroy(VAddr(0), TEST_SIZE) };
    }

    /// Verifies `guest_page_table_kind` and `ARCH_ASPACE_FLAG_GUEST` page-table selection.
    #[test]
    fn guest_aspace_page_table_kind_selection() {
        for (vmx, svm, svm_np, expected) in [
            (false, false, false, PageTableKind::Ept),
            (false, false, true, PageTableKind::Ept),
            (false, true, false, PageTableKind::Ept),
            (false, true, true, PageTableKind::Npt),
            (true, false, false, PageTableKind::Ept),
            (true, false, true, PageTableKind::Ept),
            (true, true, false, PageTableKind::Ept),
            (true, true, true, PageTableKind::Ept),
        ] {
            expect_eq!(expected as u8, guest_page_table_kind(vmx, svm, svm_np) as u8);
        }

        const TEST_GUEST_SIZE: usize = 4 * page::SIZE;
        // SAFETY: `[0, TEST_GUEST_SIZE)` lies within `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for a guest
        // aspace, and `test_paf` is `None`.
        let aspace_init = unsafe {
            X86ArchVmAspace::new_init(VAddr(0), TEST_GUEST_SIZE, ARCH_ASPACE_FLAG_GUEST, None)
        };
        stack_pin_init!(let aspace = aspace_init);
        let mut destroy_aspace = zr::defer(|| {
            // SAFETY: Local inactive standalone guest aspace with no concurrent operations and no
            // unified references; `unmap_aspace` runs first in LIFO drop order if `map` ran.
            let _ = unsafe { aspace.destroy() };
        });

        let expected_kind = host_guest_page_table_kind();
        match expected_kind {
            PageTableKind::Npt => {
                expect_true!(matches!(aspace.pt.as_ref(), PageTableRef::Npt(_)));
                expect_true!(aspace.pt.as_mmu().is_none());
            }
            PageTableKind::Ept => {
                expect_true!(matches!(aspace.pt.as_ref(), PageTableRef::Ept(_)));
                expect_true!(aspace.pt.as_mmu().is_none());
            }
            PageTableKind::Mmu => {
                assert_true!(false);
            }
        }

        // SAFETY: Freshly constructed pinned guest aspace initialized once after `early_init` with
        // no concurrent accesses, kept pinned until `aspace.destroy()` completes.
        assert_ok!(unsafe { aspace.init() });
        expect_true!(aspace.arch_table_phys().0 != 0);

        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _free_vm_page = zr::defer(|| {
            // SAFETY: `vm_page` was freshly allocated by `pmm::alloc_page` (valid, non-loaned,
            // exclusively owned by this test, not in any page queue), is unmapped before this
            // defer runs in LIFO drop order, and is freed once here.
            unsafe { pmm::free_page(vm_page) };
        });
        let mut unmap_aspace = zr::defer(|| {
            // SAFETY: `aspace` is initialized, non-unified, and local/inactive in the booted
            // kernel (CPL 0 after MMU init); `[0, page::SIZE)` lies within `[0, TEST_GUEST_SIZE)`;
            // and `ARCH_UNMAP_OPTION_NONE` does not harvest.
            let _ = unsafe { aspace.unmap(VAddr(0), 1, ARCH_UNMAP_OPTION_NONE) };
        });
        let flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `aspace` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `pa` is a valid PMM page owned by this test; and
        // `[0, page::SIZE)` lies within `[0, TEST_GUEST_SIZE)`.
        assert_ok!(unsafe { aspace.map(VAddr(0), &[pa], flags, ExistingEntryAction::Error) });

        let mut qpa = MaybeUninit::<PAddr>::uninit();
        let mut qfl = MaybeUninit::<ArchMmuFlags>::uninit();
        assert_ok!(aspace.query(VAddr(0), Some(&mut qpa), Some(&mut qfl)));
        // SAFETY: `X86ArchVmAspace::query`'s safety-usable invariant guarantees both
        // out-parameters are initialized on `Ok(())`.
        let (got_pa, got_flags) = unsafe { (qpa.assume_init(), qfl.assume_init()) };
        expect_eq!(pa.0, got_pa.0);
        expect_eq!(flags, got_flags);

        let npt_inv_before_unmap = NPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        let ept_inv_before_unmap = EPT_TLB_INVALIDATIONS.sum_across_all_cpus();
        // SAFETY: `aspace` is initialized, non-unified, and local/inactive in the booted kernel
        // (CPL 0 after MMU init); `[0, page::SIZE)` lies within `[0, TEST_GUEST_SIZE)`; and
        // `ARCH_UNMAP_OPTION_NONE` does not harvest.
        assert_ok!(unsafe { aspace.unmap(VAddr(0), 1, ARCH_UNMAP_OPTION_NONE) });
        unmap_aspace.cancel();
        match expected_kind {
            PageTableKind::Npt => {
                expect_true!(NPT_TLB_INVALIDATIONS.sum_across_all_cpus() > npt_inv_before_unmap);
            }
            PageTableKind::Ept => {
                expect_true!(EPT_TLB_INVALIDATIONS.sum_across_all_cpus() > ept_inv_before_unmap);
            }
            PageTableKind::Mmu => {
                assert_true!(false);
            }
        }

        destroy_aspace.cancel();
        // SAFETY: Local inactive standalone guest aspace with no concurrent operations, no unified
        // references, and all mappings unmapped above.
        expect_ok!(unsafe { aspace.destroy() });
    }

    /// Test policy delegating to [`EptPolicy`] while counting TLB invalidations locally so the
    /// test runs without VMX root operation.
    struct TestEptPolicy(AtomicUsize);

    impl TestEptPolicy {
        fn new() -> Self {
            Self(AtomicUsize::new(0))
        }
        fn tlb_invalidations(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    // SAFETY: Delegates all page-table format invariants to `EptPolicy`, sets
    // `SUPPORTS_UNIFIED = false`, and is never installed into an EPTP/VMCS.
    unsafe impl PageTablePolicy for TestEptPolicy {
        type Context = ();
        type TlbTracker = GuestTlbTracker;
        const SUPPORTS_UNIFIED: bool = false;
        const ACCESSED_DIRTY_FLAGS: PtFlags = EptPolicy::ACCESSED_DIRTY_FLAGS;
        fn new_tlb_tracker(&self, _pt: &X86PageTable<Self>) -> Self::TlbTracker {
            GuestTlbTracker::default()
        }
        fn top_level(&self) -> PageTableLevel {
            EptPolicy.top_level()
        }
        fn allowed_flags(&self, flags: ArchMmuFlags) -> bool {
            EptPolicy.allowed_flags(flags)
        }
        fn check_paddr(&self, paddr: PAddr) -> bool {
            EptPolicy.check_paddr(paddr)
        }
        fn check_vaddr(&self, vaddr: VAddr) -> bool {
            EptPolicy.check_vaddr(vaddr)
        }
        fn supports_page_size(&self, level: PageTableLevel) -> bool {
            EptPolicy.supports_page_size(level)
        }
        fn intermediate_flags(&self) -> IntermediatePtFlags {
            EptPolicy.intermediate_flags()
        }
        fn terminal_flags(&self, level: PageTableLevel, flags: ArchMmuFlags) -> PtFlags {
            EptPolicy.terminal_flags(level, flags)
        }
        fn split_flags(&self, level: PageTableLevel, flags: PtFlags) -> PtFlags {
            EptPolicy.split_flags(level, flags)
        }
        /// # Safety
        ///
        /// Preconditions match [`PageTablePolicy::tlb_invalidate`].
        unsafe fn tlb_invalidate(
            &self,
            _pt: &X86PageTable<Self>,
            _token: &LockToken<'_, X86PageTableLockClass<Self>>,
            pending: &Self::TlbTracker,
        ) {
            if pending.is_pending() {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn pt_flags_to_mmu_flags(&self, flags: PtFlags, level: PageTableLevel) -> ArchMmuFlags {
            EptPolicy.pt_flags_to_mmu_flags(flags, level)
        }
    }

    /// Walks the 4-level page table rooted at `pml4` and returns the leaf PTE pointer for `va`.
    ///
    /// # Safety
    ///
    /// `pml4` and every present non-leaf table along `va` must be live, non-large physmap tables.
    unsafe fn leaf_pte(pml4: *const AtomicU64, va: usize) -> Option<*const AtomicU64> {
        let va64 = va as u64;
        let offsets = [
            bits_shift(va64, 47, 39) as usize,
            bits_shift(va64, 38, 30) as usize,
            bits_shift(va64, 29, 21) as usize,
            bits_shift(va64, 20, 12) as usize,
        ];
        let mut table = pml4;
        for &index in &offsets[..3] {
            // SAFETY: Caller guarantees `table` is a live 512-entry physmap table (`index < 512`).
            let pte = unsafe { (*table.add(index)).load(Ordering::Acquire) };
            if (pte & X86_MMU_PG_P) == 0 {
                return None;
            }
            table = paddr_to_physmap_ptr(PAddr((pte & X86_PG_FRAME) as usize));
        }
        // SAFETY: Caller guarantees `table` is a live 512-entry physmap leaf table
        // (`offsets[3] < 512`).
        Some(unsafe { table.add(offsets[3]) })
    }

    /// ept noop upgrade avoids tlb invalidation
    #[test]
    fn ept_noop_upgrade_avoids_tlb_invalidation() {
        // Verify that `update_entry` masks EPT accessed/dirty bits (bits 8-9) rather than regular
        // MMU accessed/dirty bits (bits 5-6), which overlap `X86_EPT_WB` (bit 5).
        const TEST_SIZE: usize = 4 * page::SIZE;
        const TEST_ADDR: VAddr = VAddr(page::SIZE);
        const RW_CACHED: ArchMmuFlags =
            ARCH_MMU_FLAG_CACHED | ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE;
        const RW_UNCACHED: ArchMmuFlags =
            ARCH_MMU_FLAG_UNCACHED | ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE;

        // SAFETY: `test_paf` is `None` (default PMM allocator).
        stack_pin_init!(let pt = unsafe { X86PageTable::new_init(TestEptPolicy::new(), None) });
        // SAFETY: Single-threaded test; `ptr::dangling()` is valid for ZST `Context = ()`.
        assert_ok!(unsafe { pt.init(ptr::dangling()) });
        // SAFETY: LIFO defer drops `unmap_page` before destroying `pt`.
        let _destroy_pt = zr::defer(|| unsafe { pt.destroy(VAddr(0), TEST_SIZE) });

        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        // SAFETY: `vm_page` is exclusively owned and unmapped before this defer runs.
        let _free_page = zr::defer(|| unsafe { pmm::free_page(vm_page) });

        // SAFETY: Local non-unified test table; `pa` is owned and `TEST_ADDR` is in bounds.
        assert_ok!(unsafe {
            pt.map_pages(TEST_ADDR, &[pa], RW_CACHED, ExistingEntryAction::Error)
        });
        let mut unmap_page = zr::defer(|| {
            // SAFETY: Local non-unified test table; `ENLARGE` does not harvest accessed bits.
            let _ = unsafe { pt.unmap_pages(TEST_ADDR, 1, ARCH_UNMAP_OPTION_ENLARGE) };
        });
        expect_eq!(0usize, pt.policy().tlb_invalidations());

        // Confirm the cached leaf entry sets `X86_EPT_WB` (which includes bit 5 / `X86_MMU_PG_A`).
        // SAFETY: Single 4 KiB mapping at `TEST_ADDR` with no concurrent modifications.
        let leaf = unwrap_some!(unsafe { leaf_pte(pt.virt(), TEST_ADDR.0) });
        // SAFETY: `leaf` points to the live leaf PTE in `pt` with exclusive test access.
        let leaf_val = unsafe { (*leaf).load(Ordering::Relaxed) };
        expect_eq!(X86_EPT_WB, leaf_val & X86_EPT_MEMORY_TYPE_MASK);

        // Upgrading an already-mapped cached EPT entry with identical flags must be a no-op.
        // SAFETY: Same local table and in-bounds `TEST_ADDR` preconditions as initial map.
        expect_ok!(unsafe {
            pt.map_pages(TEST_ADDR, &[pa], RW_CACHED, ExistingEntryAction::Upgrade)
        });
        expect_eq!(0usize, pt.policy().tlb_invalidations());

        // Hardware EPT accessed/dirty bits must also be ignored by the no-op check.
        // SAFETY: `leaf` points to the live leaf PTE in `pt` with exclusive test access.
        unsafe { (*leaf).fetch_or(X86_EPT_A | X86_EPT_D, Ordering::Relaxed) };
        // SAFETY: Same local table and in-bounds `TEST_ADDR` preconditions as initial map.
        expect_ok!(unsafe {
            pt.map_pages(TEST_ADDR, &[pa], RW_CACHED, ExistingEntryAction::Upgrade)
        });
        expect_eq!(0usize, pt.policy().tlb_invalidations());

        // Changing the EPT memory type (WB <-> UC, which toggles bit 5) must still invalidate.
        // SAFETY: `TEST_ADDR` is mapped in bounds on this local non-unified test table.
        expect_ok!(unsafe { pt.protect_pages(TEST_ADDR, 1, RW_UNCACHED) });
        expect_eq!(1usize, pt.policy().tlb_invalidations());
        // SAFETY: `TEST_ADDR` is mapped in bounds on this local non-unified test table.
        expect_ok!(unsafe { pt.protect_pages(TEST_ADDR, 1, RW_CACHED) });
        expect_eq!(2usize, pt.policy().tlb_invalidations());

        // SAFETY: Local non-unified test table; `ENLARGE` does not harvest accessed bits.
        expect_ok!(unsafe { pt.unmap_pages(TEST_ADDR, 1, ARCH_UNMAP_OPTION_ENLARGE) });
        unmap_page.cancel();
    }

    /// Kernel `map_pages` OOM rollback broadcasts a shootdown when unlinking an intermediate table.
    #[test]
    fn kernel_map_oom_rollback_broadcasts_shootdown() {
        static OOM_ALLOC_BUDGET: AtomicU32 = AtomicU32::new(u32::MAX);

        /// Budgeted PMM allocator for testing `map_pages` OOM rollback after intermediate table
        /// allocation.
        ///
        /// # Safety
        ///
        /// `p` and `pa` must be valid, non-null, aligned, non-overlapping pointers writable by
        /// this callback.
        unsafe extern "C" fn budget_alloc_page(
            alloc_flags: u32,
            p: *mut *mut VmPage,
            pa: *mut PAddr,
        ) -> Result<(), Status> {
            // Relaxed suffices: single-threaded unit test drives allocations sequentially.
            let remaining = OOM_ALLOC_BUDGET.load(Ordering::Relaxed);
            if remaining == 0 {
                return Err(Status::NO_MEMORY);
            }
            if remaining != u32::MAX {
                OOM_ALLOC_BUDGET.store(remaining - 1, Ordering::Relaxed);
            }
            let (page, paddr) = pmm::alloc_page(alloc_flags)?;
            // SAFETY: Caller guarantees `p` and `pa` are valid, aligned, non-overlapping output
            // slots.
            unsafe {
                p.write(page.as_raw());
                pa.write(paddr);
            }
            Ok(())
        }

        const KERNEL_TEST_BASE: VAddr = VAddr(0xffff_8000_0000_0000);
        const KERNEL_TEST_SIZE: usize = 1usize << PML4_SHIFT;
        const VADDR_PDP0_FAIL: VAddr = KERNEL_TEST_BASE;
        const VADDR_PDP1_ANCHOR: VAddr = VAddr(KERNEL_TEST_BASE.0 + (1usize << PDP_SHIFT));

        // Relaxed suffices: single-threaded unit test resets budget before allocations.
        OOM_ALLOC_BUDGET.store(u32::MAX, Ordering::Relaxed);
        let _reset_budget = zr::defer(|| {
            // Relaxed suffices: single-threaded unit test teardown.
            OOM_ALLOC_BUDGET.store(u32::MAX, Ordering::Relaxed);
        });

        let (page_anchor, pa_anchor) = unwrap_ok!(pmm::alloc_page(0));
        let _free_anchor = zr::defer(|| {
            // SAFETY: `page_anchor` was allocated by `pmm::alloc_page` (non-loaned, not in any
            // queue), exclusively owned by this test, unmapped before this defer runs, and freed
            // once here.
            unsafe { pmm::free_page(page_anchor) };
        });
        let (page_fail, pa_fail) = unwrap_ok!(pmm::alloc_page(0));
        let _free_fail = zr::defer(|| {
            // SAFETY: Same as `page_anchor` for `page_fail`.
            unsafe { pmm::free_page(page_fail) };
        });

        // SAFETY: `[KERNEL_TEST_BASE, KERNEL_TEST_BASE + KERNEL_TEST_SIZE)` is a valid canonical
        // upper-half range for `ARCH_ASPACE_FLAG_KERNEL`, and `test_paf` is `None`.
        let aspace_init = unsafe {
            X86ArchVmAspace::new_init(
                KERNEL_TEST_BASE,
                KERNEL_TEST_SIZE,
                ARCH_ASPACE_FLAG_KERNEL,
                None,
            )
        };
        stack_pin_init!(let aspace = aspace_init);
        // SAFETY: `budget_alloc_page` delegates to `pmm::alloc_page`, satisfying
        // `X86PageTable::new_init`'s PMM allocation contract.
        stack_pin_init!(let pt = unsafe {
            X86PageTable::new_init(MmuPolicy::Kernel, Some(budget_alloc_page))
        });
        // SAFETY: Single-threaded local test page table; `aspace` outlives `pt` (declared earlier)
        // and supplies a live `X86ArchVmAspace` context with `pcid == MMU_X86_UNUSED_PCID`.
        assert_ok!(unsafe { pt.init(ptr::from_ref(&*aspace)) });
        let mut destroy_pt = zr::defer(|| {
            // SAFETY: Early-exit fallback teardown of local inactive `pt` while `aspace`,
            // `page_anchor`, and `page_fail` remain live.
            unsafe {
                let _ = pt.unmap_pages(VADDR_PDP0_FAIL, 1, ARCH_UNMAP_OPTION_NONE);
                let _ = pt.unmap_pages(VADDR_PDP1_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE);
                pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE);
            }
        });

        let flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, and local in the booted kernel (CPL 0 with
        // `CR4.PGE == 1`); `VADDR_PDP1_ANCHOR` is canonical; and `pa_anchor` is owned by this test.
        assert_ok!(unsafe {
            pt.map_pages(VADDR_PDP1_ANCHOR, &[pa_anchor], flags, ExistingEntryAction::Error)
        });
        let pml4: *const AtomicU64 = pt.virt();
        // SAFETY: `pml4` is the live root PML4 table of local inactive `pt`; `VADDR_PDP1_ANCHOR`
        // keeps the shared `PML4` entry present and non-large down to `PdpL`.
        expect_true!(
            unsafe { walk_pt_entries::<2>(pml4, VADDR_PDP1_ANCHOR) }
                .is_some_and(|entries| (entries[1] & X86_MMU_PG_P) != 0)
        );
        // SAFETY: Same as above for `VADDR_PDP0_FAIL` (shares `PML4` entry with anchor).
        expect_true!(
            unsafe { walk_pt_entries::<2>(pml4, VADDR_PDP0_FAIL) }
                .is_some_and(|entries| entries[1] == 0)
        );

        // Permit only 1 allocation so mapping `VADDR_PDP0_FAIL` allocates and links `PD` under
        // `PDP[0]`, then fails with `NO_MEMORY` when allocating `PT` and rolls back `PDP[0]`
        // (`PageTableLevel::PdpL`, non-global, non-terminal) while `PDP[1]` keeps `PML4` live.
        // Relaxed suffices: single-threaded unit test sets the test-local budget.
        OOM_ALLOC_BUDGET.store(1, Ordering::Relaxed);
        let online_cpus = i64::from(mp::get_online_mask().count_ones());
        let before_full_global = TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.sum_across_all_cpus();
        // SAFETY: Same as above for `VADDR_PDP0_FAIL` and `pa_fail`.
        let res =
            unsafe { pt.map_pages(VADDR_PDP0_FAIL, &[pa_fail], flags, ExistingEntryAction::Error) };
        let after_full_global = TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.sum_across_all_cpus();

        expect_err!(res, Status::NO_MEMORY);
        // Relaxed suffices: single-threaded unit test verifies `PD` consumed the 1-page budget.
        expect_eq!(0u32, OOM_ALLOC_BUDGET.load(Ordering::Relaxed));
        // SAFETY: `pml4` is live and inactive; `VADDR_PDP1_ANCHOR` keeps `PML4` present and
        // non-large down to `PdpL`.
        expect_true!(
            unsafe { walk_pt_entries::<2>(pml4, VADDR_PDP0_FAIL) }
                .is_some_and(|entries| entries[1] == 0)
        );
        // SAFETY: Same as above for `VADDR_PDP1_ANCHOR`.
        expect_true!(
            unsafe { walk_pt_entries::<2>(pml4, VADDR_PDP1_ANCHOR) }
                .is_some_and(|entries| (entries[1] & X86_MMU_PG_P) != 0)
        );
        expect_ge!(after_full_global - before_full_global, online_cpus);

        destroy_pt.cancel();
        // SAFETY: `pt` is initialized, non-unified, and local in the booted kernel; both test
        // addresses are canonical; and `ARCH_UNMAP_OPTION_NONE` does not harvest accessed bits.
        expect_ok!(unsafe { pt.unmap_pages(VADDR_PDP0_FAIL, 1, ARCH_UNMAP_OPTION_NONE) });
        // SAFETY: Same as above for `VADDR_PDP1_ANCHOR`.
        expect_ok!(unsafe { pt.unmap_pages(VADDR_PDP1_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE) });
        // SAFETY: `pml4` is live and inactive (depth 1 reads the root PML4 entry directly).
        expect_true!(
            unsafe { walk_pt_entries::<1>(pml4, VADDR_PDP1_ANCHOR) }
                .is_some_and(|entries| entries[0] == 0)
        );
        // SAFETY: `pt` is local, standalone, inactive, and empty after unmapping both test pages,
        // with no concurrent operations and `aspace` still live.
        unsafe { pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE) };
    }

    /// Verifies `MmuPolicy::plan_shootdown` decisions for kernel, shared, and inactive user cases.
    #[test]
    fn plan_shootdown_branches() {
        const KERNEL_TEST_BASE: VAddr = VAddr(0xffff_8000_0000_0000);
        const KERNEL_TEST_SIZE: usize = 1usize << PML4_SHIFT;
        const USER_TEST_SIZE: usize = 4 * page::SIZE;
        const SHARED_TEST_BASE: VAddr = VAddr(1usize << PML4_SHIFT);

        // 1. `MmuPolicy::Kernel`: terminal leaf entries stay `KernelAddrs` even under PCID, while
        // any non-terminal entry promotes to `KernelFullGlobal`.
        // SAFETY: `[KERNEL_TEST_BASE, KERNEL_TEST_BASE + KERNEL_TEST_SIZE)` is a valid canonical
        // upper-half range for `ARCH_ASPACE_FLAG_KERNEL`, and `test_paf` is `None`.
        let kernel_aspace_init = unsafe {
            X86ArchVmAspace::new_init(
                KERNEL_TEST_BASE,
                KERNEL_TEST_SIZE,
                ARCH_ASPACE_FLAG_KERNEL,
                None,
            )
        };
        stack_pin_init!(let kernel_aspace = kernel_aspace_init);
        // SAFETY: `test_paf` is `None`.
        stack_pin_init!(let kernel_pt = unsafe { X86PageTable::new_init(MmuPolicy::Kernel, None) });
        // SAFETY: Single-threaded local test page table; `kernel_aspace` outlives `kernel_pt`.
        assert_ok!(unsafe { kernel_pt.init(ptr::from_ref(&*kernel_aspace)) });
        let mut destroy_kernel_pt = zr::defer(|| {
            // SAFETY: Local inactive empty kernel page table with `kernel_aspace` still live.
            unsafe { kernel_pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE) };
        });

        let mut kernel_tracker = kernel_pt.policy().new_tlb_tracker(&kernel_pt);
        kernel_tracker.record(KERNEL_TEST_BASE, PageTableLevel::PtL, PteKind::Terminal);
        let plan = kernel_pt.with_lock(|| {
            // SAFETY: `with_lock`'s safety-usable invariant guarantees `kernel_pt.lock` is held
            // exclusively, `kernel_pt` is initialized with live `ctx()`, and `kernel_tracker` was
            // created by `kernel_pt.policy().new_tlb_tracker(&kernel_pt)`.
            unsafe { kernel_pt.policy().plan_shootdown(&kernel_pt, &kernel_tracker) }
        });
        let plan = unwrap_some!(plan);
        expect_true!(plan.target == MpIpiTarget::All);
        expect_eq!(0u32, plan.mask);
        match plan.action {
            ShootdownAction::KernelAddrs(addrs) => {
                expect_eq!(1usize, addrs.len());
                expect_eq!(KERNEL_TEST_BASE.0, addrs[0].0);
            }
            _ => {
                assert_true!(false);
            }
        }

        kernel_tracker.record(KERNEL_TEST_BASE, PageTableLevel::PdpL, PteKind::NonTerminal);
        let plan = kernel_pt.with_lock(|| {
            // SAFETY: `with_lock`'s safety-usable invariant guarantees `kernel_pt.lock` is held
            // exclusively, `kernel_pt` is initialized with live `ctx()`, and `kernel_tracker` was
            // created by `kernel_pt.policy().new_tlb_tracker(&kernel_pt)`.
            unsafe { kernel_pt.policy().plan_shootdown(&kernel_pt, &kernel_tracker) }
        });
        let plan = unwrap_some!(plan);
        expect_true!(plan.target == MpIpiTarget::All);
        expect_eq!(0u32, plan.mask);
        expect_true!(matches!(plan.action, ShootdownAction::KernelFullGlobal));
        kernel_tracker.clear();

        destroy_kernel_pt.cancel();
        // SAFETY: Local inactive empty kernel page table with `kernel_aspace` still live.
        unsafe { kernel_pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE) };

        // 2. Shared, restricted, and unified user aspaces.
        // SAFETY: `[0, USER_TEST_SIZE)` is a valid lower-half user range and `test_paf` is `None`.
        let restricted_init =
            unsafe { X86ArchVmAspace::new_init(VAddr(0), USER_TEST_SIZE, 0, None) };
        stack_pin_init!(let restricted = restricted_init);
        let mut destroy_restricted = zr::defer(|| {
            // SAFETY: Local inactive empty aspace; `unified` is destroyed first by LIFO order.
            let _ = unsafe { restricted.destroy() };
        });
        // SAFETY: Fresh pinned user aspace initialized once after `early_init`.
        assert_ok!(unsafe { restricted.init_restricted() });

        // SAFETY: `[SHARED_TEST_BASE, SHARED_TEST_BASE + USER_TEST_SIZE)` is a valid lower-half
        // user range (PML4 index 1) and `test_paf` is `None`.
        let shared_init =
            unsafe { X86ArchVmAspace::new_init(SHARED_TEST_BASE, USER_TEST_SIZE, 0, None) };
        stack_pin_init!(let shared = shared_init);
        let mut destroy_shared = zr::defer(|| {
            // SAFETY: Local inactive empty shared aspace; `unified` is destroyed first.
            let _ = unsafe { shared.destroy() };
        });
        // SAFETY: Fresh pinned user aspace initialized once after `early_init`.
        assert_ok!(unsafe { shared.init_shared() });

        // SAFETY: `[0, USER_TEST_SIZE)` is a valid lower-half user range and `test_paf` is `None`.
        let unified_init = unsafe { X86ArchVmAspace::new_init(VAddr(0), USER_TEST_SIZE, 0, None) };
        stack_pin_init!(let unified = unified_init);
        let mut destroy_unified = zr::defer(|| {
            // SAFETY: Local inactive unified aspace with `shared`/`restricted` still live.
            let _ = unsafe { unified.destroy() };
        });
        // SAFETY: Fresh pinned user aspace with initialized, disjoint `shared` and `restricted`.
        assert_ok!(unsafe { unified.init_unified(&shared, &restricted) });

        let shared_pt = unwrap_some!(shared.pt.as_mmu());
        let mut shared_tracker = shared_pt.policy().new_tlb_tracker(shared_pt);
        shared_tracker.record(SHARED_TEST_BASE, PageTableLevel::PtL, PteKind::Terminal);
        let plan = shared_pt.with_lock(|| {
            // SAFETY: `with_lock`'s safety-usable invariant guarantees `shared_pt.lock` is held
            // exclusively, `shared_pt` is initialized with live `ctx()`, and `shared_tracker` was
            // created by `shared_pt.policy().new_tlb_tracker(shared_pt)`.
            unsafe { shared_pt.policy().plan_shootdown(shared_pt, &shared_tracker) }
        });
        let plan = unwrap_some!(plan);
        expect_true!(plan.target == MpIpiTarget::All);
        expect_eq!(0u32, plan.mask);
        expect_true!(matches!(plan.action, ShootdownAction::AllNonGlobal));
        shared_tracker.clear();

        // Clear `pcid_dirty_cpus` to 0 so we prove `plan_shootdown` sets `CPU_MASK_ALL` on both
        // the inactive restricted aspace and its linked inactive unified aspace under PCID.
        // Relaxed suffices: single-threaded test observing local inactive aspaces.
        restricted.pcid_dirty_cpus.store(0, Ordering::Relaxed);
        unified.pcid_dirty_cpus.store(0, Ordering::Relaxed);
        let restricted_pt = unwrap_some!(restricted.pt.as_mmu());
        let mut restricted_tracker = restricted_pt.policy().new_tlb_tracker(restricted_pt);
        restricted_tracker.record(VAddr(0), PageTableLevel::PtL, PteKind::Terminal);
        let plan = restricted_pt.with_lock(|| {
            // SAFETY: `with_lock`'s safety-usable invariant guarantees `restricted_pt.lock` is held
            // exclusively, both `restricted_pt` and its linked `unified` page table are initialized
            // with live `ctx()`, and `restricted_tracker` was created by
            // `restricted_pt.policy().new_tlb_tracker(restricted_pt)`.
            unsafe { restricted_pt.policy().plan_shootdown(restricted_pt, &restricted_tracker) }
        });
        expect_true!(plan.is_none());
        if feature::x86_feature_pcid_enabled() {
            // Relaxed suffices: single-threaded test reading after `plan_shootdown` returned.
            expect_eq!(CPU_MASK_ALL, restricted.pcid_dirty_cpus.load(Ordering::Relaxed));
            expect_eq!(CPU_MASK_ALL, unified.pcid_dirty_cpus.load(Ordering::Relaxed));
        }
        restricted_tracker.clear();

        destroy_unified.cancel();
        // SAFETY: Local inactive unified aspace with `shared`/`restricted` still live.
        expect_ok!(unsafe { unified.destroy() });
        destroy_restricted.cancel();
        // SAFETY: Local inactive empty restricted aspace; `unified` destroyed above.
        expect_ok!(unsafe { restricted.destroy() });
        destroy_shared.cancel();
        // SAFETY: Local inactive empty shared aspace; `unified` destroyed above.
        expect_ok!(unsafe { shared.destroy() });
    }

    /// Unlinking an empty kernel `PtL` at `PdL` triggers a full global shootdown.
    #[test]
    fn kernel_non_terminal_unmap_triggers_full_global_shootdown() {
        const KERNEL_TEST_BASE: VAddr = VAddr(0xffff_8000_0000_0000);
        const KERNEL_TEST_SIZE: usize = 1usize << PML4_SHIFT;
        const VADDR_PD1: VAddr = VAddr(KERNEL_TEST_BASE.0 + (1usize << PD_SHIFT));
        const VADDR_PD2_ANCHOR: VAddr = VAddr(KERNEL_TEST_BASE.0 + (2usize << PD_SHIFT));

        let (page_0, pa_0) = unwrap_ok!(pmm::alloc_page(0));
        let _free_page_0 = zr::defer(|| {
            // SAFETY: `page_0` was allocated by `pmm::alloc_page` (non-loaned, not in any queue),
            // exclusively owned by this test, unmapped before this defer runs, and freed once here.
            unsafe { pmm::free_page(page_0) };
        });
        let (page_1, pa_1) = unwrap_ok!(pmm::alloc_page(0));
        let _free_page_1 = zr::defer(|| {
            // SAFETY: Same as `page_0` for `page_1`.
            unsafe { pmm::free_page(page_1) };
        });

        // SAFETY: `[KERNEL_TEST_BASE, KERNEL_TEST_BASE + KERNEL_TEST_SIZE)` is a valid canonical
        // upper-half range for `ARCH_ASPACE_FLAG_KERNEL`, and `test_paf` is `None`.
        let aspace_init = unsafe {
            X86ArchVmAspace::new_init(
                KERNEL_TEST_BASE,
                KERNEL_TEST_SIZE,
                ARCH_ASPACE_FLAG_KERNEL,
                None,
            )
        };
        stack_pin_init!(let aspace = aspace_init);
        // SAFETY: `test_paf` is `None`.
        stack_pin_init!(let pt = unsafe { X86PageTable::new_init(MmuPolicy::Kernel, None) });
        // SAFETY: Single-threaded local test page table; `aspace` outlives `pt` (declared earlier)
        // and supplies a live `X86ArchVmAspace` context with `pcid == MMU_X86_UNUSED_PCID`.
        assert_ok!(unsafe { pt.init(ptr::from_ref(&*aspace)) });
        let mut destroy_pt = zr::defer(|| {
            // SAFETY: Early-exit fallback teardown of local inactive `pt` while `aspace`, `page_0`,
            // and `page_1` remain live.
            unsafe {
                let _ = pt.unmap_pages(VADDR_PD1, 1, ARCH_UNMAP_OPTION_NONE);
                let _ = pt.unmap_pages(VADDR_PD2_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE);
                pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE);
            }
        });

        let flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_CACHED;
        // SAFETY: `pt` is initialized, non-unified, and local in the booted kernel (CPL 0 with
        // `CR4.PGE == 1`); `VADDR_PD1` is canonical; and `pa_0` is owned by this test.
        assert_ok!(unsafe { pt.map_pages(VADDR_PD1, &[pa_0], flags, ExistingEntryAction::Error) });
        // SAFETY: Same as above for `VADDR_PD2_ANCHOR` and `pa_1`; mapping in `PD[2]` pins
        // `PD`/`PDP`/`PML4` so unmapping `VADDR_PD1` only unlinks `PD[1]` (`PageTableLevel::PdL`).
        assert_ok!(unsafe {
            pt.map_pages(VADDR_PD2_ANCHOR, &[pa_1], flags, ExistingEntryAction::Error)
        });
        let pml4: *const AtomicU64 = pt.virt();
        // SAFETY: `pml4` is the live root PML4 table of local inactive `pt`; only 4 KiB pages were
        // mapped above, so every present ancestor down to `PdL` is non-large.
        expect_true!(
            unsafe { walk_pt_entries::<3>(pml4, VADDR_PD1) }
                .is_some_and(|entries| (entries[2] & X86_MMU_PG_P) != 0)
        );
        // SAFETY: Same as above for `VADDR_PD2_ANCHOR`.
        expect_true!(
            unsafe { walk_pt_entries::<3>(pml4, VADDR_PD2_ANCHOR) }
                .is_some_and(|entries| (entries[2] & X86_MMU_PG_P) != 0)
        );

        let online_cpus = i64::from(mp::get_online_mask().count_ones());
        let before_full_global = TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.sum_across_all_cpus();
        // SAFETY: `pt` is initialized, non-unified, and local in the booted kernel; `VADDR_PD1` is
        // canonical; and `ARCH_UNMAP_OPTION_NONE` does not harvest accessed bits.
        assert_ok!(unsafe { pt.unmap_pages(VADDR_PD1, 1, ARCH_UNMAP_OPTION_NONE) });
        let after_full_global = TLB_INVALIDATIONS_FULL_GLOBAL_RECEIVED.sum_across_all_cpus();

        // Confirm `PD[1]` was unlinked while `PD`/`PDP`/`PML4` stayed live (pinned by `PD[2]`).
        // SAFETY: `pml4` is live and inactive; `VADDR_PD2_ANCHOR` keeps `PDP`/`PD` live.
        expect_true!(
            unsafe { walk_pt_entries::<3>(pml4, VADDR_PD1) }.is_some_and(|entries| entries[2] == 0)
        );
        // SAFETY: Same as above for `VADDR_PD2_ANCHOR`.
        expect_true!(
            unsafe { walk_pt_entries::<3>(pml4, VADDR_PD2_ANCHOR) }
                .is_some_and(|entries| (entries[2] & X86_MMU_PG_P) != 0)
        );
        expect_ge!(after_full_global - before_full_global, online_cpus);

        destroy_pt.cancel();
        // SAFETY: Same as above for `VADDR_PD2_ANCHOR`.
        expect_ok!(unsafe { pt.unmap_pages(VADDR_PD2_ANCHOR, 1, ARCH_UNMAP_OPTION_NONE) });
        // SAFETY: `pml4` is live and inactive (depth 1 reads the root PML4 entry directly).
        expect_true!(
            unsafe { walk_pt_entries::<1>(pml4, VADDR_PD2_ANCHOR) }
                .is_some_and(|entries| entries[0] == 0)
        );
        // SAFETY: `pt` is local, standalone, inactive, and empty after unmapping both test pages,
        // with no concurrent operations and `aspace` still live.
        unsafe { pt.destroy(KERNEL_TEST_BASE, KERNEL_TEST_SIZE) };
    }

    /// Verifies `MmuTlbTracker` and `GuestTlbTracker` batching, promotion, and reset rules.
    #[test]
    fn tlb_tracker_batching_and_promotion() {
        let low_addr = VAddr(0x0000_1234_5678_9000);
        let high_addr = VAddr(0xffff_ff80_1234_5000);

        // User tracker keeps terminal and `PdL`/`PdpL` non-terminal entries until `Pml4L`/overflow.
        let mut user = MmuTlbTracker::new(MmuTrackerKind::User);
        expect_false!(user.is_pending());
        expect_true!(user.pending() == PendingBatch::Empty);
        user.record(low_addr, PageTableLevel::PtL, PteKind::Terminal);
        user.record(VAddr(low_addr.0 + page::SIZE), PageTableLevel::PdL, PteKind::NonTerminal);
        expect_true!(user.is_pending());
        expect_true!(
            user.pending() == PendingBatch::Addrs(&[low_addr, VAddr(low_addr.0 + page::SIZE)])
        );

        user.record(VAddr(1usize << PML4_SHIFT), PageTableLevel::Pml4L, PteKind::NonTerminal);
        expect_true!(user.pending() == PendingBatch::Full);
        user.clear();
        expect_false!(user.is_pending());
        expect_true!(user.pending() == PendingBatch::Empty);

        for i in 0..MmuTlbTracker::MAX_ITEMS {
            user.record(VAddr((i + 1) * page::SIZE), PageTableLevel::PtL, PteKind::Terminal);
        }
        expect_true!(matches!(
            user.pending(),
            PendingBatch::Addrs(addrs) if addrs.len() == MmuTlbTracker::MAX_ITEMS
        ));
        user.record(VAddr(0x100_0000), PageTableLevel::PtL, PteKind::Terminal);
        expect_true!(user.pending() == PendingBatch::Full);
        user.clear();

        // Kernel tracker keeps terminal leaves targeted, but promotes any non-terminal to `Full`.
        let mut kernel = MmuTlbTracker::new(MmuTrackerKind::Kernel);
        kernel.record(high_addr, PageTableLevel::PtL, PteKind::Terminal);
        kernel.record(
            VAddr(high_addr.0 + (1usize << PD_SHIFT)),
            PageTableLevel::PdL,
            PteKind::Terminal,
        );
        expect_true!(
            kernel.pending()
                == PendingBatch::Addrs(&[high_addr, VAddr(high_addr.0 + (1usize << PD_SHIFT))])
        );
        kernel.record(high_addr, PageTableLevel::PdL, PteKind::NonTerminal);
        expect_true!(kernel.pending() == PendingBatch::Full);
        kernel.clear();

        // Kernel non-terminal on an empty batch (e.g. OOM rollback) immediately sets `Full`.
        kernel.record(high_addr, PageTableLevel::PdpL, PteKind::NonTerminal);
        expect_true!(kernel.pending() == PendingBatch::Full);
        kernel.clear();

        // Shared tracker promotes immediately to `Full` on the first entry.
        let mut shared = MmuTlbTracker::new(MmuTrackerKind::Shared);
        shared.record(low_addr, PageTableLevel::PtL, PteKind::Terminal);
        expect_true!(shared.pending() == PendingBatch::Full);
        shared.clear();
        expect_false!(shared.is_pending());
        expect_true!(shared.pending() == PendingBatch::Empty);

        // Guest tracker (EPT/NPT) only maintains a 1-byte dirty flag.
        let mut guest = GuestTlbTracker::default();
        expect_false!(guest.is_pending());
        guest.record(low_addr, PageTableLevel::PtL, PteKind::Terminal);
        expect_true!(guest.is_pending());
        guest.clear();
        expect_false!(guest.is_pending());
    }
}
