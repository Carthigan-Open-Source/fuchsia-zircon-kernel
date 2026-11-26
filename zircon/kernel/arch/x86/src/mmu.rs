// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#[cfg(sanitize = "address")]
use core::cell::UnsafeCell;
use core::mem::{align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use arch_x86_vm_bindings as vm_bindings;
use debug::ltracef;
use id_allocator::IdAllocator;
use kprint::kprintln;
use lazy_init::LazyInit;
use libarch::x86::cpuid::AddressSizeInfo;
use libarch::x86::{CR0, CR3, CR4};
use zx_status::Status;

use super::aspace_bindings;
use super::feature::{self, BootStatic, X86_FEATURE_HUGE_PAGE, X86_FEATURE_SMEP, X86CpuidLeafNum};
use super::mmu_mem_types::mmu_mem_type_init;
use super::registers::{X86_EFER_NXE, X86_MSR_IA32_EFER};
use super::vm::is_vaddr_canonical;
use super::x86::{read_msr, write_msr};
use crate::kernel::types::PAddr;
use crate::ksync_kernel::TrackedMutex;
use crate::vm::page::{VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::physmap::{paddr_to_physmap_mut, paddr_to_physmap_ptr};

const LOCAL_TRACE: u32 = 0;

zr::static_assert!(page::SIZE == 4096);

/// Number of entries per x86-64 page table page.
pub const NO_OF_PT_ENTRIES: usize = aspace_bindings::NO_OF_PT_ENTRIES as usize;
/// Bit shift of the Page Directory Pointer (PDP) level.
pub const PDP_SHIFT: usize = aspace_bindings::PDP_SHIFT as usize;
/// Bit shift of the Page Directory (PD) level.
pub const PD_SHIFT: usize = aspace_bindings::PD_SHIFT as usize;
/// Bit shift of the Page Table (PT) level.
pub const PT_SHIFT: usize = aspace_bindings::PT_SHIFT as usize;
/// Number of virtual address bits indexed at each page table level.
pub const ADDR_OFFSET: usize = aspace_bindings::ADDR_OFFSET as usize;

/// Page table entry present bit (`P`).
const X86_MMU_PG_P: u64 = aspace_bindings::X86_MMU_PG_P as u64;
/// Page table entry read/write bit (`R/W`).
pub const X86_MMU_PG_RW: u64 = aspace_bindings::X86_MMU_PG_RW as u64;
/// Page table entry no-execute bit (`NX`).
pub const X86_MMU_PG_NX: u64 = aspace_bindings::X86_MMU_PG_NX as u64;
/// Bitmask of x86-64 page table entry flag bits.
pub const X86_FLAGS_MASK: u64 = aspace_bindings::X86_FLAGS_MASK as u64;

/// Flags for writable KASAN shadow leaf page table entries.
pub const X86_KERNEL_KASAN_RW_PT_FLAGS: u64 = aspace_bindings::X86_KERNEL_KASAN_RW_PT_FLAGS as u64;
/// Flags for writable KASAN shadow page directory entries.
pub const X86_KERNEL_KASAN_PD_FLAGS: u64 = aspace_bindings::X86_KERNEL_KASAN_PD_FLAGS as u64;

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
// SAFETY: `root_page_table_phys` is a globally unique linker symbol in writable `.bss` matching
// the `extern "C" paddr_t root_page_table_phys` declaration, written once on CPU 0 in
// `early_init` before SMP bringup and read-only thereafter.
#[unsafe(export_name = "root_page_table_phys")]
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
pub(super) fn supports_huge_pages() -> bool {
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
fn root_page_table() -> *mut u64 {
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
pub(super) fn num_handoff_mmu_pages() -> u64 {
    // SAFETY: `NUM_HANDOFF_MMU_PAGES` is populated during single-threaded early boot handoff
    // before kernel aspace initialization and SMP bringup, and read-only thereafter.
    unsafe { NUM_HANDOFF_MMU_PAGES.get().read() }
}

/// Allocates a free PCID from the global PCID allocator.
pub(super) fn pcid_try_alloc() -> Result<u16, Status> {
    PCID_ALLOCATOR.try_alloc()
}

/// Releases a previously allocated PCID back to the global PCID allocator.
pub(super) fn pcid_free(pcid: u16) -> Result<(), Status> {
    PCID_ALLOCATOR.free(pcid)
}

/// Checks if the virtual address is aligned and canonical.
pub(super) fn x86_mmu_check_vaddr(vaddr: usize) -> bool {
    // Check to see if the address is PAGE aligned.
    if !page::is_page_rounded(vaddr) {
        return false;
    }

    is_vaddr_canonical(vaddr)
}

/// Checks if the physical address is valid and aligned.
pub(super) fn x86_mmu_check_paddr(paddr: usize) -> bool {
    // Check to see if the address is PAGE aligned.
    if !page::is_page_rounded(paddr) {
        return false;
    }

    let max_paddr: u64 = 1u64.checked_shl(u32::from(max_paddr_width())).map_or(u64::MAX, |v| v - 1);

    (paddr as u64) <= max_paddr
}

/// # Safety
///
/// The caller must ensure that the current privilege level is CPL 0.
#[inline]
pub(super) unsafe fn invlpg(addr: usize) {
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

/// # Safety
///
/// The caller must ensure that CPL is 0, `INVPCID` is supported, `addr` is canonical,
/// `pcid < 4096`, and `CR4.PCIDE == 1` if `pcid != 0`.
#[inline]
pub(super) unsafe fn invpcid_va_pcid(addr: usize, pcid: u16) {
    // Mode 0 of INVPCID takes both the virtual address + pcid and locally shoots
    // down non global pages with it on the current cpu.
    let mode: u64 = 0;
    let desc = InvpcidDescriptor { pcid: u64::from(pcid), address: addr as u64 };

    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, canonical `addr`, `pcid < 4096`, and
    // `CR4.PCIDE == 1` when `pcid != 0`.
    unsafe { invpcid(desc, mode) };
}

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
pub(super) unsafe fn tlb_nonglobal_invalidate(pcid: u16) {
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
pub(super) unsafe fn tlb_global_invalidate() {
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

/// Transfers ownership of physboot-constructed kernel page tables to the MMU subsystem, setting
/// each page's state to `MMU`, populating its `num_mappings` count, and tallying the total number
/// of handoff page table pages.
///
/// # Safety
///
/// Every page in `mmu_pages` must be a valid physmap-mapped boot page table page exclusively
/// owned during single-threaded early boot handoff before SMP bringup and before any call to
/// [`num_handoff_mmu_pages`].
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
    // live root PML4 table.
    unsafe { ptr::write_volatile(root_page_table(), 0) };

    // As we are still in early init code we cannot use the general page invalidation mechanisms,
    // specifically ones that might use mp_sync_exec or kcounters, so just drop the entire tlb.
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
