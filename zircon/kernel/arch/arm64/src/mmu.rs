// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Google Inc. All rights reserved
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 Memory Management Unit (MMU), page tables, TLB consistency, and icache consistency.
#![allow(clippy::too_many_arguments)]
#![allow(clippy::only_used_in_recursion)]

use super::asid_allocator::{asid_alloc, asid_allocator_init, asid_free};
use super::cache::{
    InvalidateInstructionCacheRange, arch_clean_cache_range, arch_clean_invalidate_cache_range,
    arm64_clean_cache_range_pou, invalidate_global_instruction_cache,
};
use super::feature::Arm64AsidWidth;
use super::hypervisor::{arm64_el2_tlbi_ipa, arm64_el2_tlbi_vmid};
use super::vm::is_kernel_address;
use crate::counters;
use crate::kernel::mp::SMP_MAX_CPUS;
use crate::kernel::types::{PAddr, VAddr};
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::mmu_rcu::{AutoSimpleGenerationalReader, SimpleGenerational};
use crate::page_cache::{PageCache, PageList};
use crate::platform_rs::timer::{current_mono_time, zx_msec, zx_sec};
use crate::vm::arch_vm_aspace::{
    ARCH_ASPACE_FLAG_GUEST, ARCH_ASPACE_FLAG_KERNEL, ARCH_MMU_FLAG_CACHE_MASK,
    ARCH_MMU_FLAG_CACHED, ARCH_MMU_FLAG_NS, ARCH_MMU_FLAG_PERM_EXECUTE, ARCH_MMU_FLAG_PERM_READ,
    ARCH_MMU_FLAG_PERM_RWX_MASK, ARCH_MMU_FLAG_PERM_USER, ARCH_MMU_FLAG_PERM_WRITE,
    ARCH_MMU_FLAG_UNCACHED, ARCH_MMU_FLAG_UNCACHED_DEVICE, ARCH_MMU_FLAG_WRITE_COMBINING,
    ARCH_UNMAP_OPTION_ENLARGE, ARCH_UNMAP_OPTION_HARVEST, ARCH_UNMAP_OPTION_NONE, ArchAspaceFlags,
    ArchMmuFlags, ArchUnmapOptions, ExistingEntryAction, NonTerminalAction, PageAllocFn,
    TerminalAction, arch_mmu_flags_uncached,
};
use crate::vm::mapping_cursor::{MappingCursor, VirtualAddressCursor};
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::physmap::{is_physmap_phys_addr, paddr_to_physmap, physmap_to_paddr};
use crate::vm::pmm;
use arch_arm64_aspace_bindings as bindings;
use core::pin::Pin;
use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use debug::{dprintf, ltrace, ltracef, tracef};
use init::{LK_INIT_LEVEL_KERNEL, LK_INIT_LEVEL_THREADING, LK_INIT_LEVEL_VM, LkInitLevel};
use ksync::{KMutex, lock};
use lazy_init::LazyInit;
use libarch::arm64::paging::TableDescriptor;
use libarch::arm64::{TTBR0_EL1, TTBR1_EL1, TranslationControlRegisterEl1, isb};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop, stack_pin_init};
use zx_status::Status;
use zx_types::ZX_ARM64_FEATURE_ADDRESS_TAGGING_TBI;

const LOCAL_TRACE: u32 = 0;
const TRACE_CONTEXT_SWITCH: bool = false;

/// ktraces just local to this file
const LOCAL_KTRACE_ENABLE: bool = false;

macro_rules! local_ktrace {
    ($label:literal $(, $key:literal => $val:expr)*) => {
        if LOCAL_KTRACE_ENABLE {
            crate::ktrace::cpu_instant!("kernel:probe", $label $(, $key => $val)*);
        }
    };
}

type Pte = AtomicU64;
type FirstLeafMappingResult = Result<(usize, usize, u64), (Status, usize, usize, u64)>;

const MMU_KERNEL_SIZE_SHIFT: u32 = bindings::kMmuKernelSizeShift;
const MMU_KERNEL_TOP_SHIFT: u32 = bindings::kMmuKernelTopShift;
const MMU_KERNEL_PAGE_SIZE_SHIFT: u32 = bindings::MMU_KERNEL_PAGE_SIZE_SHIFT;
const MMU_KERNEL_PAGE_TABLE_ENTRIES: u64 = bindings::MMU_KERNEL_PAGE_TABLE_ENTRIES as u64;

const MMU_USER_SIZE_SHIFT: u32 = bindings::MMU_USER_SIZE_SHIFT;
const MMU_USER_TOP_SHIFT: u32 = bindings::kMmuUserTopShift;
const MMU_USER_PAGE_SIZE_SHIFT: u32 = bindings::MMU_USER_PAGE_SIZE_SHIFT;

const MMU_GUEST_SIZE_SHIFT: u32 = bindings::MMU_GUEST_SIZE_SHIFT;
const MMU_GUEST_TOP_SHIFT: u32 = bindings::kMmuGuestTopShift;
const MMU_GUEST_PAGE_SIZE_SHIFT: u32 = bindings::MMU_GUEST_PAGE_SIZE_SHIFT;

zr::static_assert!(MMU_KERNEL_PAGE_SIZE_SHIFT == page::SHIFT as u32);
zr::static_assert!(MMU_USER_PAGE_SIZE_SHIFT == page::SHIFT as u32);
zr::static_assert!(MMU_GUEST_PAGE_SIZE_SHIFT == page::SHIFT as u32);
zr::static_assert!(MMU_GUEST_PAGE_SIZE_SHIFT > 3);
zr::static_assert!(page::TABLE_LEVEL_SHIFT > 0);
zr::static_assert!(page::TABLE_LEVEL_SHIFT as u32 == MMU_GUEST_PAGE_SIZE_SHIFT - 3);

const MMU_PTE_DESCRIPTOR_BLOCK_MAX_SHIFT: u32 = bindings::MMU_PTE_DESCRIPTOR_BLOCK_MAX_SHIFT;

const MMU_TCR_HA: u64 = bindings::kMmuTcrHa;
zr::static_assert!(MMU_TCR_HA == (1u64 << MMU_TCR_HA.trailing_zeros()));
const MMU_TCR_TBI0: u64 = bindings::kMmuTcrTbi0;
const MMU_TCR_FLAGS_KERNEL: u64 = bindings::kMmuTcrFlagsKernel;
const MMU_TCR_FLAGS_USER: u64 = bindings::kMmuTcrFlagsUser;

const MMU_PTE_VALID: u64 = bindings::kMmuPteValid;
const MMU_PTE_DESCRIPTOR_INVALID: u64 = bindings::kMmuPteDescriptorInvalid;
const MMU_PTE_DESCRIPTOR_MASK: u64 = bindings::kMmuPteDescriptorMask;
const MMU_PTE_L012_DESCRIPTOR_BLOCK: u64 = bindings::kMmuPteL012DescriptorBlock;
const MMU_PTE_L012_DESCRIPTOR_TABLE: u64 = bindings::kMmuPteL012DescriptorTable;
const MMU_PTE_L3_DESCRIPTOR_PAGE: u64 = bindings::kMmuPteL3DescriptorPage;
const MMU_PTE_OUTPUT_ADDR_MASK: u64 = bindings::kMmuPteOutputAddrMask;

const MMU_PTE_ATTR_RES_SOFTWARE: u64 = bindings::kMmuPteAttrResSoftware;
const MMU_PTE_ATTR_UXN: u64 = bindings::kMmuPteAttrUxn;
const MMU_PTE_ATTR_PXN: u64 = bindings::kMmuPteAttrPxn;
const MMU_PTE_ATTR_NON_GLOBAL: u64 = bindings::kMmuPteAttrNonGlobal;
const MMU_PTE_ATTR_AF: u64 = bindings::kMmuPteAttrAf;
const MMU_PTE_ATTR_SH_INNER_SHAREABLE: u64 = bindings::kMmuPteAttrShInnerShareable;
const MMU_PTE_ATTR_AP_P_RW_U_NA: u64 = bindings::kMmuPteAttrApPRwUNa;
const MMU_PTE_ATTR_AP_P_RW_U_RW: u64 = bindings::kMmuPteAttrApPRwURw;
const MMU_PTE_ATTR_AP_P_RO_U_NA: u64 = bindings::kMmuPteAttrApPRoUNa;
const MMU_PTE_ATTR_AP_P_RO_U_RO: u64 = bindings::kMmuPteAttrApPRoURo;
const MMU_PTE_ATTR_AP_MASK: u64 = bindings::kMmuPteAttrApMask;
const MMU_PTE_ATTR_NON_SECURE: u64 = bindings::kMmuPteAttrNonSecure;
const MMU_PTE_ATTR_ATTR_INDEX_MASK: u64 = bindings::kMmuPteAttrAttrIndexMask;
const MMU_PTE_PERMISSION_MASK: u64 = bindings::kMmuPtePermissionMask;

const MMU_PTE_ATTR_STRONGLY_ORDERED: u64 = bindings::kMmuPteAttrStronglyOrdered;
const MMU_PTE_ATTR_DEVICE: u64 = bindings::kMmuPteAttrDevice;
const MMU_PTE_ATTR_NORMAL_MEMORY: u64 = bindings::kMmuPteAttrNormalMemory;
const MMU_PTE_ATTR_NORMAL_UNCACHED: u64 = bindings::kMmuPteAttrNormalUncached;

const MMU_S2_PTE_ATTR_XN: u64 = bindings::kMmuS2PteAttrXn;
const MMU_S2_PTE_ATTR_S2AP_RO: u64 = bindings::kMmuS2PteAttrS2ApRo;
const MMU_S2_PTE_ATTR_S2AP_RW: u64 = bindings::kMmuS2PteAttrS2ApRw;
const MMU_S2_PTE_ATTR_ATTR_INDEX_MASK: u64 = bindings::kMmuS2PteAttrAttrIndexMask;
const MMU_S2_PTE_ATTR_NORMAL_MEMORY: u64 = bindings::kMmuS2PteAttrNormalMemory;
const MMU_S2_PTE_ATTR_NORMAL_UNCACHED: u64 = bindings::kMmuS2PteAttrNormalUncached;
const MMU_S2_PTE_ATTR_STRONGLY_ORDERED: u64 = bindings::kMmuS2PteAttrStronglyOrdered;
const MMU_S2_PTE_ATTR_DEVICE: u64 = bindings::kMmuS2PteAttrDevice;

const TLBI_VADDR_MASK: u64 = bindings::kMmuTlbiVaddrMask;
const MMU_ARM64_UNUSED_ASID: u16 = bindings::MMU_ARM64_UNUSED_ASID;
const MMU_ARM64_GLOBAL_ASID: u16 = bindings::MMU_ARM64_GLOBAL_ASID;
const MMU_ARM64_FIRST_USER_ASID: u16 = bindings::MMU_ARM64_FIRST_USER_ASID;

/// Software-managed accessed flag for non-terminal page table entries. Under software AF it is set
/// on mapping and access faults to prune unaccessed subtrees. Under hardware AF (`FEAT_HAFDBS`
/// without `FEAT_HAFT`) it is maintained bottom-up during harvesting so `Retain` scans remember
/// recent subtree activity until a subsequent `FreeUnaccessed` scan clears or reclaims the table.
const MMU_PTE_ATTR_RES_SOFTWARE_AF: u64 = 1u64 << 55;
// Ensure we picked a bit that is actually part of the software controlled bits.
zr::static_assert!(
    (MMU_PTE_ATTR_RES_SOFTWARE & MMU_PTE_ATTR_RES_SOFTWARE_AF) == MMU_PTE_ATTR_RES_SOFTWARE_AF
);

/// Use one of the ignored bits to do store an odd parity flag. This is checked whenever a pte is
/// read and its purpose is to help detect any stray memory corruption that impacts the page
/// tables.
const MMU_PTE_RES_PARITY: u64 = 1u64 << 56;
zr::static_assert!((MMU_PTE_ATTR_RES_SOFTWARE & MMU_PTE_RES_PARITY) == MMU_PTE_RES_PARITY);

// `UXNTable` is enforced only when `TCR_EL1.HPD0 == 0` and `TCR2_EL1.PIE == 0` (`TCR2_EL1` is
// zeroed in `arch.rs`), and must not collide with descriptor type, output address, or
// software-reserved (AF/parity) bits.
zr::static_assert!((MMU_TCR_FLAGS_USER & TranslationControlRegisterEl1::HPD0_MASK) == 0);
zr::static_assert!(
    (TableDescriptor::UXN_TABLE_MASK
        & (MMU_PTE_DESCRIPTOR_MASK | MMU_PTE_OUTPUT_ADDR_MASK | MMU_PTE_ATTR_RES_SOFTWARE))
        == 0
);

zr::static_assert!(((bindings::kHandoffVirtualAddress as i64) >> MMU_KERNEL_SIZE_SHIFT) == -1);
zr::static_assert!((bindings::KERNEL_ASPACE_BASE >> MMU_KERNEL_SIZE_SHIFT) == -1);
zr::static_assert!(MMU_KERNEL_SIZE_SHIFT <= 48);
zr::static_assert!(MMU_KERNEL_SIZE_SHIFT >= 25);

// `root_kernel_page_table_phys` and `root_lower_page_table_phys` are written once on the boot CPU
// during early MMU initialization before secondary CPUs start, so `Ordering::Relaxed` is sufficient
// for subsequent reads.
/// Physical address of the kernel (upper `TTBR1_EL1`) root page table.
#[unsafe(no_mangle)]
pub static root_kernel_page_table_phys: AtomicU64 = AtomicU64::new(0);
/// Physical address of the initial lower (`TTBR0_EL1`) root page table.
#[unsafe(no_mangle)]
pub static root_lower_page_table_phys: AtomicU64 = AtomicU64::new(0);

/// If lock is contended, limit harvesting to 32 entries per iteration with the
/// arch aspace lock held to avoid delays in accessed faults in the same aspace
/// running in parallel.
///
/// This limit is derived from the following observations:
/// 1. Worst case runtime to harvest a terminal PTE on a low-end A53 is ~780ns.
/// 2. Real workloads can result in harvesting thousands of terminal PTEs in a
///    single aspace.
/// 3. An access fault handler will spin up to 150us on the aspace adaptive
///    mutex before blocking.
/// 4. Unnecessarily blocking is costly when the system is heavily loaded,
///    especially during accessed faults, which tend to occur multiple times in
///    quick succession within and across threads in the same process.
///
/// To achieve optimal contention between access harvesting and access faults,
/// it is important to avoid exhausting the 150us mutex spin phase by holding
/// the aspace mutex for too long. The selected entry limit results in a worst
/// case harvest time of about 1/6 of the mutex spin phase.
///
///   Ti = worst case runtime per top-level harvest iteration.
///   Te = worst case runtime per terminal entry harvest.
///   L  = max entries per top-level harvest iteration.
///
///   Ti = Te * L = 780ns * 32 = 24.96us
///
const HARVEST_ENTRIES_BETWEEN_UNLOCKS: usize = 32;

// `FEAT_ASID_ENABLED`, `FEAT_HW_AF_ENABLED`, and `ALLOW_BBM` are independent configuration flags
// initialized during early boot without publishing dependent memory state, so `Ordering::Relaxed`
// is sufficient.
/// Whether ASID use is enabled.
static FEAT_ASID_ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether hardware Access Flag management (`FEAT_HAFDBS`, `TCR_EL1.HA`) is enabled for user
/// address spaces.
static FEAT_HW_AF_ENABLED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn hw_af_enabled() -> bool {
    FEAT_HW_AF_ENABLED.load(Ordering::Relaxed)
}

#[inline(always)]
const fn tcr_flags_user_for(hw_af: bool) -> u64 {
    MMU_TCR_FLAGS_USER | ((hw_af as u64) << MMU_TCR_HA.trailing_zeros())
}

#[inline(always)]
fn tcr_flags_user() -> u64 {
    tcr_flags_user_for(hw_af_enabled())
}

/// Whether or not we allow break-before-make. Used in very early boot.
static ALLOW_BBM: AtomicBool = AtomicBool::new(false);

counters::define_kcounter!(CM_FLUSH_ALL, "mmu.consistency_manager.flush_all", Sum);
counters::define_kcounter!(
    CM_FLUSH_ALL_REPLACING,
    "mmu.consistency_manager.flush_all_replacing",
    Sum
);
counters::define_kcounter!(
    CM_SINGLE_TLB_INVALIDATES,
    "mmu.consistency_manager.single_tlb_invalidate",
    Sum
);
counters::define_kcounter!(CM_FLUSH, "mmu.consistency_manager.flush", Sum);

counters::define_kcounter!(
    VM_MMU_PROTECT_MAKE_EXECUTE_CALLS,
    "vm.mmu.protect.make_execute_calls",
    Sum
);
counters::define_kcounter!(
    VM_MMU_PROTECT_MAKE_EXECUTE_PAGES,
    "vm.mmu.protect.make_execute_pages",
    Sum
);
counters::define_kcounter!(VM_MMU_PAGE_TABLE_ALLOC, "vm.mmu.pt.alloc", Sum);
counters::define_kcounter!(VM_MMU_PAGE_TABLE_FREE, "vm.mmu.pt.free", Sum);
counters::define_kcounter!(VM_MMU_PAGE_TABLE_RECLAIM, "vm.mmu.pt.reclaim", Sum);
counters::define_kcounter!(VM_MMU_SET_AF_FAIL, "vm.mmu.set_af_fail", Sum);

static PAGE_CACHE: LazyInit<PageCache> = LazyInit::uninit();
static PAGE_CACHE_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// # Safety
///
/// Must be called after per-CPU/thread initialization in blockable `ThreadState::Running`
/// non-interrupt context with no spinlocks, thread lock, local scheduler `queue_lock_`, or
/// conflicting current `Thread`/`SchedulerState` reference held once `PAGE_CACHE_INITIALIZED` is
/// set.
unsafe fn cache_alloc_page() -> Result<VmPagePtr, Status> {
    if !PAGE_CACHE_INITIALIZED.load(Ordering::Acquire) {
        core::hint::cold_path();
        return pmm::alloc_page(pmm::ALLOC_FLAG_ANY).map(|(page, _)| page);
    }

    // SAFETY: Thread-context preconditions are forwarded from `cache_alloc_page`; `CpuCacheGuard`
    // is private to `page_cache`.
    unsafe { PAGE_CACHE.alloc_page() }
}

/// # Safety
///
/// - The caller must transfer exclusive ownership of every page in `list`; each must be a valid
///   allocated, non-loaned page-table page, unlinked from page tables and not in any page queue,
///   synchronized against all hardware TLBs and RCU readers, and freed only once.
/// - Must be called after per-CPU/thread initialization in blockable `ThreadState::Running`
///   non-interrupt context with no spinlocks, thread lock, local scheduler `queue_lock_`, or
///   conflicting current `Thread`/`SchedulerState` reference held.
unsafe fn cache_free_pages(list: Pin<&mut PageList>) {
    if !PAGE_CACHE_INITIALIZED.load(Ordering::Acquire) {
        core::hint::cold_path();
        // SAFETY: Caller transfers exclusive ownership of valid, non-loaned allocated pages.
        unsafe { pmm::free_list(list.list_mut()) };
    } else {
        // SAFETY: Ownership, non-loaned, non-queued, and thread-context preconditions are forwarded
        // from `cache_free_pages`; `CpuCacheGuard` is private to `page_cache`.
        unsafe { PAGE_CACHE.free(list.list_mut()) };
    }
}

/// # Safety
///
/// - The caller must transfer exclusive ownership of `p`, which must be a valid allocated,
///   non-loaned page-table page, unlinked from all intrusive lists, page queues, and page tables,
///   synchronized against all hardware TLBs and RCU readers, and freed only once.
/// - Must be called after per-CPU/thread initialization in blockable `ThreadState::Running`
///   non-interrupt context with no spinlocks, thread lock, local scheduler `queue_lock_`, or
///   conflicting current `Thread`/`SchedulerState` reference held.
unsafe fn cache_free_page(p: VmPagePtr) {
    if !PAGE_CACHE_INITIALIZED.load(Ordering::Acquire) {
        core::hint::cold_path();
        // SAFETY: Caller transfers exclusive ownership of a valid, non-loaned allocated PMM page.
        unsafe { pmm::free_page(p) };
    } else {
        // SAFETY: Ownership, non-loaned, unlinked, and thread-context preconditions are forwarded
        // from `cache_free_page`; `CpuCacheGuard` is private to `page_cache`.
        unsafe { PAGE_CACHE.free_page(p) };
    }
}

fn initialize_page_cache(level: LkInitLevel) {
    static INIT_ONCE: AtomicBool = AtomicBool::new(false);
    assert!(!INIT_ONCE.swap(true, Ordering::AcqRel));
    assert!(level < LK_INIT_LEVEL_THREADING);

    const RESERVE_PAGES: usize = 8;
    let cache = PageCache::new(RESERVE_PAGES).expect("PageCache::new failed");

    // SAFETY: `INIT_ONCE` ensures single initialization on the boot CPU prior to
    // `LK_INIT_LEVEL_THREADING`, and callers gate access on `PAGE_CACHE_INITIALIZED` with
    // Acquire/Release ordering.
    unsafe { PAGE_CACHE.init(cache) };
    PAGE_CACHE_INITIALIZED.store(true, Ordering::Release);
}

// Initialize the cache after the percpu data structures are initialized.
init::lk_init_hook!(arm64_mmu_page_cache_init, initialize_page_cache, LK_INIT_LEVEL_KERNEL);

fn enable_bbm(_level: LkInitLevel) {
    dprintf!(INFO, "ARM: enabling break-before-make\n");
    ALLOW_BBM.store(true, Ordering::Relaxed);
}

// Enable break-before-make when splitting large pages after the VM has been initialized
// which is where a bunch of pieces of the physmap and kernel are unmapped or permissions
// lowered.
init::lk_init_hook!(arm64_mmu_enable_bbm, enable_bbm, LK_INIT_LEVEL_VM);

#[inline(always)]
fn dsb_ishst() {
    // SAFETY: Barrier only; touches no memory Rust reasons about.
    unsafe {
        core::arch::asm!("dsb ishst", options(nostack, preserves_flags));
    }
}

#[inline(always)]
fn dsb_ish() {
    // SAFETY: Barrier only; touches no memory Rust reasons about.
    unsafe {
        core::arch::asm!("dsb ish", options(nostack, preserves_flags));
    }
}

macro_rules! arm64_tlbi {
    ($op:ident, $val:expr) => {{
        // SAFETY: TLB maintenance only; touches no memory Rust reasons about, and callers
        // synchronize page-table reclamation separately before freeing unmapped pages.
        unsafe {
            core::arch::asm!(
                concat!("tlbi ", stringify!($op), ", {val}"),
                val = in(reg) ($val),
                options(nostack, preserves_flags)
            );
        }
        isb();
    }};
}

macro_rules! arm64_tlbi_noaddr {
    ($op:ident) => {{
        // SAFETY: TLB maintenance only; touches no memory Rust reasons about.
        unsafe {
            core::arch::asm!(concat!("tlbi ", stringify!($op)), options(nostack, preserves_flags));
        }
        isb();
    }};
}

macro_rules! arm64_tlbi_asid {
    ($op:ident, $asid:expr) => {{
        // SAFETY: TLB maintenance only; touches no memory Rust reasons about.
        unsafe {
            core::arch::asm!(
                concat!("tlbi ", stringify!($op), ", {val}"),
                val = in(reg) (($asid as u64) << 48),
                options(nostack, preserves_flags)
            );
        }
        isb();
    }};
}

/// Writes an architectural 64-bit system register (`ttbr0_el1` or `tcr_el1`).
///
/// # Safety
/// The caller must run on the context-switch path with migration suppressed and pass either an
/// initialized user `ArmArchVmAspace`'s `ttbr0_el1`/`tcr_el1` values (affecting only EL0 user
/// mappings) or the kernel-only zero `ttbr0_el1` with user walks disabled in `tcr_el1`, so no
/// kernel virtual mapping Rust reasons about is altered.
macro_rules! arm_wsr64 {
    ($reg:literal, $val:expr) => {{
        core::arch::asm!(
            concat!("msr ", $reg, ", {val}"),
            val = in(reg) ($val),
            options(nostack, preserves_flags)
        );
    }};
}

macro_rules! arm_rsr64 {
    ($reg:literal) => {{
        let val: u64;
        // SAFETY: Side-effect-free read of an EL1 architectural status register (`par_el1`);
        // touches no memory Rust reasons about.
        unsafe {
            core::arch::asm!(
                concat!("mrs {val}, ", $reg),
                val = out(reg) val,
                options(nostack, preserves_flags)
            );
        }
        val
    }};
}

#[inline(always)]
fn paddr_to_pte_ptr(pa: u64) -> *mut Pte {
    core::ptr::with_exposed_provenance_mut(paddr_to_physmap(PAddr(pa as usize)).0)
}

/// Encodes `vmid` and translation table base physical address `baddr` into a `VTTBR_EL2` value.
#[inline(always)]
pub fn arm64_vttbr(vmid: u16, baddr: u64) -> u64 {
    ((vmid as u64) << 48) | baddr
}

#[inline(always)]
const fn is_rounded(val: usize, align: usize) -> bool {
    debug_assert!(align.is_power_of_two());
    (val & (align - 1)) == 0
}

/// Calculates the parity of the given pte, ignoring `MMU_PTE_ATTR_AF` so concurrent hardware
/// access-flag updates (`0 -> 1`) and atomic clears (`1 -> 0`) preserve parity. Return value of
/// true indicates even parity (excluding `AF`), which is the goal.
#[inline(always)]
const fn compute_parity(pte: u64) -> bool {
    (pte & !MMU_PTE_ATTR_AF).count_ones().is_multiple_of(2)
}

#[inline(always)]
const fn add_parity(mut pte: u64) -> u64 {
    if !compute_parity(pte) {
        pte ^= MMU_PTE_RES_PARITY;
    }
    pte
}

zr::static_assert!(MMU_PTE_ATTR_AF != MMU_PTE_RES_PARITY);
zr::static_assert!(add_parity(0) == 0);
zr::static_assert!(compute_parity(MMU_PTE_ATTR_AF));
zr::static_assert!(add_parity(MMU_PTE_ATTR_AF) == MMU_PTE_ATTR_AF);

#[cold]
#[inline(never)]
fn panic_unexpected_pte(pte: u64) -> ! {
    panic!("unexpected pte value {pte:x}");
}

#[inline(always)]
fn check_parity(pte: u64) {
    assert!(compute_parity(pte), "PTE parity error: {pte:#x}");
}

#[inline(always)]
fn load_pte(pte: &Pte, order: Ordering) -> u64 {
    let val = pte.load(order);
    check_parity(val);
    val
}

#[inline(always)]
fn compare_exchange_pte(pte: &Pte, expected: &mut u64, desired: u64, order: Ordering) -> bool {
    *expected = add_parity(*expected);
    let desired = add_parity(desired);
    // `Ordering::Relaxed` is sufficient on failure because callers only inspect the loaded PTE
    // value for parity checking and do not rely on a failed CAS to synchronize dependent memory.
    if let Err(actual) = pte.compare_exchange(*expected, desired, order, Ordering::Relaxed) {
        *expected = actual;
        // If the exchange failed, expected will have been updated and so we should check its
        // parity.
        check_parity(*expected);
        return false;
    }
    true
}

/// Convert user level mmu flags to flags that go in L1 descriptors.
fn mmu_flags_to_s1_pte_attr(flags: ArchMmuFlags) -> u64 {
    let mut attr: u64 = MMU_PTE_ATTR_AF;

    match flags & ARCH_MMU_FLAG_CACHE_MASK {
        ARCH_MMU_FLAG_CACHED => {
            attr |= MMU_PTE_ATTR_NORMAL_MEMORY | MMU_PTE_ATTR_SH_INNER_SHAREABLE;
        }
        ARCH_MMU_FLAG_WRITE_COMBINING => {
            attr |= MMU_PTE_ATTR_NORMAL_UNCACHED | MMU_PTE_ATTR_SH_INNER_SHAREABLE;
        }
        ARCH_MMU_FLAG_UNCACHED => {
            attr |= MMU_PTE_ATTR_STRONGLY_ORDERED;
        }
        ARCH_MMU_FLAG_UNCACHED_DEVICE => {
            attr |= MMU_PTE_ATTR_DEVICE;
        }
        _ => panic!("unexpected flags value {flags:#x}"),
    }

    match flags & (ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_WRITE) {
        0 => attr |= MMU_PTE_ATTR_AP_P_RO_U_NA,
        ARCH_MMU_FLAG_PERM_WRITE => attr |= MMU_PTE_ATTR_AP_P_RW_U_NA,
        ARCH_MMU_FLAG_PERM_USER => attr |= MMU_PTE_ATTR_AP_P_RO_U_RO,
        x if x == (ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_WRITE) => {
            attr |= MMU_PTE_ATTR_AP_P_RW_U_RW;
        }
        _ => unreachable!(),
    }

    if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
        if (flags & ARCH_MMU_FLAG_PERM_USER) != 0 {
            // User executable page, marked privileged execute never.
            attr |= MMU_PTE_ATTR_PXN;
        } else {
            // Privileged executable page, marked user execute never.
            attr |= MMU_PTE_ATTR_UXN;
        }
    } else {
        // All non executable pages are marked both privileged and user execute never.
        attr |= MMU_PTE_ATTR_UXN | MMU_PTE_ATTR_PXN;
    }

    if (flags & ARCH_MMU_FLAG_NS) != 0 {
        attr |= MMU_PTE_ATTR_NON_SECURE;
    }

    attr
}

fn s1_pte_attr_to_mmu_flags(pte: u64) -> ArchMmuFlags {
    let mut mmu_flags: ArchMmuFlags = 0;
    match pte & MMU_PTE_ATTR_ATTR_INDEX_MASK {
        MMU_PTE_ATTR_STRONGLY_ORDERED => mmu_flags |= ARCH_MMU_FLAG_UNCACHED,
        MMU_PTE_ATTR_DEVICE => mmu_flags |= ARCH_MMU_FLAG_UNCACHED_DEVICE,
        MMU_PTE_ATTR_NORMAL_UNCACHED => mmu_flags |= ARCH_MMU_FLAG_WRITE_COMBINING,
        MMU_PTE_ATTR_NORMAL_MEMORY => mmu_flags |= ARCH_MMU_FLAG_CACHED,
        _ => panic_unexpected_pte(pte),
    }

    mmu_flags |= ARCH_MMU_FLAG_PERM_READ;
    match pte & MMU_PTE_ATTR_AP_MASK {
        MMU_PTE_ATTR_AP_P_RW_U_NA => mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE,
        MMU_PTE_ATTR_AP_P_RW_U_RW => {
            mmu_flags |= ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_WRITE;
        }
        MMU_PTE_ATTR_AP_P_RO_U_NA => {}
        MMU_PTE_ATTR_AP_P_RO_U_RO => mmu_flags |= ARCH_MMU_FLAG_PERM_USER,
        _ => unreachable!(),
    }

    // Based on whether or not this is a user page, check UXN or PXN bit to determine
    // if it's an executable page.
    if (mmu_flags & ARCH_MMU_FLAG_PERM_USER) != 0 {
        if (pte & MMU_PTE_ATTR_UXN) == 0 {
            mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
        }
    } else if (pte & MMU_PTE_ATTR_PXN) == 0 {
        // Privileged page, check the PXN bit.
        mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
    }

    // TODO: https://fxbug.dev/42169684
    // Add additional asserts here that the translation table entries are correctly formed
    // with regards to UXN and PXN bits and possibly other unhandled and/or ambiguous bits.

    if (pte & MMU_PTE_ATTR_NON_SECURE) != 0 {
        mmu_flags |= ARCH_MMU_FLAG_NS;
    }

    mmu_flags
}

fn mmu_flags_to_s2_pte_attr(flags: ArchMmuFlags) -> u64 {
    let mut attr: u64 = MMU_PTE_ATTR_AF;

    match flags & ARCH_MMU_FLAG_CACHE_MASK {
        ARCH_MMU_FLAG_CACHED => {
            attr |= MMU_S2_PTE_ATTR_NORMAL_MEMORY | MMU_PTE_ATTR_SH_INNER_SHAREABLE;
        }
        ARCH_MMU_FLAG_WRITE_COMBINING => {
            attr |= MMU_S2_PTE_ATTR_NORMAL_UNCACHED | MMU_PTE_ATTR_SH_INNER_SHAREABLE;
        }
        ARCH_MMU_FLAG_UNCACHED => {
            attr |= MMU_S2_PTE_ATTR_STRONGLY_ORDERED;
        }
        ARCH_MMU_FLAG_UNCACHED_DEVICE => {
            attr |= MMU_S2_PTE_ATTR_DEVICE;
        }
        _ => panic!("unexpected flags value {flags:#x}"),
    }

    if (flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
        attr |= MMU_S2_PTE_ATTR_S2AP_RW;
    } else {
        attr |= MMU_S2_PTE_ATTR_S2AP_RO;
    }
    if (flags & ARCH_MMU_FLAG_PERM_EXECUTE) == 0 {
        attr |= MMU_S2_PTE_ATTR_XN;
    }

    attr
}

fn s2_pte_attr_to_mmu_flags(pte: u64) -> ArchMmuFlags {
    let mut mmu_flags: ArchMmuFlags = 0;

    match pte & MMU_S2_PTE_ATTR_ATTR_INDEX_MASK {
        MMU_S2_PTE_ATTR_STRONGLY_ORDERED => mmu_flags |= ARCH_MMU_FLAG_UNCACHED,
        MMU_S2_PTE_ATTR_DEVICE => mmu_flags |= ARCH_MMU_FLAG_UNCACHED_DEVICE,
        MMU_S2_PTE_ATTR_NORMAL_UNCACHED => mmu_flags |= ARCH_MMU_FLAG_WRITE_COMBINING,
        MMU_S2_PTE_ATTR_NORMAL_MEMORY => mmu_flags |= ARCH_MMU_FLAG_CACHED,
        _ => panic_unexpected_pte(pte),
    }

    mmu_flags |= ARCH_MMU_FLAG_PERM_READ;
    match pte & MMU_PTE_ATTR_AP_MASK {
        MMU_S2_PTE_ATTR_S2AP_RO => {}
        MMU_S2_PTE_ATTR_S2AP_RW => mmu_flags |= ARCH_MMU_FLAG_PERM_WRITE,
        _ => panic_unexpected_pte(pte),
    }

    if (pte & MMU_S2_PTE_ATTR_XN) == 0 {
        mmu_flags |= ARCH_MMU_FLAG_PERM_EXECUTE;
    }

    mmu_flags
}

#[inline(always)]
const fn is_pte_valid(pte: u64) -> bool {
    (pte & MMU_PTE_DESCRIPTOR_MASK) != MMU_PTE_DESCRIPTOR_INVALID
}

#[inline(always)]
fn update_pte(pte: &Pte, newval: u64, order: Ordering) {
    pte.store(add_parity(newval), order);
}

#[inline(always)]
fn clear_pte_af(pte: &Pte, order: Ordering) {
    // `MMU_PTE_ATTR_AF` is excluded from `compute_parity`, so clearing only bit 10 atomically
    // preserves parity and cannot clobber adjacent bits under concurrent hardware updates.
    pte.fetch_and(!MMU_PTE_ATTR_AF, order);
}

#[inline(always)]
fn swap_pte(pte: &Pte, newval: u64, order: Ordering) -> u64 {
    let old = pte.swap(add_parity(newval), order);
    check_parity(old);
    old
}

/// Returns a slice over `page_table` whose lifetime is tied to an active RCU read-side guard.
///
/// # Safety
/// `3 <= page_size_shift < usize::BITS - 1` must hold, and `page_table` must be non-null and
/// point to a valid page table allocation of `1 << (page_size_shift - 3)` PTEs kept live by
/// `_reader`.
#[inline(always)]
unsafe fn rcu_page_table_slice<'r>(
    _reader: &'r AutoSimpleGenerationalReader<'_>,
    page_table: *const Pte,
    page_size_shift: u32,
) -> &'r [Pte] {
    assert!(!page_table.is_null());
    debug_assert!((3..(usize::BITS - 1)).contains(&page_size_shift));
    let count = 1usize << (page_size_shift - 3);
    // SAFETY: `page_table` is non-null, `count * size_of::<Pte>() <= isize::MAX`, and caller
    // guarantees `count` aligned, valid PTEs live for `'r`.
    unsafe { core::slice::from_raw_parts(page_table, count) }
}

/// ARM64 address space type.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ArmAspaceType {
    /// Userspace address space.
    User,
    /// Kernel address space.
    Kernel,
    /// Second-stage address space.
    Guest,
}

/// ARM64 address space role in a unified address space arrangement.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ArmAspaceRole {
    Independent,
    Restricted,
    Shared,
    Unified,
}

/// Converts architectural aspace flags into the corresponding ARM64 address space type.
const fn aspace_type_from_flags(mmu_flags: ArchAspaceFlags) -> ArmAspaceType {
    // Kernel/Guest flags are mutually exclusive. Ensure at most 1 is set.
    let is_kernel = (mmu_flags & ARCH_ASPACE_FLAG_KERNEL) != 0;
    let is_guest = (mmu_flags & ARCH_ASPACE_FLAG_GUEST) != 0;
    debug_assert!((is_kernel as u8) + (is_guest as u8) <= 1);
    if is_kernel {
        return ArmAspaceType::Kernel;
    }
    if is_guest {
        return ArmAspaceType::Guest;
    }
    ArmAspaceType::User
}

const fn arm_aspace_type_name(aspace_type: ArmAspaceType) -> &'static str {
    match aspace_type {
        ArmAspaceType::Kernel => "kernel",
        ArmAspaceType::User => "user",
        ArmAspaceType::Guest => "guest",
    }
}

/// Returns `Some(physmap_va)` if the given physical page address is mapped in the kernel
/// physmap. Non-RAM physical pages (such as reserved firmware runtime regions)
/// are excluded from the physmap even when they fall below `physmap_size()`.
///
/// # Safety-usable invariant
///
/// For a `page::SIZE`-aligned `pa`, `Some(va)` guarantees that `[va, va + page::SIZE)` is a
/// valid, permanently mapped virtual address range in the kernel physmap.
fn physmap_mapped_va(pa: u64) -> Option<usize> {
    if !is_physmap_phys_addr(PAddr(pa as usize)) {
        return None;
    }
    let va = paddr_to_physmap(PAddr(pa as usize));
    let mut unused = PAddr(0);
    arm64_mmu_translate(va, &mut unused, /*user=*/ false, /*write=*/ false).is_ok().then_some(va.0)
}

/// Returns true if the given physical page address is mapped in the kernel
/// physmap. Non-RAM physical pages (such as reserved firmware runtime regions)
/// are excluded from the physmap even when they fall below `physmap_size()`.
fn is_physmap_page_mapped(pa: u64) -> bool {
    physmap_mapped_va(pa).is_some()
}

/// Maximum number of TLB entries we will queue before switching to ASID invalidation.
const MAX_PENDING_TLBS: usize = 16;

/// Pending TLBs to flush are stored as 63 bits, with the bottom bit stolen to store the terminal
/// flag. 63 bits is more than enough as these entries are page aligned at the minimum.
#[derive(Copy, Clone, Default)]
#[repr(transparent)]
struct PendingTlbs {
    /// address\[63:1\], terminal\[0\]
    va_terminal: u64,
}

impl PendingTlbs {
    const fn new(va: u64, terminal: bool) -> Self {
        Self { va_terminal: va | (terminal as u64) }
    }

    const fn terminal(self) -> bool {
        (self.va_terminal & 1) != 0
    }

    const fn va(self) -> usize {
        (self.va_terminal & !1u64) as usize
    }
}

zr::static_assert!(core::mem::size_of::<PendingTlbs>() == 8);

/// A consistency manager that tracks TLB updates, walker syncs and free pages in an effort to
/// minimize DSBs (by delaying and coalescing TLB invalidations) and switching to full ASID
/// invalidations if too many TLB invalidations are requested.
/// The aspace lock *must* be held over the full operation of the ConsistencyManager, from
/// construction to deletion. The lock must be held continuously to deletion, and specifically till
/// the actual TLB invalidations occur, due to strategy employed here of only invalidating actual
/// vaddrs with changing entries, and not all vaddrs an operation applies to. Otherwise the
/// following scenario is possible
///  1. Thread 1 performs an Unmap and removes PTE entries, but drops the lock prior to
///     invalidation.
///  2. Thread 2 performs an Unmap, no PTE entries are removed, no invalidations occur
///  3. Thread 2 now believes the resources (pages) for the region are no longer accessible, and
///     returns them to the pmm.
///  4. Thread 3 attempts to access this region and is now able to read/write to returned pages as
///     invalidations have not occurred.
///
/// This scenario is possible as the mappings here are not the source of truth of resource
/// management, but a cache of information from other parts of the system. If thread 2 wanted to
/// guarantee that the pages were free it could issue its own TLB invalidations for the vaddr
/// range, even though it found no entries. However this is not the strategy employed here at the
/// moment.
#[pin_data(PinnedDrop)]
struct ConsistencyManager<'a, 'g> {
    /// The locked aspace we are invalidating TLBs for.
    aspace: &'a LockedAspace<'a, 'g>,

    /// VmPages to release to the PMM after the TLB invalidation occurs.
    #[pin]
    to_free: PageList,

    /// Pending ISB
    isb_pending: bool,

    /// The main list of pending TLBs.
    num_pending_tlbs: usize,
    pending_tlbs: [PendingTlbs; MAX_PENDING_TLBS],
}

impl<'a, 'g> ConsistencyManager<'a, 'g> {
    fn new(aspace: &'a LockedAspace<'a, 'g>) -> impl PinInit<Self> {
        pin_init!(Self {
            aspace,
            to_free <- PageList::new(),
            isb_pending: false,
            num_pending_tlbs: 0,
            pending_tlbs: [PendingTlbs::default(); MAX_PENDING_TLBS],
        })
    }

    fn map_entry(self: Pin<&mut Self>, _va: usize, terminal: bool) {
        // We do not need to sync the walker, despite writing a new entry, as this is a
        // non-terminal entry and so is irrelevant to the walker anyway.
        if !terminal {
            return;
        }

        // If we're mapping in the kernel aspace we may access the page shortly. DSB to make sure
        // the page table walker sees it and ISB to keep the cpu from prefetching through this
        // point. We do not need to do this for user pages since there will be a synchronization
        // event before returning back to user space, or in the case of performing a user_copy
        // after this mapping to the newly mapped page at worst there will be an extraneous page
        // fault.
        let this = self.project();
        if this.aspace.aspace.aspace_type == ArmAspaceType::Kernel {
            dsb_ishst();
            *this.isb_pending = true;
        }
    }

    /// Queue a TLB entry for flushing. This may get turned into a complete ASID flush, or even a
    /// complete TLB (all ASID) flush if the associated aspace is a shared one.
    fn flush_entry(mut self: Pin<&mut Self>, va: usize, terminal: bool) {
        // Check we have queued too many entries already.
        if self.num_pending_tlbs >= MAX_PENDING_TLBS {
            // Most of the time we will now prefer to invalidate the entire ASID/VMID; the
            // exception is if this is the kernel aspace, which uses global mappings rather than a
            // dedicated ASID.
            if self.aspace.aspace.aspace_type != ArmAspaceType::Kernel {
                // Keep counting entries so that we can track how many TLB invalidates we saved by
                // grouping.
                *self.project().num_pending_tlbs += 1;
                return;
            }
            // Flush what pages we've cached up until now and reset counter to zero.
            self.as_mut().flush();
        }

        // va must be page aligned so we can safely throw away the bottom bit.
        debug_assert!(page::is_page_rounded(va));
        debug_assert!(self.aspace.aspace.is_valid_vaddr(va));

        let this = self.project();
        let idx = *this.num_pending_tlbs;
        this.pending_tlbs[idx] = PendingTlbs::new(va as u64, terminal);
        *this.num_pending_tlbs = idx + 1;
    }

    /// Performs any pending synchronization of TLBs and page table walkers. Includes the DSB to
    /// ensure TLB flushes have completed prior to returning to user.
    fn flush(self: Pin<&mut Self>) {
        CM_FLUSH.add(1);
        let this = self.project();

        // Flush any pending ISBs.
        if *this.isb_pending {
            isb();
            *this.isb_pending = false;
        }

        if *this.num_pending_tlbs == 0 {
            return;
        }
        // Need a DSB to synchronize any page table updates prior to flushing the TLBs.
        dsb_ishst();

        // Check if we should just be performing a full ASID invalidation.
        // If the associate aspace is shared, this will be upgraded to a full TLB invalidation
        // across all ASIDs.
        if *this.num_pending_tlbs > MAX_PENDING_TLBS {
            CM_FLUSH_ALL.add(1);
            CM_FLUSH_ALL_REPLACING.add(*this.num_pending_tlbs as i64);
            // If we're a shared aspace, we should be invalidating across all ASIDs.
            if this.aspace.aspace.is_shared() {
                this.aspace.flush_all_asids();
            } else {
                this.aspace.flush_asid();
            }
        } else {
            for entry in &this.pending_tlbs[..*this.num_pending_tlbs] {
                let va = entry.va();
                debug_assert!(this.aspace.aspace.is_valid_vaddr(va));
                this.aspace.flush_tlb_entry(va, entry.terminal());
            }
            CM_SINGLE_TLB_INVALIDATES.add(*this.num_pending_tlbs as i64);
        }

        // DSB to ensure TLB flushes happen prior to returning to user.
        dsb_ish();

        // Local flushes that the kernel may observe prior to Context Synchronization Event
        // should go ahead and get an ISB to force it.
        if this.aspace.aspace.aspace_type == ArmAspaceType::Kernel {
            isb();
        }

        *this.num_pending_tlbs = 0;
    }

    /// Queue a page for freeing that is dependent on TLB flushing. This is for pages that were
    /// previously installed as page tables and should not be reused until the non-terminal TLB
    /// flush has occurred.
    fn free_page(self: Pin<&mut Self>, page: VmPagePtr) {
        // SAFETY: `page` is an unlinked page table page allocated for this aspace and not stored
        // in any other intrusive container.
        unsafe { self.project().to_free.list_mut().push_back_raw(page.as_non_null()) };
    }
}

#[pinned_drop]
impl PinnedDrop for ConsistencyManager<'_, '_> {
    fn drop(mut self: Pin<&mut Self>) {
        self.as_mut().flush();

        if !self.to_free.is_empty() {
            // Any page tables in the to_free list have been disconnected from tt_virt and are no
            // longer discoverable. Synchronize to ensure any previous readers have finished before
            // freeing the pages.

            // TODO(https://fxbug.dev/502004224): Remove or revisit this logging once the
            // referenced issue is better understood.
            let start = current_mono_time();

            self.aspace.aspace.rcu.synchronize();

            let duration = current_mono_time() - start;
            if duration.0 > zx_sec(1) {
                dprintf!(
                    ALWAYS,
                    "[MMU_STALL_WARN] Aspace {:p}: rcu.synchronize() took {} ms \
                     (spinning too long!)\n",
                    self.aspace.aspace,
                    duration.0 / zx_msec(1)
                );
            }

            // SAFETY: `self.flush()` completed all hardware TLB shootdowns and
            // `rcu.synchronize()` waited for concurrent readers, so the non-loaned, non-queued
            // page-table pages in `self.to_free` are unlinked and exclusively owned here and freed
            // once. `ConsistencyManager` drops in blockable, non-interrupt `ThreadState::Running`
            // context (no spinlocks, thread lock, local scheduler `queue_lock_`, or conflicting
            // current `Thread`/`SchedulerState` reference held), after `rcu.synchronize()` above.
            unsafe { cache_free_pages(self.project().to_free) };
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Reclaim {
    No,
    Yes,
}

/// Used by callers of `unmap_page_table` to indicate whether there might be empty page tables in
/// the tree that need to be checked for. Empty page tables are normally not allowed, but might be
/// there due to cleaning up a failed attempt at mapping.
#[derive(Copy, Clone, PartialEq, Eq)]
enum CheckForEmptyPt {
    No,
    Yes,
}

struct AspaceLockedState {
    /// The number of times entries in the top level page are referenced by other page tables.
    /// Unified page tables increment and decrement this value on their associated shared and
    /// restricted page tables, so we must hold `lock` when doing so.
    num_references: u32,

    /// Whether or not changes to this instance are allowed.
    updates_enabled: bool,

    /// For a restricted aspace, the ASID of the unified aspace that mirrors its top-level entries,
    /// or `MMU_ARM64_UNUSED_ASID` if there is no such aspace or ASIDs are not in use. The unified
    /// aspace caches translations of this aspace's mappings under its own ASID, so every TLB
    /// invalidation for this aspace has to cover that ASID as well. Set by `init_unified` and
    /// cleared by `destroy_unified`.
    unified_asid: u16,

    /// For a restricted aspace, the virtual address of the associated unified aspace's top-level
    /// page table, or `None` if no unified aspace is attached. Any top-level entry installed in or
    /// removed from this restricted aspace is mirrored into `unified_tt_virt` while holding `lock`.
    /// Set by `init_unified` and cleared by `destroy_unified` before freeing the unified root page.
    // Safety invariant: When `Some(ptr)`, `ptr` points to a live, page-aligned
    // `1 << (MMU_USER_PAGE_SIZE_SHIFT - 3)`-entry L0 table valid while `lock` is held, and
    // `self.page_size_shift == MMU_USER_PAGE_SIZE_SHIFT`.
    unified_tt_virt: Option<core::ptr::NonNull<Pte>>,
}

/// ARM64 architectural virtual memory address space state.
///
/// Metadata fields stored as atomics (`role`, `asid`, `top_size_shift`, `top_index_shift`,
/// `page_size_shift`, `vaddr_base`, `tt_phys`, `tt_virt`, `tt_page`, `shared_aspace`,
/// `restricted_aspace`, and `pt_pages`) are initialized during `init*` (or updated under `lock`)
/// and read as independent scalar values without publishing non-atomic memory through those
/// fields, so `Ordering::Relaxed` is sufficient on their loads and stores. `num_active_cpus` and
/// `accessed_since_last_check` additionally participate in `SeqCst`/`Release` Dekker pairing under
/// hardware AF (see their field comments).
#[ksync::guarded]
#[pin_data(PinnedDrop)]
pub struct ArmArchVmAspace {
    /// Canary magic (`"VAAS"`) validated on entry to address space operations.
    canary: fbl::Canary<{ fbl::magic(b"VAAS") }>,

    /// Type of address space.
    aspace_type: ArmAspaceType,

    /// The role this aspace plays in unified aspaces, if any. This should only be set by the
    /// `init*` functions and should not be modified anywhere else.
    role: AtomicU8,

    /// Architectural ASID or VMID assigned to this address space.
    asid: AtomicU16,

    /// Log2 of aspace size.
    top_size_shift: AtomicU32,
    /// Log2 top level shift.
    top_index_shift: AtomicU32,
    /// Log2 of page size.
    page_size_shift: AtomicU32,
    /// Offset that should be applied to address to compute PTE indices.
    vaddr_base: AtomicUsize,

    /// Pointer to the translation table.
    ///
    /// An RCU-like system is used for page table management. Unlike an actual RCU system, the page
    /// tables are not copied when modified, but rather updated live in parallel with readers. The
    /// life cycle management and read-side critical sections are, however, the same and so we can
    /// still use an rcu primitive in the implementation. The protocols are as follows:
    ///
    /// # Readers
    ///
    /// In order for a reader to actually avoid taking the main `lock`, the external caller must
    /// provide a guarantee on object liveness, i.e. that `destroy()` is not going to be called.
    ///
    /// The `rcu` read lock allows the reader to know that any page table it finds from the
    /// `tt_virt` root will not be freed, and will be a 'valid' page table. Valid means that it can
    /// be interpreted as a page table with entries, although it may no longer be installed and
    /// findable by the hardware walker. To achieve this readers must:
    ///  * Assume that the value of any entry in the page table may change due to concurrent
    ///    map/unmap operations.
    ///  * Use load acquire orders when reading next level page table pointers to synchronize with
    ///    writers.
    ///
    /// For the moment the only reader is the `mark_accessed` method, which will attempt to set the
    /// AF flag on entries.
    ///
    /// # Updaters
    ///
    /// To coordinate with parallel readers an update must:
    ///  * Use at least relaxed atomic operations when manipulating page table entries.
    ///  * Use atomic release operations when installing new page tables.
    ///  * Until `synchronize()` is called, treat any page table as if visible to the hardware
    ///    walker and so keep it as a valid page table.
    tt_phys: AtomicU64,
    tt_virt: AtomicPtr<Pte>,

    /// Page backing the root translation table.
    tt_page: AtomicPtr<VmPage>,

    /// Base virtual address of this address space (`[base, base + size)`).
    base: usize,
    /// Byte length of this address space (`[base, base + size)`).
    size: usize,

    /// Pointers to the shared and restricted aspaces referenced by this aspace if it is unified.
    /// These fields are set by `init_unified` and should not be modified anywhere else except
    /// `destroy_unified`.
    // Safety invariant: When non-null, each pointer points to an initialized, properly aligned,
    // non-unified `ArmArchVmAspace` created from `&ArmArchVmAspace` with no aliasing `&mut`, kept
    // live by the unified aspace's caller contract until `destroy_unified` clears it.
    shared_aspace: AtomicPtr<ArmArchVmAspace>,
    restricted_aspace: AtomicPtr<ArmArchVmAspace>,

    /// Page allocate function, if set will be used instead of the default allocator.
    test_page_alloc_func: Option<PageAllocFn>,

    /// Whether or not this has been accessed since `accessed_since_last_check` was called. Under
    /// software AF this is updated by `mark_accessed` and when installing mappings with `AF` set.
    /// Under hardware AF it is also updated on context switch alongside `num_active_cpus` (with
    /// `Ordering::SeqCst` Dekker pairing in `accessed_since_last_check`).
    accessed_since_last_check: AtomicBool,

    /// Number of CPUs this aspace is currently active on (tracked on the reachable non-unified
    /// aspaces: for a unified aspace, both its `shared` and `restricted` constituents). Used for
    /// `accessed_since_last_check` under hardware AF and context-switch debug assertions.
    num_active_cpus: AtomicU32,

    /// Upper bound of the number of pages allocated to back the translation table.
    pt_pages: AtomicUsize,

    rcu: SimpleGenerational,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,

    #[guarded_by(lock)]
    state: AspaceLockedState,
}

#[pinned_drop]
impl PinnedDrop for ArmArchVmAspace {
    fn drop(self: Pin<&mut Self>) {
        // destroy() will have freed the final page table if it ran correctly, and further
        // validated that everything else was freed.
        debug_assert_eq!(self.pt_pages.load(Ordering::Relaxed), 0);
    }
}

struct LockedAspace<'a, 'g> {
    aspace: &'a ArmArchVmAspace,
    guard: &'a ArmArchVmAspaceLockGuard<'g>,
}

/// Recursion-invariant state threaded by mutable reference through
/// [`LockedAspace::harvest_accessed_page_table`] to keep its recursive stack frame compact.
struct HarvestContext<'a, 'b, 'g> {
    entry_limit: usize,
    orig_start_rel: usize,
    orig_end_rel: usize,
    aspace_base_rel: usize,
    aspace_end_rel: usize,
    non_terminal_action: NonTerminalAction,
    terminal_action: TerminalAction,
    use_hw_af: bool,
    cm: Pin<&'a mut ConsistencyManager<'b, 'g>>,
}

impl<'a, 'g> LockedAspace<'a, 'g> {
    fn new(aspace: &'a ArmArchVmAspace, guard: &'a ArmArchVmAspaceLockGuard<'g>) -> Self {
        Self { aspace, guard }
    }

    /// # Safety
    /// `3 <= page_size_shift < usize::BITS - 1` must hold, and `page_table` must point to a valid
    /// page table allocation of `1 << (page_size_shift - 3)` PTEs owned or referenced under
    /// `self.aspace.lock`.
    #[inline(always)]
    unsafe fn page_table_slice(&self, page_table: *const Pte, page_size_shift: u32) -> &[Pte] {
        assert!(!page_table.is_null());
        debug_assert!((3..(usize::BITS - 1)).contains(&page_size_shift));
        let count = 1usize << (page_size_shift - 3);
        // SAFETY: `page_table` is non-null, `count * size_of::<Pte>() <= isize::MAX`, and caller
        // guarantees `count` aligned, valid PTEs live for the borrow lifetime of `&self` under
        // `self.aspace.lock`.
        unsafe { core::slice::from_raw_parts(page_table, count) }
    }

    /// Walk the guest page table range `[vaddr_rel_in, vaddr_rel_in + size)` at `index_shift`,
    /// performing a clean+invalidate on normal-memory pages.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `self.aspace` is an initialized `ArmAspaceType::Guest` address space
    ///   (`page_size_shift == MMU_GUEST_PAGE_SIZE_SHIFT`,
    ///   `3 < page_size_shift < usize::BITS - 1`, and
    ///   `page::TABLE_LEVEL_SHIFT as u32 == page_size_shift - 3`).
    /// - `page_table` points to a valid stage-2 translation table owned under `self.aspace.lock`
    ///   at `index_shift`, where `page_size_shift <= index_shift`,
    ///   `index_shift + (page::TABLE_LEVEL_SHIFT as u32) < usize::BITS`, and
    ///   `(index_shift - page_size_shift).is_multiple_of(page::TABLE_LEVEL_SHIFT as u32)`.
    /// - `vaddr_rel_in` and `size` are `page::SIZE`-aligned and
    ///   `vaddr_rel_in + size <= (1usize << (index_shift + (page::TABLE_LEVEL_SHIFT as u32)))`.
    /// - `*check_limit > 0`.
    ///
    /// Safety postconditions (upheld when the caller satisfies all preconditions above):
    /// - Returns the guest IPA byte span `cleaned` processed before completion or early yield on
    ///   `self.aspace.lock` contention when `*check_limit` reaches zero, satisfying
    ///   `cleaned <= size`, `cleaned > 0` when `size > 0`, and `page::is_page_rounded(cleaned)`.
    unsafe fn clean_invalidate_cache(
        &self,
        check_limit: &mut usize,
        vaddr_rel_in: usize,
        mut size: usize,
        index_shift: u32,
        page_size_shift: u32,
        page_table: *const Pte,
    ) -> usize {
        // TODO(https://fxbug.dev/572853263): Make this understand concatenated page tables.
        // SAFETY: The caller guarantees `self.aspace` is initialized with
        // `page_size_shift == MMU_GUEST_PAGE_SIZE_SHIFT` (`3 <= page_size_shift < usize::BITS - 1`)
        // and `page_table` is a valid stage-2 page table allocation owned under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };
        let terminal_desc = if index_shift > page_size_shift {
            MMU_PTE_L012_DESCRIPTOR_BLOCK
        } else {
            MMU_PTE_L3_DESCRIPTOR_PAGE
        };
        let block_size = 1usize << index_shift;
        let block_mask = block_size - 1;
        let adjust_shift = page::TABLE_LEVEL_SHIFT as u32;
        let mut vaddr_rel = vaddr_rel_in;
        let mut cleaned_size = 0usize;

        while size > 0 && *check_limit > 0 {
            let vaddr_rem = vaddr_rel & block_mask;
            let index = (vaddr_rel >> index_shift) & (table.len() - 1);
            let mut chunk_size = core::cmp::min(size, block_size - vaddr_rem);

            // `Ordering::Relaxed` is sufficient because `self.aspace.lock` serializes all
            // structural page table updates; the lock-free `mark_accessed` path only sets
            // access-flag bits, which this walk ignores.
            let pte = load_pte(&table[index], Ordering::Relaxed);
            let desc = pte & MMU_PTE_DESCRIPTOR_MASK;
            let paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
            if desc == terminal_desc {
                // Only flush pages that are mapped as normal memory and thus cacheable.
                let attr = pte & MMU_S2_PTE_ATTR_ATTR_INDEX_MASK;
                let base_pa = paddr + (vaddr_rem as u64);
                if attr == MMU_S2_PTE_ATTR_NORMAL_MEMORY {
                    if LOCAL_TRACE != 0 && is_physmap_phys_addr(PAddr(base_pa as usize)) {
                        ltracef!(
                            "vaddr {:#x}, size {:#x}, pte {:#x}\n",
                            paddr_to_physmap(PAddr(base_pa as usize)).0,
                            chunk_size,
                            pte
                        );
                    }
                    let flush_run = |run: Option<(usize, usize)>| {
                        if let Some((start_va, len)) = run {
                            // SAFETY: `paddr` is masked by `MMU_PTE_OUTPUT_ADDR_MASK` (low 12 bits
                            // zero, matching `page::SIZE`), `vaddr_rem` is `page::SIZE`-aligned
                            // (since `vaddr_rel` starts `page::SIZE`-aligned per
                            // `clean_invalidate_cache`'s `# Safety` precondition and advances by
                            // `page::SIZE`-aligned `chunk_size`), and `offset` steps by
                            // `page::SIZE`, so every `page_pa` is `page::SIZE`-aligned. Each run
                            // is started from `Some(page_va) = physmap_mapped_va(page_pa)` and only
                            // extended when `*start_va + *len == page_va`, so by
                            // `physmap_mapped_va`'s `# Safety-usable invariant` and this contiguity
                            // invariant, `[start_va, start_va + len)` is a valid mapped virtual
                            // address range in the kernel physmap.
                            unsafe {
                                arch_clean_invalidate_cache_range(start_va, len);
                            }
                        }
                    };
                    let mut run: Option<(usize, usize)> = None;
                    let mut processed = 0usize;
                    for offset in (0..chunk_size).step_by(page::SIZE) {
                        let page_pa = base_pa + (offset as u64);
                        if let Some(page_va) = physmap_mapped_va(page_pa) {
                            match &mut run {
                                Some((start_va, len)) if *start_va + *len == page_va => {
                                    *len += page::SIZE;
                                }
                                _ => flush_run(run.replace((page_va, page::SIZE))),
                            }
                        } else {
                            flush_run(run.take());
                        }
                        processed += page::SIZE;
                        *check_limit -= 1;
                        if *check_limit == 0 {
                            flush_run(run.take());
                            if self.aspace.lock.raw_mutex().is_contested() {
                                core::hint::cold_path();
                                chunk_size = processed;
                                break;
                            }
                            *check_limit = HARVEST_ENTRIES_BETWEEN_UNLOCKS;
                        }
                    }
                    flush_run(run);
                } else {
                    ltracef!(
                        "skipping flushing paddr {:#x} due to being uncached, pte {:#x}\n",
                        base_pa,
                        pte
                    );
                    *check_limit -= 1;
                    if *check_limit == 0 && !self.aspace.lock.raw_mutex().is_contested() {
                        *check_limit = HARVEST_ENTRIES_BETWEEN_UNLOCKS;
                    }
                }
            } else if index_shift > page_size_shift && desc == MMU_PTE_L012_DESCRIPTOR_TABLE {
                let next_page_table = paddr_to_pte_ptr(paddr);
                // SAFETY: Under `self.aspace.lock`, a valid `MMU_PTE_L012_DESCRIPTOR_TABLE` entry
                // at `index_shift > page_size_shift` points to a physmap-mapped PMM child stage-2
                // page table at `index_shift - adjust_shift >= page_size_shift` whose alignment is
                // preserved mod `adjust_shift`, `vaddr_rem` and `chunk_size` are `page::SIZE`-
                // aligned within `1 << index_shift`, and `*check_limit > 0`.
                chunk_size = unsafe {
                    self.clean_invalidate_cache(
                        check_limit,
                        vaddr_rem,
                        chunk_size,
                        index_shift - adjust_shift,
                        page_size_shift,
                        next_page_table,
                    )
                };
            } else {
                *check_limit -= 1;
                if *check_limit == 0 && !self.aspace.lock.raw_mutex().is_contested() {
                    *check_limit = HARVEST_ENTRIES_BETWEEN_UNLOCKS;
                }
            }

            vaddr_rel += chunk_size;
            size -= chunk_size;
            cleaned_size += chunk_size;
        }
        cleaned_size
    }

    /// # Safety
    /// `self.aspace` must be initialized and `page_table` must point to a valid page table
    /// allocation owned under `self.aspace.lock`.
    unsafe fn first_used_page_table_entry(&self, page_table: *const Pte) -> Option<usize> {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` is valid under
        // `self.aspace.lock`.
        let slice = unsafe { self.page_table_slice(page_table, page_size_shift) };
        for (i, entry) in slice.iter().enumerate() {
            let pte = load_pte(entry, Ordering::Relaxed);
            if pte != MMU_PTE_DESCRIPTOR_INVALID {
                // Although the descriptor isn't exactly the INVALID value, it might have been
                // corrupted and also not a valid entry. Some forms of corruption are
                // indistinguishable from valid entries, so this is really just checking for
                // scenarios where the low type bits got set to INVALID, but the rest of the entry
                // did not.
                //
                // TODO(https://fxbug.dev/42159319): Once https://fxbug.dev/42159319 is resolved
                // this can be removed.
                assert!(
                    is_pte_valid(pte),
                    "page_table at {page_table:p} has malformed invalid entry {pte:#x} at {i}"
                );
                return Some(i);
            }
        }
        None
    }

    /// Invokes a test-provided page allocation callback out of line from
    /// [`Self::alloc_page_table`].
    ///
    /// # Safety
    ///
    /// `paf` must satisfy [`ArmArchVmAspace::new_from_flags`]'s `PageAllocFn` contract (including
    /// being safe to invoke while `self.aspace.lock` is held).
    #[cold]
    #[inline(never)]
    unsafe fn alloc_page_with_test_fn(paf: PageAllocFn) -> Result<VmPagePtr, Status> {
        let mut page_ptr: *mut VmPage = core::ptr::null_mut();
        let mut paddr = PAddr(0);
        // SAFETY: Caller guarantees `paf` is safe to invoke while `self.aspace.lock` is held, and
        // `&mut page_ptr` / `&mut paddr` are non-null, aligned, non-overlapping out-pointers valid
        // for writes.
        unsafe { paf(0, &mut page_ptr, &mut paddr) }?;
        // SAFETY: Per `ArmArchVmAspace::new_from_flags`'s `# Safety` contract, when `paf` returns
        // `Ok(())` it has written a freshly allocated, exclusively owned PMM `VmPage` pointer in
        // `ALLOC` state to `page_ptr`.
        unsafe { VmPagePtr::from_raw(page_ptr) }.ok_or(Status::NO_MEMORY)
    }

    fn alloc_page_table(&self) -> Result<VmPagePtr, Status> {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        ltracef!("page_size_shift {page_size_shift}\n");

        // currently we only support allocating a single page
        debug_assert_eq!(page_size_shift, page::SHIFT as u32);

        // Allocate a page from the PMM via the optional `test_page_alloc_func` passed at
        // construction, falling back directly to `cache_alloc_page()` (no virtual dispatch).
        let result = match self.aspace.test_page_alloc_func {
            // SAFETY: Called from arm64 address-space mapping paths in blockable, non-interrupt
            // `ThreadState::Running` context with no spinlocks, thread lock, local scheduler
            // `queue_lock_`, or conflicting current `Thread`/`SchedulerState` reference held
            // (`self.aspace.lock` is a `KMutex<TrackedCriticalMutex>`).
            None => unsafe { cache_alloc_page() },
            // SAFETY: `ArmArchVmAspace::new_from_flags`'s `# Safety` contract guarantees
            // `test_page_alloc_func` satisfies `PageAllocFn`'s contract while `self.aspace.lock`
            // is held (proven by `self`).
            Some(paf) => unsafe { Self::alloc_page_with_test_fn(paf) },
        };
        if let Ok(page) = result {
            // SAFETY: Both `cache_alloc_page` and `alloc_page_with_test_fn` return an exclusively
            // owned `VmPage` in `VmPageState::ALLOC`, so we own its state and `mmu.num_mappings`.
            unsafe {
                page.as_ref().set_state_from(VmPageState::ALLOC, VmPageState::MMU);
                page.set_num_mappings(0);
            }
            self.aspace.pt_pages.fetch_add(1, Ordering::Relaxed);
            VM_MMU_PAGE_TABLE_ALLOC.add(1);

            local_ktrace!("page table alloc");

            // SAFETY: `page` is valid and owned here.
            ltracef!("allocated {:#x}\n", unsafe { page.paddr() }.0);
        }
        result
    }

    fn free_page_table(
        &self,
        vaddr: *mut Pte,
        page: VmPagePtr,
        cm: Pin<&mut ConsistencyManager<'_, '_>>,
        reclaim: Reclaim,
    ) {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        // SAFETY: `page` is a valid MMU page table page owned under `self.aspace.lock`.
        ltracef!(
            "vaddr {vaddr:p} paddr {:#x} page_size_shift {page_size_shift}\n",
            unsafe { page.paddr() }.0
        );

        // currently we only support freeing a single page
        debug_assert_eq!(page_size_shift, page::SHIFT as u32);

        local_ktrace!("page table free");

        debug_assert_eq!(page.state(), VmPageState::MMU);
        // SAFETY: `self.aspace.lock` protects `page`'s MMU mapping count.
        debug_assert_eq!(unsafe { page.get_num_mappings() }, 0);
        cm.free_page(page);

        self.aspace.pt_pages.fetch_sub(1, Ordering::Relaxed);
        VM_MMU_PAGE_TABLE_FREE.add(1);
        if reclaim == Reclaim::Yes {
            VM_MMU_PAGE_TABLE_RECLAIM.add(1);
        }
    }

    /// Splits a descriptor block into a set of next-level-down page blocks/pages.
    ///
    /// `vaddr` is the virtual address of the start of the block being split. `index_shift` is
    /// the index shift of the page table entry of the descriptor block being split.
    /// `page_table` is the page table that contains the descriptor block being split,
    /// and `pt_index` is the index into that table.
    ///
    /// # Safety
    /// `self.aspace` must be initialized, `page_table` must point to a valid page table under
    /// `self.aspace.lock`, and `pt_index` must index a block descriptor entry within `page_table`.
    unsafe fn split_large_page(
        &self,
        vaddr: usize,
        index_shift: u32,
        pt_index: usize,
        page_table: *mut Pte,
        mut cm: Pin<&mut ConsistencyManager<'_, '_>>,
    ) -> Result<(), Status> {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        debug_assert!(index_shift > page_size_shift);

        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` is a valid page
        // table allocation under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };
        let pte = load_pte(&table[pt_index], Ordering::Relaxed);
        debug_assert_eq!(pte & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_BLOCK);

        let page = match self.alloc_page_table() {
            Ok(page) => page,
            Err(status) => {
                tracef!("failed to allocate page table\n");
                return Err(status);
            }
        };

        let next_shift = index_shift - (page_size_shift - 3);

        // SAFETY: `page` is freshly allocated and mapped in physmap; no other reader can see it.
        let page_paddr = unsafe { page.paddr() }.0 as u64;
        let new_page_table_ptr: *mut u64 =
            core::ptr::with_exposed_provenance_mut(paddr_to_physmap(PAddr(page_paddr as usize)).0);
        let new_desc_type = if next_shift == page_size_shift {
            MMU_PTE_L3_DESCRIPTOR_PAGE
        } else {
            MMU_PTE_L012_DESCRIPTOR_BLOCK
        };
        let attrs = (pte & !(MMU_PTE_OUTPUT_ADDR_MASK | MMU_PTE_DESCRIPTOR_MASK)) | new_desc_type;

        let next_size = 1u64 << next_shift;
        let mut mapped_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
        for i in 0..(MMU_KERNEL_PAGE_TABLE_ENTRIES as usize) {
            // directly write to the pte, no need to update since this is
            // a completely new table
            // SAFETY: `new_page_table_ptr` points to a privately owned newly allocated page.
            unsafe { *new_page_table_ptr.add(i) = add_parity(mapped_paddr | attrs) };
            mapped_paddr += next_size;
        }
        // SAFETY: `page` is owned here under `self.aspace.lock`.
        unsafe { page.set_num_mappings(MMU_KERNEL_PAGE_TABLE_ENTRIES as u32) };

        if ALLOW_BBM.load(Ordering::Relaxed) {
            // As we are changing the block size of a translation we must do a break-before-make in
            // accordance with ARM requirements to avoid TLB and other inconsistency.
            update_pte(&table[pt_index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
            cm.as_mut().flush_entry(vaddr, true);
            // Must force the flush to happen now before installing the new entry. This will also
            // ensure the page table entries we wrote will be visible before we install it.
            cm.as_mut().flush();
        } else {
            dsb_ishst();
        }

        let new_pte = page_paddr | MMU_PTE_L012_DESCRIPTOR_TABLE;
        // Release ordering ensures the initialized entries in `new_page_table_ptr` are visible to
        // lockless RCU readers that load this table descriptor with `Ordering::Acquire` in
        // `mark_accessed_page_table`.
        update_pte(&table[pt_index], new_pte, Ordering::Release);
        ltracef!(
            "pte {page_table:p}[{pt_index:#x}] = {:#x}\n",
            load_pte(&table[pt_index], Ordering::Relaxed)
        );

        // no need to update the page table count here since we're replacing a block entry with a
        // table entry.

        cm.flush_entry(vaddr, false);

        Ok(())
    }

    fn flush_tlb_entry_for_all_asids(&self, vaddr: usize, terminal: bool) {
        let va_arg = ((vaddr as u64) >> 12) & TLBI_VADDR_MASK;
        if terminal {
            arm64_tlbi!(vaale1is, va_arg);
        } else {
            arm64_tlbi!(vaae1is, va_arg);
        }
    }

    /// Returns the ASID of the unified aspace attached to this (restricted) aspace, if there is
    /// one. TLB invalidations for this aspace must cover that ASID too.
    fn unified_asid(&self) -> Option<u16> {
        let unified_asid = self.guard.state().unified_asid;
        (unified_asid != MMU_ARM64_UNUSED_ASID).then_some(unified_asid)
    }

    /// Mirrors a top-level (L0) PTE update on a restricted aspace into its associated unified
    /// aspace's top-level page table, if one is attached.
    #[cold]
    fn publish_unified_top_level(&self, index: usize, pte: u64, order: Ordering) {
        let Some(u_tt_virt) = self.guard.state().unified_tt_virt else {
            return;
        };
        debug_assert!(self.aspace.is_restricted());
        // Relaxed: table geometry shifts are immutable after `init_restricted()` and read under
        // `self.aspace.lock`.
        debug_assert_eq!(self.aspace.top_index_shift.load(Ordering::Relaxed), MMU_USER_TOP_SHIFT);
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        // SAFETY: `unified_tt_virt` is set by `init_unified` (after verifying `page_size_shift ==
        // MMU_USER_PAGE_SIZE_SHIFT`) and cleared under `self.aspace.lock` by `destroy_unified`
        // before freeing the unified L0 page table, so it points to a live
        // `1 << (page_size_shift - 3)`-entry L0 table for the duration of `self.guard`.
        let u_table = unsafe { self.page_table_slice(u_tt_virt.as_ptr(), page_size_shift) };
        update_pte(&u_table[index], pte, order);
    }

    /// use the appropriate TLB flush instruction to globally flush the modified entry
    /// terminal is set when flushing at the final level of the page table.
    fn flush_tlb_entry(&self, vaddr: usize, terminal: bool) {
        let asid = self.aspace.asid.load(Ordering::Relaxed);
        match self.aspace.aspace_type {
            ArmAspaceType::User => {
                if self.aspace.is_shared() {
                    // If this is a shared aspace, we need to flush this address for all ASIDs.
                    self.flush_tlb_entry_for_all_asids(vaddr, terminal);
                } else {
                    // Otherwise, flush this address for the specific ASID.
                    let flush_for_asid = |asid: u16| {
                        let arg =
                            (((vaddr as u64) >> 12) & TLBI_VADDR_MASK) | ((asid as u64) << 48);
                        if terminal {
                            arm64_tlbi!(vale1is, arg);
                        } else {
                            arm64_tlbi!(vae1is, arg);
                        }
                    };
                    flush_for_asid(asid);
                    if let Some(unified_asid) = self.unified_asid() {
                        flush_for_asid(unified_asid);
                    }
                }
            }
            ArmAspaceType::Kernel => {
                debug_assert_eq!(asid, MMU_ARM64_GLOBAL_ASID);
                self.flush_tlb_entry_for_all_asids(vaddr, terminal);
            }
            ArmAspaceType::Guest => {
                zr::static_assert!(MMU_GUEST_SIZE_SHIFT <= 52);
                debug_assert_eq!(vaddr >> 52, 0);
                let vttbr = arm64_vttbr(asid, self.aspace.tt_phys.load(Ordering::Relaxed));
                // SAFETY: `ArmArchVmAspace::arch_set_asid` requires EL2h execution with `FEAT_VHE`
                // and a non-zero VMID fitting `VTCR_EL2.VS`; guest TLB flushes run in the normal
                // host EL2h environment where `HCR_EL2` is `HCR_EL2_RW | HCR_EL2_E2H |
                // HCR_EL2_TGE` and no guest `VTTBR_EL2` is active. `vttbr` carries that VMID and
                // this guest's root Stage-2 table address, and `vaddr` lies within the guest
                // address space (`< 1 << MMU_GUEST_SIZE_SHIFT <= 1 << 52`).
                let status = unsafe { arm64_el2_tlbi_ipa(vttbr, vaddr, terminal) };
                debug_assert_eq!(status, zx_status::sys::ZX_OK);
            }
        }
    }

    fn flush_all_asids(&self) {
        debug_assert_eq!(self.aspace.aspace_type, ArmAspaceType::User);
        debug_assert!(self.aspace.is_shared());
        arm64_tlbi_noaddr!(vmalle1is);
    }

    fn flush_asid(&self) {
        let asid = self.aspace.asid.load(Ordering::Relaxed);
        match self.aspace.aspace_type {
            ArmAspaceType::User => {
                debug_assert_ne!(asid, MMU_ARM64_GLOBAL_ASID);
                arm64_tlbi_asid!(aside1is, asid);
                if let Some(unified_asid) = self.unified_asid() {
                    arm64_tlbi_asid!(aside1is, unified_asid);
                }
            }
            ArmAspaceType::Kernel => {
                // The alle1is instruction that invalidates TLBs for all ASIDs is only available
                // in EL2, and not EL1.
                panic!("FlushAsid not available for kernel address space");
            }
            ArmAspaceType::Guest => {
                let vttbr = arm64_vttbr(asid, self.aspace.tt_phys.load(Ordering::Relaxed));
                // SAFETY: `ArmArchVmAspace::arch_set_asid` requires EL2h execution with `FEAT_VHE`
                // and a non-zero VMID fitting `VTCR_EL2.VS`; guest TLB flushes run in the normal
                // host EL2h environment where `HCR_EL2` is `HCR_EL2_RW | HCR_EL2_E2H |
                // HCR_EL2_TGE` and no guest `VTTBR_EL2` is active. `vttbr` carries that VMID and
                // this guest's root Stage-2 table address.
                let status = unsafe { arm64_el2_tlbi_vmid(vttbr) };
                debug_assert_eq!(status, zx_status::sys::ZX_OK);
            }
        }
    }

    /// Unmaps the range of `cursor` from `page_table` and returns both a status, as well as how
    /// many mappings were removed in `page_table`. If the removed mapping count is non-zero,
    /// regardless of the error value, the num_mappings field in the page must be updated by the
    /// caller.
    ///
    /// # Safety
    /// `self.aspace` must be initialized and `page_table` must point to a valid page table
    /// allocation protected by `self.aspace.lock`.
    unsafe fn unmap_page_table(
        &self,
        cursor: &mut VirtualAddressCursor,
        unmap_options: ArchUnmapOptions,
        pt_check: CheckForEmptyPt,
        index_shift: u32,
        page_table: *mut Pte,
        mut cm: Pin<&mut ConsistencyManager<'_, '_>>,
        reclaim: Reclaim,
    ) -> (Result<(), Status>, u32) {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let top_index_shift = self.aspace.top_index_shift.load(Ordering::Relaxed);
        let block_size = 1usize << index_shift;
        let num_entries = 1usize << (page_size_shift - 3);
        let index_mask = num_entries - 1;
        let mut index = (cursor.vaddr_rel().0 >> index_shift) & index_mask;
        let mut unmapped: u32 = 0;
        let harvest = (unmap_options & ARCH_UNMAP_OPTION_HARVEST) != 0;
        let harvest_hw_af = harvest && self.aspace.uses_hw_af();

        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` points to a valid
        // page table of `num_entries` under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };

        while index != num_entries && cursor.size() != 0 {
            let mut pte = load_pte(&table[index], Ordering::Relaxed);

            if (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_DESCRIPTOR_INVALID {
                cursor.skip_entry(block_size);
                index += 1;
                continue;
            }

            // Check if this is a large page and we need to split it.
            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_BLOCK
                && (!is_rounded(cursor.vaddr_rel().0, block_size) || cursor.size() < block_size)
            {
                // Splitting a large page may perform break-before-make, and during that window we
                // will have temporarily unmapped beyond our range, so ensure we are permitted to
                // do that.
                if !ALLOW_BBM.load(Ordering::Relaxed)
                    && (unmap_options & ARCH_UNMAP_OPTION_ENLARGE) == 0
                {
                    return (Err(Status::NOT_SUPPORTED), unmapped);
                }
                // SAFETY: Caller guarantees `self.aspace` is initialized, and `page_table` and
                // `index` name a valid block descriptor under `self.aspace.lock`.
                if let Err(s) = unsafe {
                    self.split_large_page(
                        cursor.vaddr().0,
                        index_shift,
                        index,
                        page_table,
                        cm.as_mut(),
                    )
                } {
                    // If split fails, just unmap the whole thing, and let a
                    // subsequent page fault clean it up.
                    if unmap_options == ARCH_UNMAP_OPTION_NONE {
                        return (Err(s), unmapped);
                    }
                    // We must unmap here, and not in the normal block below, so that we can use
                    // skip_entry instead of consume on the cursor. This is necessary since the
                    // range we must unmap is, by definition, larger than our target cursor, and it
                    // would be an error to call consume.
                    update_pte(&table[index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
                    unmapped += 1;

                    cm.as_mut().flush_entry(cursor.vaddr().0, true);
                    cursor.skip_entry(block_size);
                    index += 1;
                    continue;
                }
                pte = load_pte(&table[index], Ordering::Relaxed);
            }

            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_TABLE
            {
                let page_table_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let next_page_table = paddr_to_pte_ptr(page_table_paddr);

                // Recurse a level but remember where we are unmapping from in case we need to do a
                // second pass to remove a PT.
                let unmap_vaddr = cursor.vaddr().0;
                // SAFETY: Caller guarantees `self.aspace` is initialized, and `next_page_table` is
                // a valid lower-level page table protected by `self.aspace.lock`.
                let (status, lower_unmapped) = unsafe {
                    self.unmap_page_table(
                        cursor,
                        unmap_options,
                        pt_check,
                        index_shift - (page_size_shift - 3),
                        next_page_table,
                        cm.as_mut(),
                        reclaim,
                    )
                };
                let mut unmap_lower = false;
                // Regardless of success or failure we must update the mapping count. Since this
                // involves looking up the VmPage we take this opportunity to check if it's empty
                // and needs unmapping.
                let mut lower_page: Option<VmPagePtr> = None;
                if lower_unmapped > 0 || pt_check == CheckForEmptyPt::Yes {
                    let lp = pmm::paddr_to_vm_page(PAddr(page_table_paddr as usize))
                        .expect("page table paddr must have VmPage");
                    // SAFETY: `self.aspace.lock` protects `lp`'s MMU mapping count.
                    unsafe {
                        let cur = lp.get_num_mappings();
                        debug_assert!(cur >= lower_unmapped);
                        let new_count = cur - lower_unmapped;
                        lp.set_num_mappings(new_count);
                        unmap_lower = new_count == 0;
                    }
                    lower_page = Some(lp);
                }
                if let Err(err) = status {
                    return (Err(err), unmapped);
                }

                // If the unmap made the lower level empty we want to free the page table, unless
                // in the top page of an aspace with a prepopulated top page.
                if unmap_lower && !(self.aspace.is_shared() && index_shift == top_index_shift) {
                    ltracef!(
                        "pte {:p}[{index:#x}] = 0 (was page table phys {page_table_paddr:#x})\n",
                        page_table
                    );
                    update_pte(&table[index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
                    if index_shift == top_index_shift {
                        let invalid = MMU_PTE_DESCRIPTOR_INVALID;
                        // Relaxed: clearing an L0 entry under `self.aspace.lock`; TLB flush and
                        // RCU synchronize order table reclamation with walkers and readers.
                        self.publish_unified_top_level(index, invalid, Ordering::Relaxed);
                    }
                    unmapped += 1;

                    // We can safely defer TLB flushing as the consistency manager will not return
                    // the backing page to the PMM until after the tlb is flushed.
                    cm.as_mut().flush_entry(unmap_vaddr, false);
                    self.free_page_table(
                        next_page_table,
                        lower_page.unwrap(),
                        cm.as_mut(),
                        reclaim,
                    );
                }
            } else {
                // Empty entries were already handled and skipped at the top of the loop
                debug_assert!(is_pte_valid(pte));
                ltracef!(
                    "pte {page_table:p}[{index:#x}] = 0 (was phys {:#x})\n",
                    pte & MMU_PTE_OUTPUT_ADDR_MASK
                );
                let pte = if harvest_hw_af && (pte & MMU_PTE_ATTR_AF) == 0 {
                    // Atomically swap with `INVALID` so a concurrent hardware `AF` 0 -> 1 update
                    // is observed rather than lost between loading and clearing the PTE. When `AF`
                    // is already set, hardware (`HA = 1, HD = 0`) never clears `AF` or mutates
                    // other bits under `self.aspace.lock`, so a plain store suffices.
                    swap_pte(&table[index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed)
                } else {
                    update_pte(&table[index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
                    pte
                };

                if harvest && (pte & MMU_PTE_ATTR_AF) != 0 {
                    let pte_addr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                    let paddr = pte_addr + ((cursor.vaddr_rel().0 & (block_size - 1)) as u64);
                    if let Some(page) = pmm::paddr_to_vm_page(PAddr(paddr as usize)) {
                        // SAFETY: `page` is a valid `VmPagePtr` returned by `paddr_to_vm_page` for
                        // a mapped RAM page in `VmPageState::OBJECT` state per caller contract.
                        unsafe { pmm::page_queues().mark_accessed(page) };
                    }
                }

                unmapped += 1;
                cm.as_mut().flush_entry(cursor.vaddr().0, true);
                cursor.consume(block_size);
            }

            index += 1;
        }

        (Ok(()), unmapped)
    }

    /// Allocates, zeroes, and installs a new intermediate page table at `entry`, mirroring the new
    /// entry into an attached unified aspace when installing at the top level.
    ///
    /// Returns `(Ok(()), page_table_paddr)` in registers on success, where `page_table_paddr` is
    /// the physical address of a freshly zeroed `MMU` page table in the physmap, or
    /// `(Err(status), 0)` on allocation failure after advancing `cursor` by one page so cleanup
    /// inspects partially populated subtrees.
    ///
    /// # Safety
    /// `self.aspace` must be initialized after `ARM64_CACHE_FEATURES.zva_size` early-boot setup,
    /// and `entry` must be the `index`-th `INVALID` non-terminal (`L0..L2`) slot of a page table
    /// at level `index_shift` protected by `self.aspace.lock`.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_and_install_page_table(
        &self,
        entry: &Pte,
        index: usize,
        index_shift: u32,
        cursor: &mut MappingCursor<'_>,
    ) -> (Result<(), Status>, u64) {
        let page = match self.alloc_page_table() {
            Ok(page) => page,
            Err(status) => {
                tracef!("failed to allocate page table\n");
                // The mapping wasn't fully updated, yet work here may need to be undone if
                // lower-level page tables were allocated. Consuming a single page makes cleanup
                // treat this range as modified and check the page table for cleanup.
                cursor.consume(page::SIZE);
                return (Err(status), 0);
            }
        };
        // SAFETY: `page` was just allocated for this page table.
        let page_table_paddr = unsafe { page.paddr() }.0 as u64;
        let pt_vaddr = paddr_to_pte_ptr(page_table_paddr);

        ltracef!("allocated page table, vaddr {pt_vaddr:p}, paddr {:#x}\n", page_table_paddr);
        // Odd parity means that the 0 pte entry has correct parity, so assert
        // that here, as it allows us to just zero the page.
        zr::static_assert!(add_parity(0) == 0);
        // SAFETY: `pt_vaddr` is page-aligned in the physmap of size `page::SIZE`, and caller
        // guarantees `ARM64_CACHE_FEATURES.zva_size` was initialized during early boot.
        unsafe { arch_zero_page(pt_vaddr.cast()) };

        // ensure that the zeroing is observable from hardware page table
        // walkers, as we need to do this prior to writing the pte we cannot
        // defer it using the consistency manager.
        dsb_ishst();

        // When new pages are mapped they have their AF set, assuming they are
        // mapped due to being accessed, avoiding an accessed fault. Since new
        // terminal mappings start with AF set, we also start non-terminal
        // mappings with AF set.
        let pte = page_table_paddr | MMU_PTE_L012_DESCRIPTOR_TABLE | MMU_PTE_ATTR_RES_SOFTWARE_AF;
        // To ensure any rcu readers see the zeroed page table use a
        // store-release here, paired with the load-acquire in the reader path.
        // This is technically redundant since the dsb above also synchronized
        // with readers, so the explicit release here is added for clarity.
        update_pte(entry, pte, Ordering::Release);
        if index_shift == MMU_USER_TOP_SHIFT {
            // Set UXNTable on restricted-region L0 entries mirrored into the unified root table so
            // normal-mode EL0 cannot fetch instructions from restricted mappings while preserving
            // read/write access. The restricted root table itself keeps UXNTable clear.
            let u_pte =
                page_table_paddr | MMU_PTE_L012_DESCRIPTOR_TABLE | TableDescriptor::UXN_TABLE_MASK;
            // Release: matches the `tt_virt` updater protocol (and `dsb_ishst()` above) to publish
            // the zeroed child page table before its L0 descriptor becomes visible to walkers.
            self.publish_unified_top_level(index, u_pte, Ordering::Release);
        }

        (Ok(()), page_table_paddr)
    }

    /// Handles `ExistingEntryAction` policy and break-before-make TLB invalidation when mapping
    /// encounters an already-valid leaf PTE.
    #[cold]
    #[inline(never)]
    fn update_existing_leaf_pte(
        entry: &Pte,
        pte: u64,
        new_pte: u64,
        ro: bool,
        existing_action: ExistingEntryAction,
        block_size: usize,
        cursor: &mut MappingCursor<'_>,
        mut cm: Pin<&mut ConsistencyManager<'_, '_>>,
    ) -> Result<(), Status> {
        match existing_action {
            ExistingEntryAction::Error => return Err(Status::ALREADY_EXISTS),
            ExistingEntryAction::Skip => {}
            ExistingEntryAction::Upgrade => {
                let vaddr = cursor.vaddr().0;
                if (pte & MMU_PTE_OUTPUT_ADDR_MASK) == (new_pte & MMU_PTE_OUTPUT_ADDR_MASK) {
                    // Upgrading permissions in place with the same output address acts like a
                    // protect: skip when nothing changes or when permissions would only be
                    // reduced. `new_pte` does not carry `MMU_PTE_RES_PARITY` yet, so strip it
                    // from `pte` before comparing.
                    if !ro && new_pte != (pte & !MMU_PTE_RES_PARITY) {
                        ltrace! {
                            let entry_addr = core::ptr::from_ref(entry).addr();
                            let page_table = core::ptr::from_ref(entry)
                                .with_addr(entry_addr & !(page::SIZE - 1));
                            let index =
                                (entry_addr & (page::SIZE - 1)) / core::mem::size_of::<Pte>();
                            tracef!(
                                "pte {page_table:p}[{index}] = {pte:#x} (paddr {:#x})\n",
                                cursor.paddr().0
                            );
                        }
                        update_pte(entry, new_pte, Ordering::Relaxed);
                        cm.as_mut().flush_entry(vaddr, true);
                    }
                } else {
                    // Output address is changing: perform break-before-make regardless of
                    // ALLOW_BBM or permissions so stale translations are invalidated before
                    // installing `new_pte` and concurrent writes cannot be lost across differing
                    // output addresses.
                    update_pte(entry, MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
                    cm.as_mut().flush_entry(vaddr, true);
                    // Force the flush to complete before installing `new_pte`.
                    cm.as_mut().flush();
                    ltrace! {
                        let entry_addr = core::ptr::from_ref(entry).addr();
                        let page_table =
                            core::ptr::from_ref(entry).with_addr(entry_addr & !(page::SIZE - 1));
                        let index = (entry_addr & (page::SIZE - 1)) / core::mem::size_of::<Pte>();
                        tracef!(
                            "pte {page_table:p}[{index}] = {pte:#x} (paddr {:#x})\n",
                            cursor.paddr().0
                        );
                    }
                    update_pte(entry, new_pte, Ordering::Relaxed);
                    cm.as_mut().map_entry(vaddr, true);
                }
            }
        }
        cursor.consume(block_size);
        Ok(())
    }

    /// Returns both a status, as well as how many new mappings were installed in `page_table`. If
    /// the new mapping count is non-zero, regardless of the error value, the num_mappings field in
    /// the page must be updated by the caller.
    ///
    /// # Safety
    /// `self.aspace` must be initialized after `ARM64_CACHE_FEATURES.zva_size` early-boot setup,
    /// and `page_table` must point to a valid page table allocation protected by
    /// `self.aspace.lock`.
    unsafe fn map_page_table(
        &self,
        attrs: u64,
        ro: bool,
        index_shift: u32,
        page_table: *mut Pte,
        existing_action: ExistingEntryAction,
        cursor: &mut MappingCursor<'_>,
        mut cm: Pin<&mut ConsistencyManager<'_, '_>>,
    ) -> (Result<(), Status>, u32) {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let block_size = 1usize << index_shift;

        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` points to a valid
        // page table under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };
        let index_mask = table.len() - 1;
        let mut index = (cursor.vaddr_rel().0 >> index_shift) & index_mask;
        let mut mapped: u32 = 0;

        while index < table.len() && cursor.size() != 0 {
            let entry = &table[index];
            let mut pte = load_pte(entry, Ordering::Relaxed);

            // if we're at an unaligned address, not trying to map a block, and not at the terminal
            // level, recurse one more level of the page table tree
            let level_valigned = is_rounded(cursor.vaddr_rel().0, block_size);
            let level_paligned = is_rounded(cursor.paddr().0, block_size);
            if !level_valigned
                || !level_paligned
                || cursor.page_remaining() < block_size
                || index_shift > MMU_PTE_DESCRIPTOR_BLOCK_MAX_SHIFT
            {
                debug_assert!(index_shift > page_size_shift);
                // Lookup the next level page table, allocating if required.
                let (page_table_paddr, next_page_table): (u64, *mut Pte) =
                    match pte & MMU_PTE_DESCRIPTOR_MASK {
                        MMU_PTE_DESCRIPTOR_INVALID => {
                            // SAFETY: Caller guarantees `self.aspace` is initialized after early
                            // boot, and `entry` is the `index`-th `INVALID` non-terminal
                            // (`index_shift > page_size_shift`) slot at level `index_shift` under
                            // `self.aspace.lock`.
                            let (res, page_table_paddr) = unsafe {
                                self.alloc_and_install_page_table(entry, index, index_shift, cursor)
                            };
                            if let Err(status) = res {
                                return (Err(status), mapped);
                            }
                            mapped += 1;
                            // Tell the consistency manager that we've mapped an inner node.
                            cm.as_mut().map_entry(cursor.vaddr().0, false);
                            ltracef!(
                                "pte {page_table:p}[{index}] = {:#x}\n",
                                page_table_paddr
                                    | MMU_PTE_L012_DESCRIPTOR_TABLE
                                    | MMU_PTE_ATTR_RES_SOFTWARE_AF
                            );
                            (page_table_paddr, paddr_to_pte_ptr(page_table_paddr))
                        }
                        MMU_PTE_L012_DESCRIPTOR_TABLE => {
                            // Similar to creating a page table, if we map a page lower down in
                            // this hierarchy it will start off as accessed, so set the accessed
                            // flag on the way down.
                            pte |= MMU_PTE_ATTR_RES_SOFTWARE_AF;
                            update_pte(entry, pte, Ordering::Relaxed);
                            let page_table_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                            ltracef!("found page table {page_table_paddr:#x}\n");
                            (page_table_paddr, paddr_to_pte_ptr(page_table_paddr))
                        }
                        MMU_PTE_L012_DESCRIPTOR_BLOCK => {
                            core::hint::cold_path();
                            return (Err(Status::ALREADY_EXISTS), mapped);
                        }
                        _ => panic_unexpected_pte(pte),
                    };
                debug_assert!(!next_page_table.is_null());

                // SAFETY: Caller guarantees `self.aspace` is initialized after early boot, and
                // `next_page_table` points to a valid child page table under `self.aspace.lock`.
                let (ret, lower_mapped) = unsafe {
                    self.map_page_table(
                        attrs,
                        ro,
                        index_shift - (page_size_shift - 3),
                        next_page_table,
                        existing_action,
                        cursor,
                        cm.as_mut(),
                    )
                };
                // Regardless of success or failure we must update the mapping counts.
                if lower_mapped > 0 {
                    let lower_page = pmm::paddr_to_vm_page(PAddr(page_table_paddr as usize));
                    debug_assert!(lower_page.is_some());
                    let lp = lower_page.unwrap();
                    // SAFETY: `self.aspace.lock` protects `lp`'s MMU mapping count.
                    unsafe {
                        lp.set_num_mappings(lp.get_num_mappings() + lower_mapped);
                    }
                }
                if let Err(err) = ret {
                    core::hint::cold_path();
                    return (Err(err), mapped);
                }
            } else {
                let mut new_pte = (cursor.paddr().0 as u64) | attrs;
                if index_shift > page_size_shift {
                    new_pte |= MMU_PTE_L012_DESCRIPTOR_BLOCK;
                } else {
                    new_pte |= MMU_PTE_L3_DESCRIPTOR_PAGE;
                }

                if is_pte_valid(pte) {
                    if let Err(err) = Self::update_existing_leaf_pte(
                        entry,
                        pte,
                        new_pte,
                        ro,
                        existing_action,
                        block_size,
                        cursor,
                        cm.as_mut(),
                    ) {
                        return (Err(err), mapped);
                    }
                } else {
                    // As we are going to transition an entry from INVALID->VALID we must count
                    // this additional mapping. All other cases change VALID->VALID.
                    mapped += 1;
                    ltracef!(
                        "pte {page_table:p}[{index}] = {pte:#x} (paddr {:#x})\n",
                        cursor.paddr().0
                    );
                    update_pte(entry, new_pte, Ordering::Relaxed);

                    // Tell the consistency manager we've mapped a new page.
                    cm.as_mut().map_entry(cursor.vaddr().0, true);
                    cursor.consume(block_size);
                }
            }

            index += 1;
        }

        (Ok(()), mapped)
    }

    /// # Safety
    /// `self.aspace` must be initialized and `page_table` must point to a valid page table
    /// allocation protected by `self.aspace.lock`.
    unsafe fn protect_page_table(
        &self,
        vaddr_in: usize,
        vaddr_rel_in: usize,
        size_in: usize,
        attrs: u64,
        enlarge: ArchUnmapOptions,
        index_shift: u32,
        page_table: *mut Pte,
        mut cm: Pin<&mut ConsistencyManager<'_, '_>>,
    ) -> Result<(), Status> {
        let mut vaddr = vaddr_in;
        let mut vaddr_rel = vaddr_rel_in;
        let mut size = size_in;

        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let block_size = 1usize << index_shift;
        let block_mask = block_size - 1;

        ltracef!(
            "vaddr {vaddr:#x}, vaddr_rel {vaddr_rel:#x}, size {size:#x}, attrs {attrs:#x}, \
             index shift {index_shift}, page_size_shift {page_size_shift}, \
             page_table {page_table:p}\n"
        );

        // vaddr_rel and size must be page aligned
        debug_assert_eq!((vaddr_rel | size) & ((1usize << page_size_shift) - 1), 0);

        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` points to a valid
        // page table under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };

        while size != 0 {
            let vaddr_rem = vaddr_rel & block_mask;
            let chunk_size = core::cmp::min(size, block_size - vaddr_rem);
            let index = vaddr_rel >> index_shift;

            let mut pte = load_pte(&table[index], Ordering::Relaxed);

            // If the input range partially covers a large page, split the page.
            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_BLOCK
                && chunk_size != block_size
            {
                // Splitting a large page may perform break-before-make, and during that window we
                // will have temporarily unmapped beyond our range, so make sure that is permitted.
                if !ALLOW_BBM.load(Ordering::Relaxed) && (enlarge & ARCH_UNMAP_OPTION_ENLARGE) == 0
                {
                    return Err(Status::NOT_SUPPORTED);
                }
                // SAFETY: Caller guarantees `self.aspace` is initialized, and `page_table` and
                // `index` name a valid block descriptor under `self.aspace.lock`.
                unsafe {
                    self.split_large_page(vaddr, index_shift, index, page_table, cm.as_mut())?;
                }
                pte = load_pte(&table[index], Ordering::Relaxed);
            }

            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_TABLE
            {
                let page_table_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let next_page_table = paddr_to_pte_ptr(page_table_paddr);

                // Recurse a level.
                // SAFETY: Caller guarantees `self.aspace` is initialized, and `next_page_table`
                // points to a valid child page table under `self.aspace.lock`.
                unsafe {
                    self.protect_page_table(
                        vaddr,
                        vaddr_rem,
                        chunk_size,
                        attrs,
                        enlarge,
                        index_shift - (page_size_shift - 3),
                        next_page_table,
                        cm.as_mut(),
                    )?;
                }
            } else if is_pte_valid(pte) {
                let new_pte = (pte & !MMU_PTE_PERMISSION_MASK) | attrs;
                ltracef!("pte {page_table:p}[{index:#x}] = {new_pte:#x} was {pte:#x}\n");
                // Skip updating the page table entry if the new value is the same as before.
                if new_pte != pte {
                    update_pte(&table[index], new_pte, Ordering::Relaxed);
                    cm.as_mut().flush_entry(vaddr, true);
                }
            } else {
                ltracef!("page table entry does not exist, index {index:#x}, {pte:#x}\n");
            }
            vaddr = vaddr.wrapping_add(chunk_size);
            vaddr_rel += chunk_size;
            size -= chunk_size;
        }
        Ok(())
    }

    /// Walks `page_table` at level `index_shift` to harvest accessed bits across
    /// `[vaddr, vaddr + size)`.
    ///
    /// Returns `(harvested_size, any_accessed)`, where `any_accessed` is `true` if any visited
    /// descendant or terminal mapping was observed accessed (or retained via software AF).
    ///
    /// # Safety
    /// - `self.aspace` must be an initialized, non-unified `ArmArchVmAspace`, and `page_table`
    ///   must point to a valid page table allocation owned by `self.aspace` and protected by
    ///   `self.aspace.lock`.
    /// - `page_size_shift <= index_shift <= top_index_shift`, and `vaddr` / `vaddr_rel_in` /
    ///   `size` must be page-aligned and lie within the aspace range (`vaddr_rel_in` matching the
    ///   low bits of `vaddr.wrapping_sub(vaddr_base)` at this level).
    /// - Every mapped RAM `VmPage` in the walked range must be owned by a VMO
    ///   (`VmPageState::OBJECT`) and eligible for `PageQueues::mark_accessed`, and unmapping
    ///   unaccessed tables must preserve memory safety without invalidating active kernel
    ///   mappings.
    unsafe fn harvest_accessed_page_table(
        &self,
        ctx: &mut HarvestContext<'_, '_, '_>,
        mut vaddr: usize,
        vaddr_rel_in: usize,
        mut size: usize,
        index_shift: u32,
        page_table: *mut Pte,
    ) -> (usize, bool) {
        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let top_index_shift = self.aspace.top_index_shift.load(Ordering::Relaxed);
        let top_size_shift = self.aspace.top_size_shift.load(Ordering::Relaxed);
        let vaddr_base = self.aspace.vaddr_base.load(Ordering::Relaxed);
        let block_size = 1usize << index_shift;
        let block_mask = block_size - 1;

        // We need to retain top level page table entries and their accessed information in shared
        // aspaces. Since the top level page tables are pre-allocated and the corresponding top
        // level entries copied into unified aspaces, these page tables can never be unmapped,
        // because the copied entries cannot change.
        //
        // Under software AF, we cannot clear the AF bit at the top level too, otherwise we lose
        // information about whether we should recurse further down to potentially reclaim lower
        // level page tables in the next harvest. (Unmapping would have taken care of recursion if
        // we could unmap.) Instead we keep the AF bit sticky at the top level in shared aspaces.
        // Under hardware AF, we skip empty child tables via `num_mappings == 0` instead.
        let retain_shared_entries = index_shift == top_index_shift && self.aspace.is_shared();

        let mut vaddr_rel = vaddr_rel_in;

        // vaddr_rel and size must be page aligned
        debug_assert_eq!((vaddr_rel | size) & ((1usize << page_size_shift) - 1), 0);

        let mut harvested_size = 0usize;
        let mut any_accessed = false;

        let table_page = pmm::paddr_to_vm_page(physmap_to_paddr(VAddr(page_table.addr())))
            .expect("page table physmap address must have VmPage");
        // SAFETY: Caller guarantees `self.aspace` is initialized and `page_table` points to a valid
        // page table under `self.aspace.lock`.
        let table = unsafe { self.page_table_slice(page_table, page_size_shift) };

        while size > 0 && ctx.entry_limit > 0 {
            let _trace = crate::ktrace::begin_scope_cond!(
                LOCAL_KTRACE_ENABLE,
                "kernel:vm",
                "page_table_loop"
            );

            let vaddr_rem = vaddr_rel & block_mask;
            let index = vaddr_rel >> index_shift;

            let mut chunk_size = core::cmp::min(size, block_size - vaddr_rem);

            let mut pte = load_pte(&table[index], Ordering::Relaxed);

            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_BLOCK
                && chunk_size != block_size
            {
                // Ignore large pages, we do not support harvesting accessed bits from them. Having
                // this empty if block simplifies the overall logic.
            } else if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_TABLE
            {
                let page_table_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let pt_pa = PAddr(page_table_paddr as usize);
                debug_assert!(
                    page_table_paddr != 0 && is_physmap_phys_addr(pt_pa),
                    "invalid pte {pte:#x} found in page_table {page_table:p} \
                     at index {index}. updates_enabled {}",
                    self.guard.state().updates_enabled
                );
                let next_page_table = paddr_to_pte_ptr(page_table_paddr);

                let mut lower_page: Option<VmPagePtr> = None;
                let should_recurse = if ctx.use_hw_af {
                    // `FEAT_HAFDBS` sets terminal `AF` without updating intermediate descriptors,
                    // so we skip only empty child tables and propagate liveness bottom-up using
                    // `MMU_PTE_ATTR_RES_SOFTWARE_AF`.
                    let lp =
                        pmm::paddr_to_vm_page(pt_pa).expect("page table paddr must have VmPage");
                    lower_page = Some(lp);
                    // SAFETY: `lp` is a live `VmPage` in `VmPageState::MMU` backing a child table
                    // of non-unified `self.aspace`, whose mapping count is protected by
                    // `self.aspace.lock`.
                    unsafe { lp.get_num_mappings() != 0 }
                } else {
                    // Check for our emulated non-terminal AF so we can potentially skip recursion.
                    (pte & MMU_PTE_ATTR_RES_SOFTWARE_AF) != 0
                };

                let do_unmap = if should_recurse {
                    // SAFETY: Caller guarantees `self.aspace` is initialized and non-unified,
                    // mapped RAM pages are in `VmPageState::OBJECT`, and `next_page_table` is a
                    // valid child page table at `index_shift - (page_size_shift - 3)` protected by
                    // `self.aspace.lock`.
                    let (sub_size, child_accessed) = unsafe {
                        self.harvest_accessed_page_table(
                            ctx,
                            vaddr,
                            vaddr_rem,
                            chunk_size,
                            index_shift - (page_size_shift - 3),
                            next_page_table,
                        )
                    };
                    chunk_size = sub_size;
                    any_accessed |= child_accessed;
                    let lp = *lower_page.get_or_insert_with(|| {
                        pmm::paddr_to_vm_page(pt_pa).expect("page table paddr must have VmPage")
                    });
                    // SAFETY: `lp` is a live `VmPage` in `VmPageState::MMU` backing a child table
                    // of non-unified `self.aspace`, whose mapping count is protected by
                    // `self.aspace.lock`.
                    let lower_empty = unsafe { lp.get_num_mappings() == 0 };

                    if retain_shared_entries {
                        false
                    } else if lower_empty {
                        true
                    } else if ctx.use_hw_af {
                        let vaddr_rel_full = vaddr.wrapping_sub(vaddr_base);
                        let slot_rel_full = vaddr_rel_full & !block_mask;
                        let clamped_start_rel = slot_rel_full.max(ctx.aspace_base_rel);
                        let clamped_end_rel = (slot_rel_full + block_size).min(ctx.aspace_end_rel);
                        let covers_full_slot = clamped_start_rel >= ctx.orig_start_rel
                            && clamped_end_rel <= ctx.orig_end_rel;
                        let reached_slot_end = vaddr_rel_full + chunk_size >= clamped_end_rel;
                        let had_sw_af = (pte & MMU_PTE_ATTR_RES_SOFTWARE_AF) != 0;
                        if ctx.non_terminal_action == NonTerminalAction::FreeUnaccessed
                            && reached_slot_end
                            && covers_full_slot
                        {
                            if child_accessed || had_sw_af {
                                any_accessed = true;
                                if had_sw_af {
                                    pte &= !MMU_PTE_ATTR_RES_SOFTWARE_AF;
                                    update_pte(&table[index], pte, Ordering::Relaxed);
                                }
                                false
                            } else {
                                // Use the full clamped slot range below so reclamation stays valid
                                // even if a prior iteration yielded `self.aspace.lock` mid-slot.
                                true
                            }
                        } else {
                            if child_accessed && !had_sw_af {
                                // Record subtree activity on `Retain` scans and mid-slot lock
                                // yields so a subsequent `FreeUnaccessed` pass preserves the table.
                                pte |= MMU_PTE_ATTR_RES_SOFTWARE_AF;
                                update_pte(&table[index], pte, Ordering::Relaxed);
                            }
                            false
                        }
                    } else {
                        // If we processed till the end of sub page table, and we are not retaining
                        // page tables, then we can clear the AF as we know we will not have to
                        // process entries from this one again.
                        if ((vaddr_rel + chunk_size) >> index_shift) != index
                            && ctx.non_terminal_action != NonTerminalAction::Retain
                        {
                            pte &= !MMU_PTE_ATTR_RES_SOFTWARE_AF;
                            update_pte(&table[index], pte, Ordering::Relaxed);
                        }
                        false
                    }
                } else if retain_shared_entries {
                    false
                } else if ctx.use_hw_af {
                    // Empty child table (`lower_mappings == 0`): reclaim the full clamped slot.
                    true
                } else {
                    ctx.non_terminal_action == NonTerminalAction::FreeUnaccessed
                };

                if do_unmap {
                    let (unmap_vaddr, unmap_size) = if ctx.use_hw_af {
                        let slot_rel_full = vaddr.wrapping_sub(vaddr_base) & !block_mask;
                        let clamped_start_rel = slot_rel_full.max(ctx.aspace_base_rel);
                        let clamped_end_rel = (slot_rel_full + block_size).min(ctx.aspace_end_rel);
                        (
                            vaddr_base.wrapping_add(clamped_start_rel),
                            clamped_end_rel - clamped_start_rel,
                        )
                    } else {
                        (vaddr, chunk_size)
                    };
                    // Unmapping an exact block, which should not need enlarging and hence should
                    // never be able to fail.
                    let mut unmap_cursor =
                        VirtualAddressCursor::new(VAddr(unmap_vaddr), unmap_size);
                    let ok = unmap_cursor
                        .set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift);
                    // This should never fail as the cursor we are building is a subset of the
                    // valid aspace range covering the slot we are reclaiming.
                    debug_assert!(ok);

                    // Under hardware AF, harvest any concurrent `AF` 0 -> 1 updates that landed
                    // between scanning this table and reclaiming it.
                    let unmap_options = if ctx.use_hw_af {
                        ARCH_UNMAP_OPTION_HARVEST
                    } else {
                        ARCH_UNMAP_OPTION_NONE
                    };
                    // SAFETY: Caller guarantees `self.aspace` is initialized and non-unified,
                    // mapped RAM pages are in `VmPageState::OBJECT`, and `next_page_table` points
                    // to a valid child page table under `self.aspace.lock`.
                    let (result, lower_unmapped) = unsafe {
                        self.unmap_page_table(
                            &mut unmap_cursor,
                            unmap_options,
                            CheckForEmptyPt::No,
                            index_shift - (page_size_shift - 3),
                            next_page_table,
                            ctx.cm.as_mut(),
                            Reclaim::Yes,
                        )
                    };
                    assert!(result.is_ok());
                    let lp = lower_page.unwrap_or_else(|| {
                        pmm::paddr_to_vm_page(pt_pa).expect("page table paddr must have VmPage")
                    });
                    // SAFETY: `self.aspace.lock` protects both `lp` and `table_page` counts.
                    unsafe {
                        let cur = lp.get_num_mappings();
                        debug_assert_eq!(cur, lower_unmapped);
                        lp.set_num_mappings(cur - lower_unmapped);
                        update_pte(&table[index], MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
                        if index_shift == top_index_shift {
                            let invalid = MMU_PTE_DESCRIPTOR_INVALID;
                            // Relaxed: clearing an L0 entry under `self.aspace.lock`; TLB flush
                            // and RCU synchronize order reclamation with walkers and readers.
                            self.publish_unified_top_level(index, invalid, Ordering::Relaxed);
                        }
                        table_page.set_num_mappings(table_page.get_num_mappings() - 1);
                    }

                    // We can safely defer TLB flushing as the consistency manager will not return
                    // the backing page to the PMM until after the tlb is flushed.
                    ctx.cm.as_mut().flush_entry(unmap_vaddr, false);
                    self.free_page_table(next_page_table, lp, ctx.cm.as_mut(), Reclaim::Yes);
                }
            } else if is_pte_valid(pte) && (pte & MMU_PTE_ATTR_AF) != 0 {
                let pte_addr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let paddr = pte_addr + (vaddr_rem as u64);

                // Mappings for physical VMOs do not have pages associated with them and so there's
                // no state to update on an access.
                if let Some(page) = pmm::paddr_to_vm_page(PAddr(paddr as usize)) {
                    any_accessed = true;
                    // SAFETY: `page` is a valid `VmPagePtr` returned by `paddr_to_vm_page` for a
                    // mapped RAM page in `VmPageState::OBJECT` state per caller contract.
                    unsafe { pmm::page_queues().mark_accessed(page) };

                    if ctx.terminal_action == TerminalAction::UpdateAgeAndHarvest {
                        if ctx.use_hw_af {
                            // Clear `AF` atomically without a TLB invalidation. Modifying `AF` does
                            // not require break-before-make; a stale TLB entry with `AF = 1` at
                            // most delays observing a repeat access until natural TLB eviction.
                            clear_pte_af(&table[index], Ordering::Relaxed);
                        } else {
                            // Modifying the access flag does not require break-before-make, and
                            // without hardware AF no walker concurrently modifies the PTE.
                            pte &= !MMU_PTE_ATTR_AF;
                            ltracef!("pte {page_table:p}[{index:#x}] = {pte:#x}\n");
                            update_pte(&table[index], pte, Ordering::Relaxed);

                            ctx.cm.as_mut().flush_entry(vaddr, true);
                        }
                    }
                }
            }
            vaddr = vaddr.wrapping_add(chunk_size);
            vaddr_rel += chunk_size;
            size -= chunk_size;

            harvested_size += chunk_size;

            // Each iteration of this loop examines a PTE at the current level. The
            // total number of PTEs examined is limited to avoid holding the aspace lock
            // for too long. However, the remaining limit balance is updated at the end
            // of the loop to ensure that harvesting makes progress, even if the initial
            // limit is too small to reach a terminal PTE.
            if ctx.entry_limit > 1 {
                ctx.entry_limit -= 1;
            } else if !self.aspace.lock.raw_mutex().is_contested() {
                // The entry_limit is either about to be, or already is, 0, but since the lock is
                // not contended we can reset the counter and perform another block of work before
                // checking again.
                ctx.entry_limit = HARVEST_ENTRIES_BETWEEN_UNLOCKS;
            } else {
                // This either changes entry_limit from 1->0, or is a no-op if it was already 0. As
                // the lock is contested this ensures we break out to the parent scope where the
                // lock can be dropped.
                ctx.entry_limit = 0;
            }
        }

        (harvested_size, any_accessed)
    }

    fn protect_pages(
        &self,
        vaddr: usize,
        size: usize,
        attrs: u64,
        enlarge: ArchUnmapOptions,
        vaddr_base: usize,
        cm: Pin<&mut ConsistencyManager<'_, '_>>,
    ) -> Result<(), Status> {
        let vaddr_rel = vaddr.wrapping_sub(vaddr_base);
        let vaddr_rel_max = 1usize << self.aspace.top_size_shift.load(Ordering::Relaxed);
        let asid = self.aspace.asid.load(Ordering::Relaxed);

        ltracef!("vaddr {vaddr:#x}, size {size:#x}, attrs {attrs:#x}, asid {asid:#x}\n");

        if size > vaddr_rel_max || vaddr_rel > vaddr_rel_max - size {
            tracef!(
                "vaddr {vaddr:#x}, size {size:#x} out of range vaddr {vaddr_base:#x}, \
                 size {vaddr_rel_max:#x}\n"
            );
            return Err(Status::INVALID_ARGS);
        }

        local_ktrace!("mmu protect", "vaddr" => vaddr as u64, "size" => size as u64);

        let top_index_shift = self.aspace.top_index_shift.load(Ordering::Relaxed);
        let tt_virt = self.aspace.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        // SAFETY: `tt_virt` is non-null so `self.aspace` is initialized and protected by
        // `self.aspace.lock`.
        unsafe {
            self.protect_page_table(
                vaddr,
                vaddr_rel,
                size,
                attrs,
                enlarge,
                top_index_shift,
                tt_virt,
                cm,
            )
        }
    }

    fn query_locked(&self, vaddr: usize) -> Result<(u64, ArchMmuFlags), Status> {
        self.aspace.canary.assert();
        ltracef!("aspace {:p}, vaddr {vaddr:#x}\n", self.aspace);

        if self.aspace.is_unified() {
            core::hint::cold_path();
            debug_assert!(false, "query called on unified aspace");
            return Err(Status::BAD_STATE);
        }

        let tt_virt = self.aspace.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());

        debug_assert!(self.aspace.is_valid_vaddr(vaddr));
        if !self.aspace.is_valid_vaddr(vaddr) {
            return Err(Status::OUT_OF_RANGE);
        }

        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let mut page_table = tt_virt;
        let mut index_shift = self.aspace.top_index_shift.load(Ordering::Relaxed);
        let mut vaddr_rem = vaddr.wrapping_sub(self.aspace.vaddr_base.load(Ordering::Relaxed));
        loop {
            let index = vaddr_rem >> index_shift;
            vaddr_rem -= index << index_shift;
            // SAFETY: `tt_virt` is non-null so `self.aspace` was initialized (`page_size_shift` is
            // the granule shift), and `page_table` points to a valid page table under
            // `self.aspace.lock`.
            let table = unsafe { self.page_table_slice(page_table, page_size_shift) };
            let pte = load_pte(&table[index], Ordering::Relaxed);
            let descriptor_type = pte & MMU_PTE_DESCRIPTOR_MASK;
            let pte_addr = pte & MMU_PTE_OUTPUT_ADDR_MASK;

            ltracef!(
                "va {vaddr:#x}, index {index}, index_shift {index_shift}, \
                 rem {vaddr_rem:#x}, pte {pte:#x}\n"
            );

            if (pte & MMU_PTE_VALID) == 0 {
                assert!(pte == 0, "invalid pte should be zero {pte:#x}\n");
                return Err(Status::NOT_FOUND);
            }

            let expected_leaf = if index_shift > page_size_shift {
                MMU_PTE_L012_DESCRIPTOR_BLOCK
            } else {
                MMU_PTE_L3_DESCRIPTOR_PAGE
            };
            if descriptor_type == expected_leaf {
                let paddr = pte_addr + (vaddr_rem as u64);
                let mmu_flags = self.aspace.mmu_flags_from_pte(pte);
                ltracef!("va {vaddr:#x}, paddr {paddr:#x}, flags {mmu_flags:#x}\n");
                return Ok((paddr, mmu_flags));
            }

            assert!(
                index_shift > page_size_shift && descriptor_type == MMU_PTE_L012_DESCRIPTOR_TABLE,
                "index_shift {index_shift}, page_size_shift {page_size_shift}, \
                 descriptor_type {descriptor_type:#x}"
            );

            page_table = paddr_to_pte_ptr(pte_addr);
            index_shift -= page_size_shift - 3;
        }
    }

    /// Panic if the page table is not empty.
    ///
    /// `self` borrows the guard for `self.aspace.lock`, so the lock is held for the whole check.
    fn assert_empty_locked(&self) {
        let tt_virt = self.aspace.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        // Check to see if the top level page table is empty. If not the user didn't
        // properly unmap everything before destroying the aspace.
        // SAFETY: `tt_virt` is non-null so `self.aspace` is initialized and protected by
        // `self.aspace.lock`.
        if let Some(index) = unsafe { self.first_used_page_table_entry(tt_virt) } {
            // Walk the page table to find the first leaf mapping holding this page table alive.
            //
            // TODO(https://fxbug.dev/42159319): Once https://fxbug.dev/42159319 is resolved this
            // call, and the entire called method, can be removed.
            let (status_raw, pt_addr, va, pte) = match self.debug_find_first_leaf_mapping() {
                Ok((pt, va, p)) => (zx_status::sys::ZX_OK, pt, va, p),
                Err((st, pt, va, p)) => (st.into_raw(), pt, va, p),
            };
            let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
            // SAFETY: `tt_virt` is non-null so `self.aspace` was initialized (`page_size_shift` is
            // the granule shift), and `tt_virt` is a valid top-level page table allocation under
            // `self.aspace.lock`.
            let top_entry = load_pte(
                &unsafe { self.page_table_slice(tt_virt, page_size_shift) }[index],
                Ordering::Relaxed,
            );
            panic!(
                "top level page table still in use! aspace {:p} pt_pages {} tt_virt {:p} \
                 index {} entry {:x}. Leaf query status {} pt_addr {} vaddr {} entry {:x}\n",
                self.aspace,
                self.aspace.pt_pages.load(Ordering::Relaxed),
                tt_virt,
                index,
                top_entry,
                status_raw,
                pt_addr,
                va,
                pte
            );
        }

        let pt_pages = self.aspace.pt_pages.load(Ordering::Relaxed);
        if pt_pages != 1 {
            panic!(
                "allocated page table count is wrong, aspace {:p} count {} (should be 1)\n",
                self.aspace, pt_pages
            );
        }
    }

    /// Walks the aspace and finds the first leaf mapping that it can, return the virtual address
    /// (in the kernel physmap) of the containing page table, the virtual address of the entry, and
    /// the raw pte value.
    ///
    /// TODO(https://fxbug.dev/42159319): Once https://fxbug.dev/42159319 is resolved this method
    /// can be removed.
    fn debug_find_first_leaf_mapping(&self) -> FirstLeafMappingResult {
        self.aspace.canary.assert();

        let tt_virt = self.aspace.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());

        let page_size_shift = self.aspace.page_size_shift.load(Ordering::Relaxed);
        let count = 1usize << (page_size_shift - 3);
        let mut page_table = tt_virt;
        let mut index_shift = self.aspace.top_index_shift.load(Ordering::Relaxed);
        let mut vaddr: usize = 0;
        loop {
            // SAFETY: `tt_virt` is non-null so `self.aspace` was initialized (`page_size_shift` is
            // the granule shift), and `page_table` points to a valid page table in the physmap
            // protected by `self.aspace.lock`.
            let table = unsafe { self.page_table_slice(page_table, page_size_shift) };
            let mut found: Option<(usize, u64)> = None;
            // Walk the page table until we find an entry.
            for (index, entry) in table.iter().enumerate().take(count) {
                let pte = load_pte(entry, Ordering::Relaxed);
                if pte != MMU_PTE_DESCRIPTOR_INVALID {
                    found = Some((index, pte));
                    break;
                }
            }
            let Some((index, pte)) = found else {
                return Err((Status::NOT_FOUND, 0, 0, 0));
            };
            // Update the virtual address for the index at the current level.
            vaddr += index << index_shift;

            let descriptor_type = pte & MMU_PTE_DESCRIPTOR_MASK;
            let pte_addr = pte & MMU_PTE_OUTPUT_ADDR_MASK;

            // If we have found a leaf mapping, return it.
            let expected_leaf = if index_shift > page_size_shift {
                MMU_PTE_L012_DESCRIPTOR_BLOCK
            } else {
                MMU_PTE_L3_DESCRIPTOR_PAGE
            };
            if descriptor_type == expected_leaf {
                return Ok((page_table.addr(), vaddr, pte));
            }

            // Assume this entry could be corrupted and validate the next table address is valid,
            // and return graceful errors on invalid descriptor types.
            if !is_physmap_phys_addr(PAddr(pte_addr as usize))
                || index_shift <= page_size_shift
                || descriptor_type != MMU_PTE_L012_DESCRIPTOR_TABLE
            {
                return Err((Status::BAD_STATE, page_table.addr(), vaddr, pte));
            }

            page_table = paddr_to_pte_ptr(pte_addr);
            index_shift -= page_size_shift - 3;
        }
    }
}

impl ArmArchVmAspace {
    /// Constructs an `ArmArchVmAspace` in place.
    ///
    /// # Safety
    ///
    /// Same configuration, lifecycle, and `PageAllocFn` preconditions as [`Self::new_from_flags`]
    /// for `(base, size, aspace_type)` and `paf`.
    unsafe fn new(
        base: usize,
        size: usize,
        aspace_type: ArmAspaceType,
        paf: Option<PageAllocFn>,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            canary: fbl::Canary::new(),
            aspace_type,
            role: AtomicU8::new(ArmAspaceRole::Independent as u8),
            asid: AtomicU16::new(MMU_ARM64_UNUSED_ASID),
            top_size_shift: AtomicU32::new(0),
            top_index_shift: AtomicU32::new(0),
            page_size_shift: AtomicU32::new(0),
            vaddr_base: AtomicUsize::new(0),
            tt_phys: AtomicU64::new(0),
            tt_virt: AtomicPtr::new(core::ptr::null_mut()),
            tt_page: AtomicPtr::new(core::ptr::null_mut()),
            base,
            size,
            shared_aspace: AtomicPtr::new(core::ptr::null_mut()),
            restricted_aspace: AtomicPtr::new(core::ptr::null_mut()),
            test_page_alloc_func: paf,
            accessed_since_last_check: AtomicBool::new(false),
            num_active_cpus: AtomicU32::new(0),
            pt_pages: AtomicUsize::new(0),
            rcu: SimpleGenerational::new(),
            lock <- KMutex::init(),
            state: AspaceLockedState {
                num_references: 0,
                updates_enabled: true,
                unified_asid: MMU_ARM64_UNUSED_ASID,
                unified_tt_virt: None,
            }
            .into(),
        })
    }

    /// Constructs an `ArmArchVmAspace` in place using architectural aspace flags.
    ///
    /// # Safety
    ///
    /// - At most one of `ARCH_ASPACE_FLAG_KERNEL` and `ARCH_ASPACE_FLAG_GUEST` may be set in
    ///   `mmu_flags`.
    /// - `(base, size, mmu_flags)` must define a valid ARM64 address space configuration, and the
    ///   caller must uphold the lifecycle invariants: operational methods must not be called before
    ///   an `init*` method succeeds or after `destroy`, and whenever any `init*` method has been
    ///   called (even if it failed), all mappings must be cleaned up as required and `destroy` must
    ///   be called before the `ArmArchVmAspace` is dropped.
    /// - If `paf` is `Some`, it must be safe for `ArmArchVmAspace` to invoke whenever it allocates
    ///   page tables (including while `self.lock` is held, so it must not re-enter
    ///   `ArmArchVmAspace`, violate lock ordering, or unwind), requiring at most that `p` and `pa`
    ///   are non-null, valid, aligned, and non-overlapping for writes. Whenever `paf` returns
    ///   `Ok(())`, it must write a non-null, freshly allocated, exclusively owned, non-loaned,
    ///   unlinked, physmap-mapped PMM `VmPage` pointer in `ALLOC` state to `*p` and its matching
    ///   physical address (`*pa == page.paddr()`) to `*pa`, transferring ownership of that page to
    ///   `self`.
    pub unsafe fn new_from_flags(
        base: usize,
        size: usize,
        mmu_flags: ArchAspaceFlags,
        paf: Option<PageAllocFn>,
    ) -> impl PinInit<Self> {
        // SAFETY: Caller upholds this function's configuration, flag mutual-exclusivity,
        // lifecycle, and `PageAllocFn` preconditions.
        unsafe { Self::new(base, size, aspace_type_from_flags(mmu_flags), paf) }
    }

    #[inline(always)]
    fn tt_page_ptr(&self) -> Option<VmPagePtr> {
        // SAFETY: Non-null values in `self.tt_page` always come from a valid `VmPagePtr`.
        unsafe { VmPagePtr::from_raw(self.tt_page.load(Ordering::Relaxed)) }
    }

    #[inline(always)]
    fn role_val(&self) -> u8 {
        self.role.load(Ordering::Relaxed)
    }

    /// Return if an aspace is shared.
    #[inline(always)]
    fn is_shared(&self) -> bool {
        self.role_val() == (ArmAspaceRole::Shared as u8)
    }

    /// Return if an aspace is restricted.
    #[inline(always)]
    fn is_restricted(&self) -> bool {
        self.role_val() == (ArmAspaceRole::Restricted as u8)
    }

    /// Return if an aspace is unified.
    #[inline(always)]
    fn is_unified(&self) -> bool {
        self.role_val() == (ArmAspaceRole::Unified as u8)
    }

    /// Returns whether this address space uses hardware Access Flag management (`TCR_EL1.HA`).
    /// Guest stage-2 tables use `VTCR_EL2` and remain on software AF management.
    #[inline(always)]
    fn uses_hw_af(&self) -> bool {
        self.aspace_type == ArmAspaceType::User && hw_af_enabled()
    }

    #[inline(always)]
    fn is_valid_vaddr(&self, vaddr: usize) -> bool {
        self.size > 0 && vaddr >= self.base && vaddr <= self.base + (self.size - 1)
    }

    fn mmu_flags_from_pte(&self, pte: u64) -> ArchMmuFlags {
        match self.aspace_type {
            ArmAspaceType::User | ArmAspaceType::Kernel => s1_pte_attr_to_mmu_flags(pte),
            ArmAspaceType::Guest => s2_pte_attr_to_mmu_flags(pte),
        }
    }

    fn mmu_params_from_flags(&self, mmu_flags: ArchMmuFlags) -> u64 {
        match self.aspace_type {
            ArmAspaceType::User => {
                // User pages are marked non global
                mmu_flags_to_s1_pte_attr(mmu_flags) | MMU_PTE_ATTR_NON_GLOBAL
            }
            ArmAspaceType::Kernel => mmu_flags_to_s1_pte_attr(mmu_flags),
            ArmAspaceType::Guest => mmu_flags_to_s2_pte_attr(mmu_flags),
        }
    }

    /// # Safety
    /// `self` must be initialized, and caller must hold `reader` keeping `page_table` and any
    /// reachable child page tables live for the duration of the walk.
    unsafe fn mark_accessed_page_table(
        &self,
        reader: &AutoSimpleGenerationalReader<'_>,
        mut vaddr: usize,
        vaddr_rel_in: usize,
        mut size: usize,
        index_shift: u32,
        page_table: *const Pte,
    ) {
        let page_size_shift = self.page_size_shift.load(Ordering::Relaxed);
        let block_size = 1usize << index_shift;
        let block_mask = block_size - 1;

        let mut vaddr_rel = vaddr_rel_in;

        // vaddr_rel and size must be page aligned
        debug_assert_eq!((vaddr_rel | size) & ((1usize << page_size_shift) - 1), 0);

        // SAFETY: Caller guarantees `self` is initialized (`page_size_shift` is the granule shift)
        // and holds `reader` ensuring `page_table` stays valid across the walk.
        let table = unsafe { rcu_page_table_slice(reader, page_table, page_size_shift) };

        while size != 0 {
            let vaddr_rem = vaddr_rel & block_mask;
            let chunk_size = core::cmp::min(size, block_size - vaddr_rem);
            let index = vaddr_rel >> index_shift;

            // In the case where this ends up being a reference to another table we load-acquire to
            // ensure the contents of the table reflect the order it became visible to us. This
            // matches the release performed when mapping in new page tables.
            let mut orig_pte = load_pte(&table[index], Ordering::Acquire);
            let mut pte = orig_pte;

            if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_BLOCK
                && chunk_size != block_size
            {
                // Ignore large pages as we don't support modifying their access flags. Having this
                // empty if block simplifies the overall logic.
            } else if index_shift > page_size_shift
                && (pte & MMU_PTE_DESCRIPTOR_MASK) == MMU_PTE_L012_DESCRIPTOR_TABLE
            {
                // Set the software bit we use to represent that this page table has been accessed.
                pte |= MMU_PTE_ATTR_RES_SOFTWARE_AF;

                // The result of the compare exchange is ignored as in the unlikely event we have
                // raced with some other page table operation then we will just take another
                // accessed fault. `Ordering::Relaxed` is sufficient because setting the software AF
                // bit does not publish any dependent memory writes.
                if !compare_exchange_pte(&table[index], &mut orig_pte, pte, Ordering::Relaxed) {
                    VM_MMU_SET_AF_FAIL.add(1);
                }
                let page_table_paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let next_page_table: *const Pte = core::ptr::with_exposed_provenance(
                    paddr_to_physmap(PAddr(page_table_paddr as usize)).0,
                );
                // SAFETY: Caller guarantees `self` is initialized, load-acquire synchronized with
                // table installation, and `reader` keeps it live.
                unsafe {
                    self.mark_accessed_page_table(
                        reader,
                        vaddr,
                        vaddr_rem,
                        chunk_size,
                        index_shift - (page_size_shift - 3),
                        next_page_table,
                    );
                }
            } else if is_pte_valid(pte) && (pte & MMU_PTE_ATTR_AF) == 0 {
                pte |= MMU_PTE_ATTR_AF;

                // The result of the compare exchange is ignored as in the unlikely event we have
                // raced with some other page table operation then we will just take another
                // accessed fault. `Ordering::Relaxed` is sufficient because setting the hardware AF
                // bit does not publish any dependent memory writes.
                if !compare_exchange_pte(&table[index], &mut orig_pte, pte, Ordering::Relaxed) {
                    VM_MMU_SET_AF_FAIL.add(1);
                }
            }
            vaddr = vaddr.wrapping_add(chunk_size);
            vaddr_rel += chunk_size;
            size -= chunk_size;
        }
    }

    /// Returns the physical address of the root translation table.
    pub fn arch_table_phys(&self) -> u64 {
        self.tt_phys.load(Ordering::Relaxed)
    }

    /// Returns the ASID or VMID currently assigned to this address space.
    pub fn arch_asid(&self) -> u16 {
        self.asid.load(Ordering::Relaxed)
    }

    /// Sets the ASID or VMID assigned to this address space.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    /// - `self` is an initialized, undestroyed guest (`ArmAspaceType::Guest`) address space with
    ///   no mappings installed yet, and no concurrent operations on `self` race with this call
    ///   (establishing happens-before any subsequent operations on `self`).
    /// - The kernel is executing at EL2 with `FEAT_VHE` enabled.
    /// - `asid` is non-zero (`0` is reserved for the host and `MMU_ARM64_UNUSED_ASID` is invalid)
    ///   and fits within the active hardware VMID width (`1..=u8::MAX as u16`, or `1..u16::MAX`
    ///   when 16-bit VMIDs are enabled in `VTCR_EL2.VS`).
    /// - While `self` can be entered by a VCPU (`HCR_EL2.VM == 1`), `asid` does not collide with
    ///   any VMID concurrently assigned to another live guest `ArmArchVmAspace`.
    pub unsafe fn arch_set_asid(&self, asid: u16) {
        self.asid.store(asid, Ordering::Relaxed);
    }

    /// Returns a page-aligned candidate virtual address starting at `base`.
    pub fn pick_spot(
        &self,
        base: usize,
        _end: usize,
        _align: usize,
        _size: usize,
        _mmu_flags: ArchMmuFlags,
    ) -> usize {
        self.canary.assert();
        page::round_up(base)
    }

    // Keep ThinLTO from inlining `KMutexGuard` lockdep acquire/release into every `.query()`
    // caller once called directly without the FFI shim.
    /// Queries the physical address and architectural MMU flags mapped at `vaddr`.
    #[inline(never)]
    pub fn query(&self, vaddr: usize) -> Result<(u64, ArchMmuFlags), Status> {
        lock!(let al = self.lock_lock());
        let locked = LockedAspace::new(self, &al);
        locked.query_locked(vaddr)
    }

    /// Maps `count` contiguous physical pages starting at `paddr` to `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, non-unified `ArmArchVmAspace` (after early-boot
    ///   `ARM64_CACHE_FEATURES.zva_size` setup); calling on a unified aspace would mutate
    ///   `restricted`'s aliased page tables and `tt_page` mapping counts without holding
    ///   `restricted.lock`.
    /// - `count * page::SIZE` must not overflow `usize`, and `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `[self.base, self.base + self.size)`.
    /// - Mapping `[paddr, paddr + count * page::SIZE)` at `vaddr` with `mmu_flags` must preserve
    ///   memory safety and valid physical page ownership without aliasing active kernel mappings.
    pub unsafe fn map_contiguous(
        &self,
        vaddr: usize,
        paddr: u64,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        self.canary.assert();
        ltracef!("vaddr {vaddr:#x} paddr {paddr:#x} count {count} flags {mmu_flags:#x}\n");

        assert!(!self.tt_virt.load(Ordering::Relaxed).is_null());

        debug_assert!(self.is_valid_vaddr(vaddr));
        if !self.is_valid_vaddr(vaddr) {
            return Err(Status::OUT_OF_RANGE);
        }

        if (mmu_flags & ARCH_MMU_FLAG_PERM_READ) == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 && arch_mmu_flags_uncached(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        // paddr and vaddr must be aligned.
        debug_assert!(page::is_page_rounded(vaddr));
        debug_assert!(page::is_page_rounded(paddr as usize));
        if !page::is_page_rounded(vaddr) || !page::is_page_rounded(paddr as usize) {
            return Err(Status::INVALID_ARGS);
        }

        if count == 0 {
            return Ok(());
        }

        let map_size = count.saturating_mul(page::SIZE);

        {
            lock!(let a = self.lock_lock());
            assert!(a.state().updates_enabled);
            if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0
                || self.aspace_type == ArmAspaceType::Guest
            {
                // The icache gets synced both for executable mappings, which is the expected case,
                // as well as for any physmap-backed guest mapping. For guest mappings we
                // additionally need to clean the cache fully to PoC (not just PoU as required for
                // icache consistency) as guests, who can disable their Stage-1 caches at will,
                // could otherwise see stale data that hasn't been written back to memory yet.
                let mut cache_cm = ArmVmICacheConsistencyManager::default();
                if self.aspace_type == ArmAspaceType::Guest {
                    cache_cm.force_clean_to_poc();
                }
                for idx in 0..count {
                    let page_paddr = paddr.wrapping_add(idx.wrapping_mul(page::SIZE) as u64);
                    if is_physmap_page_mapped(page_paddr) {
                        let kva = paddr_to_physmap(PAddr(page_paddr as usize)).0;
                        // SAFETY: `is_physmap_page_mapped` verified `[kva, kva + page::SIZE)` is
                        // mapped in the kernel physmap.
                        unsafe { cache_cm.sync_addr(kva, page::SIZE) };
                    }
                }
            }
            let attrs = self.mmu_params_from_flags(mmu_flags);

            let locked = LockedAspace::new(self, &a);
            stack_pin_init!(let cm = ConsistencyManager::new(&locked));
            let paddrs = [PAddr(paddr as usize)];
            let mut cursor = MappingCursor::new(&paddrs, map_size, VAddr(vaddr));
            let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);
            let top_size_shift = self.top_size_shift.load(Ordering::Relaxed);
            if !cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift) {
                return Err(Status::OUT_OF_RANGE);
            }
            let ro = (mmu_flags & ARCH_MMU_FLAG_PERM_RWX_MASK) == ARCH_MMU_FLAG_PERM_READ;
            let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
            let tt_virt = self.tt_virt.load(Ordering::Relaxed);
            assert!(!tt_virt.is_null());
            // SAFETY: Caller guarantees `self` is initialized after early boot, and `tt_virt` is
            // non-null and protected by `self.lock`.
            let (status, lower_mapped) = unsafe {
                locked.map_page_table(
                    attrs,
                    ro,
                    top_index_shift,
                    tt_virt,
                    ExistingEntryAction::Error,
                    &mut cursor,
                    cm.as_mut(),
                )
            };
            let tt_page = self.tt_page_ptr().expect("tt_page must be initialized");
            // SAFETY: `self.lock` protects `tt_page`'s MMU mapping count.
            unsafe {
                tt_page.set_num_mappings(tt_page.get_num_mappings() + lower_mapped);
            }
            if !self.accessed_since_last_check.load(Ordering::Relaxed) {
                self.accessed_since_last_check.store(true, Ordering::Relaxed);
            }
            if let Err(err) = status {
                let mut unmap_cursor = cursor.processed_range();
                if unmap_cursor.size() > 0 {
                    // SAFETY: Caller guarantees `self` is initialized, and `tt_virt` is non-null
                    // and protected by `self.lock`.
                    let (unmap_status, unmapped) = unsafe {
                        locked.unmap_page_table(
                            &mut unmap_cursor,
                            ARCH_UNMAP_OPTION_NONE,
                            CheckForEmptyPt::Yes,
                            top_index_shift,
                            tt_virt,
                            cm.as_mut(),
                            Reclaim::No,
                        )
                    };
                    debug_assert!(unmap_status.is_ok());
                    // SAFETY: `self.lock` protects `tt_page`'s MMU mapping count.
                    unsafe {
                        tt_page.set_num_mappings(tt_page.get_num_mappings() - unmapped);
                    }
                }
                return Err(err);
            }
            debug_assert_eq!(cursor.size(), 0);
        }

        #[cfg(sanitize = "address")]
        if self.aspace_type == ArmAspaceType::Kernel {
            // SAFETY: `vaddr..vaddr + map_size` was just mapped into the kernel address space.
            unsafe { crate::instrumentation::asan::asan_map_shadow_for(vaddr, map_size) };
        }

        Ok(())
    }

    /// Maps physical pages in `phys` starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, non-unified `ArmArchVmAspace` (after early-boot
    ///   `ARM64_CACHE_FEATURES.zva_size` setup); calling on a unified aspace would mutate
    ///   `restricted`'s aliased page tables and `tt_page` mapping counts without holding
    ///   `restricted.lock`.
    /// - `phys.len() * page::SIZE` must not overflow `usize`, and
    ///   `[vaddr, vaddr + phys.len() * page::SIZE)` must lie within
    ///   `[self.base, self.base + self.size)`.
    /// - Mapping `phys` at `vaddr` with `mmu_flags` and `existing_action` must preserve memory
    ///   safety and valid physical page ownership without invalidating or aliasing active kernel
    ///   mappings.
    pub unsafe fn map(
        &self,
        vaddr: usize,
        phys: &[PAddr],
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        let count = phys.len();
        self.canary.assert();
        ltracef!("vaddr {vaddr:#x} count {count} flags {mmu_flags:#x}\n");

        assert!(!self.tt_virt.load(Ordering::Relaxed).is_null());
        debug_assert!(
            self.aspace_type != ArmAspaceType::Kernel
                || existing_action != ExistingEntryAction::Upgrade
        );

        debug_assert!(self.is_valid_vaddr(vaddr));
        if !self.is_valid_vaddr(vaddr) {
            return Err(Status::OUT_OF_RANGE);
        }
        for &pa in phys {
            debug_assert!(page::is_page_rounded(pa.0));
            if !page::is_page_rounded(pa.0) {
                return Err(Status::INVALID_ARGS);
            }
        }

        if (mmu_flags & ARCH_MMU_FLAG_PERM_READ) == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 && arch_mmu_flags_uncached(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        // vaddr must be aligned.
        debug_assert!(page::is_page_rounded(vaddr));
        if !page::is_page_rounded(vaddr) {
            return Err(Status::INVALID_ARGS);
        }

        if count == 0 {
            return Ok(());
        }

        {
            lock!(let a = self.lock_lock());
            assert!(a.state().updates_enabled);
            if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0
                || self.aspace_type == ArmAspaceType::Guest
            {
                let mut cache_cm = ArmVmICacheConsistencyManager::default();
                if self.aspace_type == ArmAspaceType::Guest {
                    // See comment in map_contiguous for why we do this for guest mappings.
                    cache_cm.force_clean_to_poc();
                }
                for &pa in phys {
                    // Ignore non-physmap pages, such as passed-through device MMIO ranges or
                    // reserved firmware runtime regions.
                    if !is_physmap_page_mapped(pa.0 as u64) {
                        continue;
                    }
                    let kva = paddr_to_physmap(pa).0;
                    // SAFETY: `is_physmap_page_mapped` verified `[kva, kva + page::SIZE)` is
                    // mapped in the kernel physmap.
                    unsafe { cache_cm.sync_addr(kva, page::SIZE) };
                }
            }
            let attrs = self.mmu_params_from_flags(mmu_flags);

            let locked = LockedAspace::new(self, &a);
            stack_pin_init!(let cm = ConsistencyManager::new(&locked));
            let mut cursor = MappingCursor::new(phys, page::SIZE, VAddr(vaddr));
            let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);
            let top_size_shift = self.top_size_shift.load(Ordering::Relaxed);
            if !cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift) {
                return Err(Status::OUT_OF_RANGE);
            }
            let ro = (mmu_flags & ARCH_MMU_FLAG_PERM_RWX_MASK) == ARCH_MMU_FLAG_PERM_READ;
            let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
            let tt_virt = self.tt_virt.load(Ordering::Relaxed);
            assert!(!tt_virt.is_null());
            // SAFETY: Caller guarantees `self` is initialized after early boot, and `tt_virt` is
            // non-null and protected by `self.lock`.
            let (status, lower_mapped) = unsafe {
                locked.map_page_table(
                    attrs,
                    ro,
                    top_index_shift,
                    tt_virt,
                    existing_action,
                    &mut cursor,
                    cm.as_mut(),
                )
            };
            let tt_page = self.tt_page_ptr().expect("tt_page must be initialized");
            // SAFETY: `self.lock` protects `tt_page`'s MMU mapping count.
            unsafe {
                tt_page.set_num_mappings(tt_page.get_num_mappings() + lower_mapped);
            }
            if !self.accessed_since_last_check.load(Ordering::Relaxed) {
                self.accessed_since_last_check.store(true, Ordering::Relaxed);
            }
            if let Err(err) = status {
                let mut unmap_cursor = cursor.processed_range();
                if unmap_cursor.size() > 0 {
                    // SAFETY: Caller guarantees `self` is initialized, and `tt_virt` is non-null
                    // and protected by `self.lock`.
                    let (unmap_status, unmapped) = unsafe {
                        locked.unmap_page_table(
                            &mut unmap_cursor,
                            ARCH_UNMAP_OPTION_NONE,
                            CheckForEmptyPt::Yes,
                            top_index_shift,
                            tt_virt,
                            cm.as_mut(),
                            Reclaim::No,
                        )
                    };
                    debug_assert!(unmap_status.is_ok());
                    // SAFETY: `self.lock` protects `tt_page`'s MMU mapping count.
                    unsafe {
                        tt_page.set_num_mappings(tt_page.get_num_mappings() - unmapped);
                    }
                }
                return Err(err);
            }
            debug_assert_eq!(cursor.size(), 0);
        }

        #[cfg(sanitize = "address")]
        if self.aspace_type == ArmAspaceType::Kernel {
            // SAFETY: The kernel range starting at `vaddr` was just mapped into kernel space.
            unsafe {
                crate::instrumentation::asan::asan_map_shadow_for(
                    vaddr,
                    count.saturating_mul(page::SIZE),
                );
            }
        }

        Ok(())
    }

    /// Unmaps `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, non-unified `ArmArchVmAspace`; calling on a unified aspace
    ///   would mutate `restricted`'s aliased page tables and `tt_page` mapping counts without
    ///   holding `restricted.lock`.
    /// - `count * page::SIZE` must not overflow `usize`, and `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `[self.base, self.base + self.size)`.
    /// - Unmapping `[vaddr, vaddr + count * page::SIZE)` with `unmap_options` must preserve memory
    ///   safety and valid physical page ownership without invalidating active kernel virtual
    ///   mappings.
    pub unsafe fn unmap(
        &self,
        vaddr: usize,
        count: usize,
        unmap_options: ArchUnmapOptions,
    ) -> Result<(), Status> {
        self.canary.assert();
        ltracef!("vaddr {vaddr:#x} count {count}\n");

        assert!(!self.tt_virt.load(Ordering::Relaxed).is_null());

        debug_assert!(self.is_valid_vaddr(vaddr));

        if !self.is_valid_vaddr(vaddr) {
            return Err(Status::OUT_OF_RANGE);
        }

        debug_assert!(page::is_page_rounded(vaddr));
        if !page::is_page_rounded(vaddr) {
            return Err(Status::INVALID_ARGS);
        }

        lock!(let a = self.lock_lock());

        assert!(a.state().updates_enabled);
        let locked = LockedAspace::new(self, &a);
        stack_pin_init!(let cm = ConsistencyManager::new(&locked));
        let mut cursor = VirtualAddressCursor::new(VAddr(vaddr), count.saturating_mul(page::SIZE));
        let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);
        let top_size_shift = self.top_size_shift.load(Ordering::Relaxed);
        if !cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift) {
            return Err(Status::OUT_OF_RANGE);
        }
        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let tt_virt = self.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        // SAFETY: Caller guarantees `self` is initialized, and `tt_virt` is non-null and protected
        // by `self.lock`.
        let (ret, lower_unmapped) = unsafe {
            locked.unmap_page_table(
                &mut cursor,
                unmap_options,
                CheckForEmptyPt::No,
                top_index_shift,
                tt_virt,
                cm.as_mut(),
                Reclaim::No,
            )
        };
        let tt_page = self.tt_page_ptr().expect("tt_page must be initialized");
        // SAFETY: `self.lock` protects `tt_page`'s MMU mapping count.
        unsafe {
            tt_page.set_num_mappings(tt_page.get_num_mappings() - lower_unmapped);
        }

        debug_assert!(cursor.size() == 0 || ret.is_err());

        ret
    }

    /// Updates protection attributes on `count` pages starting at `vaddr`.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, non-unified `ArmArchVmAspace`; calling on a unified aspace
    ///   would mutate `restricted`'s aliased page tables and `tt_page` mapping counts without
    ///   holding `restricted.lock`.
    /// - `count * page::SIZE` must not overflow `usize`, and `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `[self.base, self.base + self.size)`.
    /// - Updating permissions on `[vaddr, vaddr + count * page::SIZE)` with `mmu_flags` and
    ///   `enlarge` must preserve memory safety and valid page ownership without invalidating active
    ///   kernel virtual mappings.
    pub unsafe fn protect(
        &self,
        vaddr: usize,
        count: usize,
        mmu_flags: ArchMmuFlags,
        enlarge: ArchUnmapOptions,
    ) -> Result<(), Status> {
        self.canary.assert();

        if !self.is_valid_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }

        if !page::is_page_rounded(vaddr) {
            return Err(Status::INVALID_ARGS);
        }

        if (mmu_flags & ARCH_MMU_FLAG_PERM_READ) == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 && arch_mmu_flags_uncached(mmu_flags) {
            return Err(Status::INVALID_ARGS);
        }

        // The stage 2 data and instructions aborts do not contain sufficient information for us to
        // resolve permission faults, and these kinds of faults generate a hard error. As such we
        // cannot safely perform protections and instead upgrade any protect to a complete unmap,
        // therefore causing a regular translation fault that we can handle to repopulate the
        // correct mapping.
        if self.aspace_type == ArmAspaceType::Guest {
            // SAFETY: Caller upholds safety invariants for updating `[vaddr, vaddr + count *
            // page::SIZE)` in this initialized guest stage-2 address space.
            return unsafe { self.unmap(vaddr, count, ARCH_UNMAP_OPTION_ENLARGE) };
        }

        lock!(let a = self.lock_lock());
        assert!(a.state().updates_enabled);
        let locked = LockedAspace::new(self, &a);
        if (mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
            // If mappings are going to become executable then we first need to sync their caches.
            // Unfortunately this needs to be done on kernel virtual addresses to avoid taking
            // translation faults, and so we need to first query for the physical address to then
            // get the kernel virtual address in the physmap.
            // This sync could be more deeply integrated into protect_pages, but making existing
            // regions executable is very uncommon operation and so we keep it simple.
            VM_MMU_PROTECT_MAKE_EXECUTE_CALLS.add(1);
            let mut cache_cm = ArmVmICacheConsistencyManager::default();
            let mut pages_synced: i64 = 0;
            for idx in 0..count {
                let page_va = vaddr.wrapping_add(idx.wrapping_mul(page::SIZE));
                if let Ok((paddr, flags)) = locked.query_locked(page_va)
                    && (flags & ARCH_MMU_FLAG_PERM_EXECUTE) == 0
                    && is_physmap_page_mapped(paddr)
                {
                    let kva = paddr_to_physmap(PAddr(paddr as usize)).0;
                    // SAFETY: `is_physmap_page_mapped` verified `[kva, kva + page::SIZE)` is
                    // mapped in the kernel physmap.
                    unsafe { cache_cm.sync_addr(kva, page::SIZE) };
                    pages_synced += 1;
                }
            }
            VM_MMU_PROTECT_MAKE_EXECUTE_PAGES.add(pages_synced);
        }

        let attrs = self.mmu_params_from_flags(mmu_flags);
        let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);

        stack_pin_init!(let cm = ConsistencyManager::new(&locked));
        locked.protect_pages(
            vaddr,
            count.saturating_mul(page::SIZE),
            attrs,
            enlarge,
            vaddr_base,
            cm,
        )
    }

    /// Harvests accessed bits across `count` pages starting at `vaddr`.
    ///
    /// # Safety
    /// `self` must be an initialized non-unified `ArmArchVmAspace`, every mapped RAM `VmPage` in
    /// `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO (`VmPageState::OBJECT`) and
    /// eligible for `PageQueues::mark_accessed`, and harvesting or unmapping mappings with
    /// `non_terminal_action` and `terminal_action` must preserve memory safety and valid physical
    /// page ownership without invalidating active kernel virtual mappings.
    pub unsafe fn harvest_accessed(
        &self,
        vaddr: usize,
        count: usize,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) -> Result<(), Status> {
        crate::vm::vm::vm_ktrace_duration!(
            2,
            "ArmArchVmAspace::HarvestAccessed",
            "vaddr" => vaddr as u64,
            "count" => count as u64
        );
        self.canary.assert();

        if !page::is_page_rounded(vaddr) || !self.is_valid_vaddr(vaddr) {
            return Err(Status::INVALID_ARGS);
        }

        // Harvesting is done on the restricted and shared aspaces that form the unified aspace,
        // never directly on the unified aspace.
        debug_assert!(!self.is_unified());

        // Avoid preemption while "involuntarily" holding the arch aspace lock during
        // access harvesting. The harvest loop below is O(n), however, the amount of
        // work performed with the lock held and preemption disabled is limited. Other
        // O(n) operations under this lock are opt-in by the user (e.g. map, protect)
        // and are performed with preemption enabled.

        let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);
        let vaddr_rel = vaddr.wrapping_sub(vaddr_base);
        let vaddr_rel_max = 1usize << self.top_size_shift.load(Ordering::Relaxed);
        let size = count.saturating_mul(page::SIZE);

        if size > vaddr_rel_max || vaddr_rel > vaddr_rel_max - size {
            tracef!(
                "vaddr {vaddr:#x}, size {size:#x} out of range vaddr {vaddr_base:#x}, \
                 size {vaddr_rel_max:#x}\n"
            );
            return Err(Status::INVALID_ARGS);
        }

        local_ktrace!("mmu harvest accessed", "vaddr" => vaddr as u64, "size" => size as u64);

        let orig_start_rel = vaddr_rel;
        let orig_end_rel = vaddr_rel + size;
        let aspace_base_rel = self.base.wrapping_sub(vaddr_base);
        let aspace_end_rel = aspace_base_rel + self.size;
        let use_hw_af = self.uses_hw_af();
        let mut remaining_size = size;
        let mut current_vaddr = vaddr;
        let mut current_vaddr_rel = vaddr_rel;

        while remaining_size != 0 {
            // Release and re-acquire the lock to let contending threads have a chance
            // to acquire the arch aspace lock between iterations.
            lock!(let guard = self.lock_lock());
            let _trace = crate::ktrace::begin_scope_cond!(
                LOCAL_KTRACE_ENABLE,
                "kernel:vm",
                "harvest_loop",
                "remaining_size" => remaining_size as u64
            );
            let locked = LockedAspace::new(self, &guard);
            stack_pin_init!(let cm = ConsistencyManager::new(&locked));
            let mut ctx = HarvestContext {
                entry_limit: HARVEST_ENTRIES_BETWEEN_UNLOCKS,
                orig_start_rel,
                orig_end_rel,
                aspace_base_rel,
                aspace_end_rel,
                non_terminal_action,
                terminal_action,
                use_hw_af,
                cm,
            };
            let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
            let tt_virt = self.tt_virt.load(Ordering::Relaxed);
            assert!(!tt_virt.is_null());
            // SAFETY: Caller guarantees `self` is initialized and non-unified, mapped RAM pages
            // are in `VmPageState::OBJECT`, and `tt_virt` is non-null and protected by `self.lock`.
            let (harvested_size, _) = unsafe {
                locked.harvest_accessed_page_table(
                    &mut ctx,
                    current_vaddr,
                    current_vaddr_rel,
                    remaining_size,
                    top_index_shift,
                    tt_virt,
                )
            };
            debug_assert!(harvested_size > 0);
            debug_assert!(harvested_size <= remaining_size);

            remaining_size -= harvested_size;
            current_vaddr = current_vaddr.wrapping_add(harvested_size);
            current_vaddr_rel += harvested_size;
        }

        Ok(())
    }

    /// Sets hardware/software accessed flags on PTEs covering
    /// `[vaddr, vaddr + count * page::SIZE)`.
    ///
    /// # Safety
    /// `self` must be an initialized non-unified `ArmArchVmAspace`, and `destroy()` must not be
    /// called concurrently with `mark_accessed()`.
    pub unsafe fn mark_accessed(&self, vaddr: usize, count: usize) -> Result<(), Status> {
        crate::vm::vm::vm_ktrace_duration!(
            2,
            "ArmArchVmAspace::MarkAccessed",
            "vaddr" => vaddr as u64,
            "count" => count as u64
        );
        self.canary.assert();

        if !page::is_page_rounded(vaddr) || !self.is_valid_vaddr(vaddr) {
            return Err(Status::OUT_OF_RANGE);
        }

        // Mark accessed is called on the restricted and shared aspaces that form the unified
        // aspace, never directly on the unified aspace.
        debug_assert!(!self.is_unified());

        let vaddr_base = self.vaddr_base.load(Ordering::Relaxed);
        let vaddr_rel = vaddr.wrapping_sub(vaddr_base);
        let vaddr_rel_max = 1usize << self.top_size_shift.load(Ordering::Relaxed);
        let size = count.saturating_mul(page::SIZE);

        if size > vaddr_rel_max || vaddr_rel > vaddr_rel_max - size {
            tracef!(
                "vaddr {vaddr:#x}, size {size:#x} out of range vaddr {vaddr_base:#x}, \
                 size {vaddr_rel_max:#x}\n"
            );
            return Err(Status::OUT_OF_RANGE);
        }

        local_ktrace!("mmu mark accessed", "vaddr" => vaddr as u64, "size" => size as u64);

        // Begin our read side critical section that ensures that the page tables we find from
        // `tt_virt` will remain valid. Note that the caller of `mark_accessed` has guaranteed that
        // the aspace is both alive and that `destroy()` will not be called during.
        stack_pin_init!(let reader = AutoSimpleGenerationalReader::new(&self.rcu));

        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let tt_virt = self.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        // SAFETY: Caller guarantees `self` is initialized, and `reader` keeps all reachable page
        // tables alive while walking from `tt_virt`.
        unsafe {
            self.mark_accessed_page_table(
                &reader,
                vaddr,
                vaddr_rel,
                size,
                top_index_shift,
                tt_virt,
            );
        }
        // `Ordering::Relaxed` is sufficient because `accessed_since_last_check` is an independent
        // advisory hint flag.
        if !self.accessed_since_last_check.load(Ordering::Relaxed) {
            self.accessed_since_last_check.store(true, Ordering::Relaxed);
        }

        Ok(())
    }

    /// Flushes a single terminal TLB entry for `vaddr` when hardware AF TLBI elision is active.
    #[cfg(ktest)]
    pub fn flush_tlb_entry_for_test(&self, vaddr: usize) {
        self.canary.assert();
        debug_assert!(!self.is_unified());
        if !self.uses_hw_af() || !self.is_valid_vaddr(vaddr) {
            return;
        }
        let vaddr = page::round_down(vaddr);
        lock!(let guard = self.lock_lock());
        if self.tt_virt.load(Ordering::Relaxed).is_null() {
            return;
        }
        let locked = LockedAspace::new(self, &guard);
        stack_pin_init!(let cm = ConsistencyManager::new(&locked));
        cm.as_mut().flush_entry(vaddr, true);
        cm.flush();
        // `ConsistencyManager::flush` omits a trailing `isb()` for `ArmAspaceType::User`,
        // relying on `eret` to EL0. Tests immediately access the mapping from EL1 via `user_copy`,
        // which needs a context synchronization event after `dsb_ish()` (Arm ARM D8.17.8).
        isb();
    }

    /// Returns whether any mappings in this aspace have been accessed since the previous check,
    /// optionally clearing the flag.
    pub fn accessed_since_last_check(&self, clear: bool) -> bool {
        if self.uses_hw_af() {
            if clear {
                // `SeqCst` pairs with `context_switch`, which increments `num_active_cpus` and
                // stores `true` to `accessed_since_last_check` with `SeqCst` before loading
                // `TTBR0_EL1`. Fast-path `false` with a read-only `SeqCst` load to avoid dirtying
                // idle aspaces' cache lines with an unconditional swap.
                let prev = if self.accessed_since_last_check.load(Ordering::SeqCst) {
                    self.accessed_since_last_check.swap(false, Ordering::SeqCst)
                } else {
                    false
                };
                let active = self.num_active_cpus.load(Ordering::SeqCst) != 0;
                if active {
                    // Relaxed: restores the advisory `true` hint while a CPU remains active so a
                    // subsequent check still scans an aspace that stays scheduled without
                    // switching; switch-out is ordered via `Release` on `num_active_cpus`.
                    self.accessed_since_last_check.store(true, Ordering::Relaxed);
                }
                return prev || active;
            }
            // Relaxed: non-clearing callers only sample the advisory hint without establishing a
            // Dekker ordering barrier.
            return self.accessed_since_last_check.load(Ordering::Relaxed)
                || self.num_active_cpus.load(Ordering::Relaxed) != 0;
        }
        // `Ordering::Relaxed` is sufficient for this standalone advisory flag.
        let accessed = self.accessed_since_last_check.load(Ordering::Relaxed);
        if clear && accessed {
            self.accessed_since_last_check.store(false, Ordering::Relaxed);
        }
        accessed
    }

    /// Initializes this address space's root translation table and ASID state.
    ///
    /// # Safety
    ///
    /// - `init()` must be called at most once on `self`, without concurrent operations racing on
    ///   `self`, and `self.base` and `self.size` must satisfy architectural range invariants for
    ///   `self.aspace_type`.
    /// - For `ArmAspaceType::Kernel` and `ArmAspaceType::User`, [`arm64_mmu_early_init`] must have
    ///   completed (this reads `FEAT_ASID_ENABLED` and calls `asid_alloc()`).
    /// - For `ArmAspaceType::User` and `ArmAspaceType::Guest`, early-boot
    ///   `ARM64_CACHE_FEATURES.zva_size` setup must have completed (this calls [`arch_zero_page`]).
    /// - For `ArmAspaceType::Kernel`, [`handoff_page_tables_from_physboot`] must have completed so
    ///   the kernel root page table `VmPage` is in `VmPageState::MMU` state, and at most one kernel
    ///   `ArmArchVmAspace` may own `root_kernel_page_table_phys`.
    pub unsafe fn init(&self) -> Result<(), Status> {
        self.canary.assert();
        let type_name = arm_aspace_type_name(self.aspace_type);
        ltracef!(
            "aspace {:p}, base {:#x}, size {:#x}, type {}\n",
            self,
            self.base,
            self.size,
            type_name
        );

        lock!(let a = self.lock_lock());

        // Validate that the base + size is sane and doesn't wrap.
        debug_assert!(self.size > page::SIZE);
        debug_assert!(self.base.wrapping_add(self.size - 1) > self.base);

        if self.aspace_type == ArmAspaceType::Kernel {
            // At the moment we can only deal with address spaces as globally defined.
            debug_assert_eq!(self.base, !0usize << MMU_KERNEL_SIZE_SHIFT);
            debug_assert_eq!(self.size, 1usize << MMU_KERNEL_SIZE_SHIFT);

            self.vaddr_base.store(!0usize << MMU_KERNEL_SIZE_SHIFT, Ordering::Relaxed);
            self.top_size_shift.store(MMU_KERNEL_SIZE_SHIFT, Ordering::Relaxed);
            self.top_index_shift.store(MMU_KERNEL_TOP_SHIFT, Ordering::Relaxed);
            self.page_size_shift.store(MMU_KERNEL_PAGE_SIZE_SHIFT, Ordering::Relaxed);

            let root_pa = root_kernel_page_table_phys.load(Ordering::Relaxed);
            let tt_virt = paddr_to_pte_ptr(root_pa);
            self.tt_virt.store(tt_virt, Ordering::Relaxed);
            self.tt_phys.store(root_pa, Ordering::Relaxed);
            let page = pmm::paddr_to_vm_page(PAddr(root_pa as usize))
                .expect("kernel root page table must have VmPage");
            debug_assert_eq!(page.state(), VmPageState::MMU);
            self.tt_page.store(page.as_non_null().as_ptr(), Ordering::Relaxed);
            self.asid.store(MMU_ARM64_GLOBAL_ASID, Ordering::Relaxed);
        } else {
            match self.aspace_type {
                ArmAspaceType::User => {
                    debug_assert!(self.base + self.size <= 1usize << MMU_USER_SIZE_SHIFT);

                    self.vaddr_base.store(0, Ordering::Relaxed);
                    self.top_size_shift.store(MMU_USER_SIZE_SHIFT, Ordering::Relaxed);
                    self.top_index_shift.store(MMU_USER_TOP_SHIFT, Ordering::Relaxed);
                    self.page_size_shift.store(MMU_USER_PAGE_SIZE_SHIFT, Ordering::Relaxed);

                    if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                        let status = asid_alloc();
                        if let Err(err) = status {
                            kprint::kprint!("ARM: out of ASIDs!\n");
                            return Err(err);
                        }
                        self.asid.store(status.unwrap(), Ordering::Relaxed);
                    } else {
                        // Initialize to a valid value even when disabled to distinguish from the
                        // destroyed case.
                        self.asid.store(MMU_ARM64_FIRST_USER_ASID, Ordering::Relaxed);
                    }
                }
                ArmAspaceType::Guest => {
                    debug_assert!(self.base + self.size <= 1usize << MMU_GUEST_SIZE_SHIFT);

                    self.vaddr_base.store(0, Ordering::Relaxed);
                    self.top_size_shift.store(MMU_GUEST_SIZE_SHIFT, Ordering::Relaxed);
                    self.top_index_shift.store(MMU_GUEST_TOP_SHIFT, Ordering::Relaxed);
                    self.page_size_shift.store(MMU_GUEST_PAGE_SIZE_SHIFT, Ordering::Relaxed);
                }
                ArmAspaceType::Kernel => unreachable!(),
            }

            // allocate a top level page table to serve as the translation table
            let locked = LockedAspace::new(self, &a);
            let page = locked.alloc_page_table()?;
            // SAFETY: `page` was just allocated for this top-level translation table.
            let pa = unsafe { page.paddr() }.0 as u64;

            let va = paddr_to_pte_ptr(pa);

            self.tt_virt.store(va, Ordering::Relaxed);
            self.tt_phys.store(pa, Ordering::Relaxed);
            self.tt_page.store(page.as_non_null().as_ptr(), Ordering::Relaxed);

            // zero the top level translation table.
            // SAFETY: `va` is a page-aligned physmap pointer of `page::SIZE` bytes.
            unsafe { arch_zero_page(va.cast()) };
            dsb_ishst();
        }
        self.pt_pages.store(1, Ordering::Relaxed);
        VM_MMU_PAGE_TABLE_ALLOC.add(1);

        ltracef!(
            "tt_phys {:#x} tt_virt {:p}\n",
            self.tt_phys.load(Ordering::Relaxed),
            self.tt_virt.load(Ordering::Relaxed)
        );

        Ok(())
    }

    /// Initializes this address space as a restricted user address space.
    ///
    /// # Safety
    /// `self` must be an uninitialized user `ArmArchVmAspace` whose `base` and `size` satisfy
    /// architectural user restricted address space geometry invariants.
    pub unsafe fn init_restricted(&self) -> Result<(), Status> {
        self.role.store(ArmAspaceRole::Restricted as u8, Ordering::Relaxed);
        // SAFETY: Caller upholds `init` preconditions for this restricted user address space.
        unsafe { self.init() }
    }

    /// Initializes this address space as a shared user address space with prepopulated top-level
    /// entries.
    ///
    /// # Safety
    /// `self` must be an uninitialized user `ArmArchVmAspace` whose `base` and `size` satisfy
    /// architectural user shared address space geometry invariants.
    pub unsafe fn init_shared(&self) -> Result<(), Status> {
        // SAFETY: Caller upholds `init` preconditions for this shared user address space.
        unsafe { self.init() }?;
        self.role.store(ArmAspaceRole::Shared as u8, Ordering::Relaxed);

        lock!(let a = self.lock_lock());
        let locked = LockedAspace::new(self, &a);

        // Prepopulate the portion of the top level page table spanned by this aspace by allocating
        // the necessary second level entries.
        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let page_size_shift = self.page_size_shift.load(Ordering::Relaxed);
        let tt_virt = self.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        // SAFETY: `self.init()` initialized `page_size_shift` and `tt_virt`, and `tt_virt` is
        // protected by `self.lock`.
        let top_table = unsafe { locked.page_table_slice(tt_virt, page_size_shift) };

        let start = self.base >> top_index_shift;
        let end = (self.base + (self.size - 1)) >> top_index_shift;
        for entry in &top_table[start..=end] {
            debug_assert_eq!(
                load_pte(entry, Ordering::Relaxed) & MMU_PTE_DESCRIPTOR_MASK,
                MMU_PTE_DESCRIPTOR_INVALID
            );
            let page = locked.alloc_page_table()?;
            // SAFETY: `page` was just allocated for this page table.
            let page_table_paddr = unsafe { page.paddr() }.0 as u64;
            let pt_vaddr = paddr_to_pte_ptr(page_table_paddr);
            // SAFETY: `pt_vaddr` is a page-aligned physmap address of `page::SIZE`.
            unsafe { arch_zero_page(pt_vaddr.cast()) };
            dsb_ishst();
            // Do not eagerly set MMU_PTE_ATTR_RES_SOFTWARE_AF for these top level entries. Let the
            // accessed fault (or mapping) path set it only for entries that actually do get
            // accessed, as is the case with any typical aspace.
            //
            // When resolving an accessed fault that originated in the unified aspace, we will look
            // up the faulting address, and if it falls in the shared region, switch to the shared
            // aspace to resolve it. No accessed faults or regular hardware page faults get
            // resolved on the unified aspace. So we do have the ability to set the AF bit only on
            // portions of the shared aspace that are indeed accessed. This saves the accessed bit
            // harvesting code from having to do unnecessary work recursing *all* top level page
            // tables every time.
            //
            // When these top level entries are copied into a unified aspace, they might not have
            // the AF bit set, and since no faults are resolved on the unified aspace, the AF bit
            // might never be set for these entries. This is fine, because we never do any
            // harvesting on the unified aspace anyway, so whether or not AF is set is irrelevant.
            // Similarly any entries that did have AF set at the time of copying are fine too. All
            // harvesting is done on the shared and restricted aspaces that the unified aspace is
            // composed of.
            update_pte(entry, page_table_paddr | MMU_PTE_L012_DESCRIPTOR_TABLE, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Initializes this aspace as a unified user address space backed by `shared` and
    /// `restricted`.
    ///
    /// # Safety
    /// `self` must be an uninitialized user `ArmArchVmAspace` distinct from `shared` and
    /// `restricted`, `shared` must be initialized via `init_shared()`, `restricted` must be an
    /// empty non-unified aspace initialized via `init_restricted()` with top-level indices
    /// disjoint from `shared`, and both `shared` and `restricted` must remain live and
    /// undestroyed until after `self.destroy()` completes.
    pub unsafe fn init_unified(
        &self,
        shared: &ArmArchVmAspace,
        restricted: &ArmArchVmAspace,
    ) -> Result<(), Status> {
        self.canary.assert();
        let type_name = arm_aspace_type_name(self.aspace_type);
        ltracef!(
            "unified aspace {:p}, base {:#x}, size {:#x}, type {}\n",
            self,
            self.base,
            self.size,
            type_name
        );

        // Initialize this aspace.
        let unified_asid;
        let u_tt_virt;
        {
            lock!(let a = self.lock_lock());
            debug_assert!(self.base + self.size <= 1usize << MMU_USER_SIZE_SHIFT);

            // Relaxed: exclusive initialization under `self.lock` before `self` is published.
            self.vaddr_base.store(0, Ordering::Relaxed);
            // Relaxed: table geometry shifts are immutable once `init_unified()` returns.
            self.top_size_shift.store(MMU_USER_SIZE_SHIFT, Ordering::Relaxed);
            self.top_index_shift.store(MMU_USER_TOP_SHIFT, Ordering::Relaxed);
            self.page_size_shift.store(MMU_USER_PAGE_SIZE_SHIFT, Ordering::Relaxed);

            // A unified aspace allocates its own top-level page table (mirroring the restricted
            // aspace's top-level entries and copying the shared aspace's prepopulated top-level
            // entries) and runs under its own ASID. Because the restricted aspace's top-level table
            // never maps the shared region, restricted mode cannot walk into it, and separate ASIDs
            // prevent shared translations cached under this aspace from matching in restricted
            // mode.
            if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                unified_asid = match asid_alloc() {
                    Ok(asid) => asid,
                    Err(err) => {
                        kprint::kprint!("ARM: out of ASIDs!\n");
                        return Err(err);
                    }
                };
            } else {
                // Without ASIDs every context switch flushes the TLB instead.
                unified_asid = MMU_ARM64_UNUSED_ASID;
            }

            let locked = LockedAspace::new(self, &a);
            let page = match locked.alloc_page_table() {
                Ok(page) => page,
                Err(err) => {
                    if unified_asid != MMU_ARM64_UNUSED_ASID {
                        asid_free(unified_asid).expect("asid_free failed");
                    }
                    return Err(err);
                }
            };
            // SAFETY: `page` was just allocated for this top-level translation table.
            let pa = unsafe { page.paddr() }.0 as u64;
            let va = paddr_to_pte_ptr(pa);

            // Zero the top-level translation table before populating or publishing it.
            zr::static_assert!(add_parity(0) == 0);
            // SAFETY: `va` is a page-aligned physmap pointer of `page::SIZE` bytes, and
            // `arm64_cache_features.zva_size` was initialized during early boot.
            unsafe { arch_zero_page(va.cast()) };
            dsb_ishst();

            let asid = if unified_asid != MMU_ARM64_UNUSED_ASID {
                unified_asid
            } else {
                // Initialize to a valid value even when disabled to distinguish from the
                // destroyed case.
                MMU_ARM64_FIRST_USER_ASID
            };
            // Relaxed: exclusive initialization under `self.lock` before `self` is published.
            self.asid.store(asid, Ordering::Relaxed);
            // Relaxed: exclusive init under `self.lock`; `dsb_ishst()` above orders table zeroing.
            self.tt_virt.store(va, Ordering::Relaxed);
            self.tt_phys.store(pa, Ordering::Relaxed);
            self.tt_page.store(page.as_non_null().as_ptr(), Ordering::Relaxed);

            // Set up our pointers to the restricted and shared aspaces.
            self.restricted_aspace
                .store(core::ptr::NonNull::from_ref(restricted).as_ptr(), Ordering::Relaxed);
            self.shared_aspace
                .store(core::ptr::NonNull::from_ref(shared).as_ptr(), Ordering::Relaxed);
            self.role.store(ArmAspaceRole::Unified as u8, Ordering::Relaxed);

            u_tt_virt = core::ptr::NonNull::new(va).expect("unified L0 tt_virt must be non-null");
            ltracef!("tt_phys {pa:#x} tt_virt {va:p}\n");
        }

        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let page_size_shift = self.page_size_shift.load(Ordering::Relaxed);
        let restricted_start = restricted.base >> top_index_shift;
        let restricted_end = (restricted.base + (restricted.size - 1)) >> top_index_shift;
        let shared_start = shared.base >> top_index_shift;
        let shared_end = (shared.base + (shared.size - 1)) >> top_index_shift;
        debug_assert!(restricted_end < shared_start);

        // Copy all mappings from the shared aspace and set its metadata before exposing
        // `u_tt_virt` to the restricted aspace.
        {
            lock!(let mut a = shared.lock_lock());
            let s_tt_virt = shared.tt_virt.load(Ordering::Relaxed);
            assert!(!s_tt_virt.is_null());
            debug_assert!(shared.is_shared());
            debug_assert!(!restricted.is_unified());
            {
                let s_locked = LockedAspace::new(shared, &a);
                let s_page_size_shift = shared.page_size_shift.load(Ordering::Relaxed);
                debug_assert_eq!(s_page_size_shift, page_size_shift);
                // SAFETY: `shared` was initialized via `init_shared()` (`s_page_size_shift` is the
                // granule shift), and `s_tt_virt` is non-null and protected by `shared.lock`.
                let s_table = unsafe { s_locked.page_table_slice(s_tt_virt, s_page_size_shift) };
                let pt_len = 1usize << (page_size_shift - 3);
                // SAFETY: `u_tt_virt` is a non-null, page-aligned (`>= align_of::<Pte>()`) physmap
                // pointer to a single `page::SIZE` allocation (with `MMU_USER_PAGE_SIZE_SHIFT ==
                // page::SHIFT`, so `pt_len * size_of::<Pte>() == page::SIZE <= isize::MAX`), all
                // `pt_len` `Pte` entries were initialized to zero via `arch_zero_page` above, and
                // `u_tt_virt` is owned exclusively by `self` during `init_unified`.
                let u_table = unsafe { core::slice::from_raw_parts(u_tt_virt.as_ptr(), pt_len) };
                for i in shared_start..=shared_end {
                    let shared_pte = load_pte(&s_table[i], Ordering::Relaxed);
                    debug_assert_eq!(
                        shared_pte & MMU_PTE_DESCRIPTOR_MASK,
                        MMU_PTE_L012_DESCRIPTOR_TABLE
                    );
                    update_pte(&u_table[i], shared_pte, Ordering::Relaxed);
                }
                // Ensure the copied shared L0 entries are visible to hardware page table walkers
                // before this unified aspace can be loaded into `TTBR0_EL1`.
                dsb_ishst();
            }
            a.as_mut().state_mut().num_references += 1;
        }

        // Validate that the restricted aspace is empty and set its metadata.
        {
            lock!(let mut a = restricted.lock_lock());
            // Relaxed: `restricted.tt_virt` is serialized by `restricted.lock` (`a`).
            let r_tt_virt = restricted.tt_virt.load(Ordering::Relaxed);
            assert!(!r_tt_virt.is_null());
            debug_assert_eq!(a.state().num_references, 0);
            debug_assert!(restricted.is_restricted());
            {
                let r_locked = LockedAspace::new(restricted, &a);
                // Relaxed: immutable after `init_restricted()` and read under `restricted.lock`.
                let r_page_size_shift = restricted.page_size_shift.load(Ordering::Relaxed);
                debug_assert_eq!(r_page_size_shift, page_size_shift);
                // Relaxed: immutable after `init_restricted()` and read under `restricted.lock`.
                debug_assert_eq!(
                    restricted.top_index_shift.load(Ordering::Relaxed),
                    top_index_shift
                );
                // SAFETY: `restricted` was initialized via `init_restricted()` (`r_page_size_shift`
                // is the granule shift), and `r_tt_virt` is non-null and protected by
                // `restricted.lock`.
                let r_table = unsafe { r_locked.page_table_slice(r_tt_virt, r_page_size_shift) };
                for entry in &r_table[restricted_start..=restricted_end] {
                    // Relaxed: reading L0 PTEs under `restricted.lock`; no concurrent writers.
                    debug_assert_eq!(
                        load_pte(entry, Ordering::Relaxed) & MMU_PTE_DESCRIPTOR_MASK,
                        MMU_PTE_DESCRIPTOR_INVALID
                    );
                }
            }
            let state = a.as_mut().state_mut();
            state.num_references += 1;
            // From now on top-level L0 updates and TLB invalidations for the restricted aspace
            // mirror into our root table and cover our ASID.
            debug_assert_eq!(state.unified_asid, MMU_ARM64_UNUSED_ASID);
            debug_assert!(state.unified_tt_virt.is_none());
            state.unified_asid = unified_asid;
            state.unified_tt_virt = Some(u_tt_virt);
        }
        Ok(())
    }

    /// Disables further page table updates on this address space and verifies individual aspaces
    /// are empty.
    pub fn disable_updates(&self) {
        self.canary.assert();

        lock!(let mut a = self.lock_lock());
        a.as_mut().state_mut().updates_enabled = false;
        if self.tt_virt.load(Ordering::Relaxed).is_null() {
            // Initialization must not have succeeded.
            return;
        }
        if !self.is_shared() && !self.is_unified() {
            let locked = LockedAspace::new(self, &a);
            locked.assert_empty_locked();
            if self.aspace_type == ArmAspaceType::Guest
                && self.asid.load(Ordering::Relaxed) != MMU_ARM64_UNUSED_ASID
            {
                // Flush any remaining Stage-2 TLB entries for this VMID and detach the VMID before
                // the caller releases it via `free_vmid`, even if a `VmAddressRegion` still keeps
                // the `VmAspace` alive past `Guest`'s drop.
                dsb_ish();
                locked.flush_asid();
                dsb_ish();
                self.asid.store(MMU_ARM64_UNUSED_ASID, Ordering::Relaxed);
            }
        }
    }

    /// The `destroy_individual` and `destroy_unified` functions are called by the public `destroy`
    /// function depending on whether this address space is unified or not. Note that unified
    /// aspaces must be destroyed prior to destroying their constituent aspaces. In other words,
    /// the shared and restricted aspaces must have a longer lifetime than the unified aspaces they
    /// are part of.
    fn destroy_individual(&self) -> Result<(), Status> {
        debug_assert!(!self.is_unified());

        lock!(let a = self.lock_lock());
        debug_assert_eq!(a.state().num_references, 0);

        let tt_virt = self.tt_virt.load(Ordering::Relaxed);
        assert!(!tt_virt.is_null());
        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let locked = LockedAspace::new(self, &a);

        // If this page table has a prepopulated top level, we need to manually clean up the
        // entries we created in `init_shared`. We know for sure that these entries are no longer
        // referenced by other page tables because we expect those page tables to have been
        // destroyed before this one.
        if self.is_shared() {
            let page_size_shift = self.page_size_shift.load(Ordering::Relaxed);
            // SAFETY: `tt_virt` is non-null so `self` was initialized (`page_size_shift` is the
            // granule shift), and `tt_virt` is protected by `self.lock`.
            let top_table = unsafe { locked.page_table_slice(tt_virt, page_size_shift) };
            let start = self.base >> top_index_shift;
            let end = (self.base + (self.size - 1)) >> top_index_shift;
            for entry in &top_table[start..=end] {
                let pte = load_pte(entry, Ordering::Relaxed);
                if !is_pte_valid(pte) {
                    continue;
                }
                let paddr = pte & MMU_PTE_OUTPUT_ADDR_MASK;
                let page = pmm::paddr_to_vm_page(PAddr(paddr as usize))
                    .expect("shared top-level PTE must reference a valid VmPage");
                debug_assert_eq!(page.state(), VmPageState::MMU);
                // SAFETY: Every valid top-level entry in `start..=end` was populated by
                // `init_shared()` with a non-loaned, unlinked `MMU` page-table page (verified
                // above; invalid entries left by a partial `init_shared()` OOM are skipped above),
                // freed once, and the caller of `destroy()` guarantees all referencing unified
                // aspaces are destroyed with no concurrent operations or active TLBs. `destroy()`
                // executes in blockable, non-interrupt `ThreadState::Running` context (`self.lock`
                // is a `KMutex<TrackedCriticalMutex>`, not a spinlock, and no thread lock, local
                // scheduler `queue_lock_`, or conflicting current `Thread`/`SchedulerState`
                // reference is held).
                unsafe { cache_free_page(page) };
                self.pt_pages.fetch_sub(1, Ordering::Relaxed);
                update_pte(entry, MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
            }
        }

        locked.assert_empty_locked();

        if self.asid.load(Ordering::Relaxed) != MMU_ARM64_UNUSED_ASID {
            // Need a DSB to synchronize any page table updates prior to flushing the TLBs.
            dsb_ish();

            // Flush the ASID or VMID associated with this aspace
            locked.flush_asid();

            // Need a DSB to ensure all other cpus have fully processed the TLB flush.
            dsb_ish();
        }

        // Free any ASID.
        if self.aspace_type == ArmAspaceType::User {
            let asid = self.asid.load(Ordering::Relaxed);
            if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                asid_free(asid).expect("asid_free failed");
            } else {
                debug_assert_eq!(asid, MMU_ARM64_FIRST_USER_ASID);
            }
            self.asid.store(MMU_ARM64_UNUSED_ASID, Ordering::Relaxed);
        }

        // Free the top level page table.
        let page = self.tt_page_ptr();
        debug_assert!(page.is_some());
        // SAFETY: Caller of `destroy()` guarantees `self` is not active on any CPU and has no
        // concurrent readers during or after `destroy()`; `page` is a valid, non-loaned, unlinked
        // `MMU` page-table page, `flush_asid()` and `dsb_ish()` completed TLB shootdown, and
        // clearing `self.tt_page` below ensures it is freed only once. `destroy()` executes in
        // blockable, non-interrupt `ThreadState::Running` context (`self.lock` is a
        // `KMutex<TrackedCriticalMutex>`, not a spinlock, and no thread lock, local scheduler
        // `queue_lock_`, or conflicting current `Thread`/`SchedulerState` reference is held).
        unsafe { cache_free_page(page.expect("tt_page must be initialized")) };
        self.pt_pages.fetch_sub(1, Ordering::Relaxed);
        VM_MMU_PAGE_TABLE_FREE.add(1);

        self.tt_phys.store(0, Ordering::Relaxed);
        self.tt_virt.store(core::ptr::null_mut(), Ordering::Relaxed);
        self.tt_page.store(core::ptr::null_mut(), Ordering::Relaxed);

        Ok(())
    }

    fn destroy_unified(&self) -> Result<(), Status> {
        {
            let shared_ptr = self.shared_aspace.load(Ordering::Relaxed);
            assert!(!shared_ptr.is_null());
            // SAFETY: Caller of `destroy()` guarantees `self`'s constituent `shared` aspace is
            // still live and undestroyed.
            let shared_ref = unsafe { &*shared_ptr };
            lock!(let mut a = shared_ref.lock_lock());
            // The shared page table should be referenced by at least this page table, and could be
            // referenced by many other unified page tables.
            debug_assert!(a.state().num_references > 0);
            a.as_mut().state_mut().num_references -= 1;
        }
        {
            let restricted_ptr = self.restricted_aspace.load(Ordering::Relaxed);
            assert!(!restricted_ptr.is_null());
            // SAFETY: Caller of `destroy()` guarantees `self`'s constituent `restricted` aspace is
            // still live and undestroyed.
            let restricted_ref = unsafe { &*restricted_ptr };
            lock!(let mut a = restricted_ref.lock_lock());
            // The `restricted_aspace` page table can only be referenced by a singular unified page
            // table.
            debug_assert_eq!(a.state().num_references, 1);
            let state = a.as_mut().state_mut();
            state.num_references -= 1;
            // Stop top-level L0 mirroring and TLB invalidations for the restricted aspace from
            // referencing our root page table or ASID before they are freed below.
            state.unified_asid = MMU_ARM64_UNUSED_ASID;
            state.unified_tt_virt = None;
        }

        // Remove everything cached under our ASID and free it. Nothing can repopulate the TLB for
        // this ASID in the meantime because this aspace is no longer active on any CPU.
        let asid = self.asid.load(Ordering::Relaxed);
        if asid != MMU_ARM64_UNUSED_ASID {
            // Need a DSB to synchronize any page table updates prior to flushing the TLBs.
            dsb_ish();
            arm64_tlbi_asid!(aside1is, asid);
            // Need a DSB to ensure all other cpus have fully processed the TLB flush.
            dsb_ish();
        }
        // Relaxed: `FEAT_ASID_ENABLED` is written once during early boot before aspaces exist.
        if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
            asid_free(asid).expect("asid_free failed");
        } else {
            debug_assert_eq!(asid, MMU_ARM64_FIRST_USER_ASID);
        }

        // Free our dedicated top-level page table. Its child page tables belong to the constituent
        // shared and restricted aspaces and must not be freed here.
        let page = self.tt_page_ptr();
        debug_assert!(page.is_some());
        // SAFETY: Caller of `destroy()` guarantees `self` is not active on any CPU; we already
        // cleared `restricted`'s `unified_tt_virt` under `restricted.lock` and flushed our ASID
        // above, so `page` is unreferenced and freed once here.
        unsafe { cache_free_page(page.expect("tt_page must be initialized")) };
        // Relaxed: diagnostic page-table page counter; no data synchronization depends on it.
        self.pt_pages.fetch_sub(1, Ordering::Relaxed);
        VM_MMU_PAGE_TABLE_FREE.add(1);

        self.shared_aspace.store(core::ptr::null_mut(), Ordering::Relaxed);
        self.restricted_aspace.store(core::ptr::null_mut(), Ordering::Relaxed);
        self.asid.store(MMU_ARM64_UNUSED_ASID, Ordering::Relaxed);
        self.tt_phys.store(0, Ordering::Relaxed);
        self.tt_page.store(core::ptr::null_mut(), Ordering::Relaxed);
        self.tt_virt.store(core::ptr::null_mut(), Ordering::Relaxed);
        Ok(())
    }

    /// Destroys this address space, freeing its root page table and ASID once unmapped.
    ///
    /// # Safety
    /// `self` may be uninitialized or have failed `init*` partially; it must not be active on any
    /// CPU, no concurrent `mark_accessed` or other operations may run on `self` during or after
    /// `destroy()`, any unified aspaces referencing `self` must already be destroyed, and if
    /// `self` is unified its constituent `shared` and `restricted` aspaces must still be live and
    /// undestroyed.
    pub unsafe fn destroy(&self) -> Result<(), Status> {
        self.canary.assert();
        ltracef!("aspace {:p}\n", self);

        // We cannot destroy the kernel address space.
        debug_assert_ne!(self.aspace_type, ArmAspaceType::Kernel);

        // Make sure initialization succeeded.
        if self.tt_virt.load(Ordering::Relaxed).is_null() {
            debug_assert_eq!(self.tt_phys.load(Ordering::Relaxed), 0);
            debug_assert!(self.tt_page.load(Ordering::Relaxed).is_null());
            return Ok(());
        }

        if self.is_unified() {
            return self.destroy_unified();
        }
        self.destroy_individual()
    }

    /// Switches to a user address space when hardware ASIDs are disabled, using break-before-make
    /// ordering so the old and new roots cannot both populate the TLB under the shared ASID.
    ///
    /// # Safety
    /// The caller must run on the context-switch path with migration suppressed, with `ttbr` and
    /// `asid` belonging to an initialized user `ArmArchVmAspace` (affecting only EL0 translations).
    /// When `disable_user_walks` is `false`, `TCR_EL1.EPD0` must already be set and synchronized
    /// (kernel-only configuration).
    #[cold]
    #[inline(never)]
    unsafe fn switch_user_no_asid(ttbr: u64, asid: u16, disable_user_walks: bool) {
        // `asid` is always `MMU_ARM64_FIRST_USER_ASID` when ASID use is disabled, so invalidating
        // it clears all non-global user TLB entries.
        debug_assert!(asid == MMU_ARM64_FIRST_USER_ASID);
        if disable_user_walks {
            // Switching from another user aspace: disable EL0 table walks (`EPD0 = 1`) and
            // synchronize before changing `TTBR0_EL1` and flushing. This prevents walks from the
            // old root from repopulating the TLB behind the flush and prevents walks from the new
            // root from caching entries alongside stale ones under the shared ASID (Arm ARM
            // DDI 0487L.a D8.16, D8.17.1, D8.17.3).
            // SAFETY: Disables `TTBR0_EL1` user walks (`EPD0 = 1`) while preserving `TTBR1_EL1`
            // kernel mappings; caller guarantees migration is suppressed.
            unsafe { arm_wsr64!("tcr_el1", MMU_TCR_FLAGS_KERNEL) };
            isb();
        }

        // Write and synchronize the new `TTBR0_EL1` while `EPD0 = 1` blocks EL0 table walks.
        // SAFETY: Caller guarantees `ttbr` comes from an initialized user `ArmArchVmAspace` on the
        // context-switch path and affects only EL0 user translations.
        unsafe { arm_wsr64!("ttbr0_el1", ttbr) };
        isb();

        // Flush the shared ASID while `EPD0 = 1`. TLB maintenance instructions are not affected by
        // `TCR_EL1.EPD0` or `A1` (Arm ARM DDI 0487L.a D8.17.6, I_GDZCC), and the flush is complete
        // after a DSB followed by a context synchronization event (D8.17.8, R_BLDZX).
        arm64_tlbi_asid!(aside1, asid);
        dsb_ish();
        isb();

        // Re-enable EL0 table walks (`EPD0 = 0`) now that `TTBR0_EL1` holds the new root and the
        // shared ASID has been flushed.
        // SAFETY: `TTBR0_EL1` and the ASID flush are synchronized above; `tcr_flags_user()`
        // enables EL0 walks (and `HA` when enabled) while preserving `TTBR1_EL1` settings.
        unsafe { arm_wsr64!("tcr_el1", tcr_flags_user()) };
        isb();
    }

    /// Returns up to two non-unified aspaces reachable through `aspace` (`[Some(shared),
    /// Some(restricted)]` for a unified aspace, `[Some(aspace), None]` otherwise, or
    /// `[None, None]` for `None`).
    ///
    /// # Safety-usable invariant
    /// Every `Some(ptr)` returned points to a non-null, properly aligned, initialized non-unified
    /// `ArmArchVmAspace` (either `aspace` itself or one of its `shared_aspace`/`restricted_aspace`
    /// constituents per their field safety invariant), with no aliasing `&mut` for as long as the
    /// caller keeps `aspace` and any unified constituents live.
    #[inline(always)]
    fn active_constituents(
        aspace: Option<&ArmArchVmAspace>,
    ) -> [Option<core::ptr::NonNull<ArmArchVmAspace>>; 2] {
        let Some(aspace) = aspace else {
            return [None, None];
        };
        if aspace.is_unified() {
            let shared = core::ptr::NonNull::new(aspace.shared_aspace.load(Ordering::Relaxed));
            let restricted =
                core::ptr::NonNull::new(aspace.restricted_aspace.load(Ordering::Relaxed));
            debug_assert!(shared.is_some() && restricted.is_some() && shared != restricted);
            [shared, restricted]
        } else {
            [Some(core::ptr::NonNull::from_ref(aspace)), None]
        }
    }

    /// Writes `TTBR0_EL1` and `TCR_EL1` for a context switch from `old_aspace` to `aspace`.
    ///
    /// # Safety
    /// Same preconditions as [`Self::context_switch`], with `hw_af == hw_af_enabled()`.
    #[inline(always)]
    unsafe fn switch_hw_context(
        old_aspace: Option<&ArmArchVmAspace>,
        aspace: Option<&ArmArchVmAspace>,
        hw_af: bool,
    ) {
        let ttbr: u64;
        if let Some(aspace) = aspace {
            aspace.canary.assert();
            // Check that we are switching to a user aspace, and that the asid is in the valid
            // range.
            debug_assert!(aspace.aspace_type == ArmAspaceType::User);
            let asid = aspace.asid.load(Ordering::Relaxed);
            debug_assert!(asid >= MMU_ARM64_FIRST_USER_ASID);
            if let Some(old_aspace) = old_aspace {
                debug_assert!(core::ptr::from_ref(old_aspace) != core::ptr::from_ref(aspace));
            }

            // Compute the user space TTBR with the translation table and user space ASID.
            ttbr = ((asid as u64) << 48) | aspace.tt_phys.load(Ordering::Relaxed);

            // Relaxed: `FEAT_ASID_ENABLED` is written once during early boot in
            // `arm64_mmu_early_init` before secondary CPUs start or user aspaces exist.
            if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                // ASIDs distinguish translations across user aspaces, so user-to-user switches only
                // need to install `TTBR0_EL1`, while kernel-only-to-user switches also clear `EPD0`
                // after `TTBR0_EL1` is synchronized so a speculative walk cannot observe `EPD0 = 0`
                // with the previous `TTBR0_EL1` (0 or the boot table).
                // SAFETY: Context-switch path with migration suppressed; `ttbr` comes from an
                // initialized user `ArmArchVmAspace` and affects only EL0 translations, never
                // kernel (`TTBR1_EL1`) memory that Rust reasons about.
                unsafe { arm_wsr64!("ttbr0_el1", ttbr) };
                isb();
                if old_aspace.is_none() {
                    let tcr = tcr_flags_user_for(hw_af);
                    // SAFETY: `TTBR0_EL1` is synchronized by `isb()` above; `tcr` enables EL0 walks
                    // (and `HA` when `hw_af` is set) while preserving `TTBR1_EL1` settings.
                    unsafe { arm_wsr64!("tcr_el1", tcr) };
                    isb();
                }
            } else {
                // Without ASIDs, all user aspaces share `MMU_ARM64_FIRST_USER_ASID`. Flush that
                // ASID while `EPD0 = 1` prevents walks from either the old or new root.
                // SAFETY: Caller guarantees context-switch path with migration suppressed, `ttbr`
                // and `asid` come from initialized user `aspace`, and `old_aspace.is_none()` means
                // kernel-only (`EPD0 = 1`) is currently active.
                unsafe { Self::switch_user_no_asid(ttbr, asid, old_aspace.is_some()) };
            }
        } else {
            // Switching to the null aspace, which means kernel address space only.
            // Load a null TTBR0 and disable page table walking for user space.
            // No TLB flush is needed when ASIDs are disabled: kernel mappings are global, and the
            // next switch into a user aspace flushes the shared ASID while `EPD0 = 1`.
            // SAFETY: Disables `TTBR0_EL1` user walks (`EPD0 = 1`) while preserving `TTBR1_EL1`
            // kernel mappings on the context-switch path.
            unsafe { arm_wsr64!("tcr_el1", MMU_TCR_FLAGS_KERNEL) };
            isb();

            ttbr = 0; // MMU_ARM64_UNUSED_ASID
            // SAFETY: `EPD0` in `tcr_el1` is already set and synchronized by `isb()` above, so
            // clearing `ttbr0_el1` performs no table walks and touches no Rust memory.
            unsafe { arm_wsr64!("ttbr0_el1", ttbr) };
            isb();
        }
        if TRACE_CONTEXT_SWITCH {
            let tcr =
                if aspace.is_some() { tcr_flags_user_for(hw_af) } else { MMU_TCR_FLAGS_KERNEL };
            tracef!(
                "old aspace {:p} aspace {:p} ttbr {ttbr:#x}, tcr {tcr:#x}\n",
                old_aspace.map_or(core::ptr::null(), core::ptr::from_ref),
                aspace.map_or(core::ptr::null(), core::ptr::from_ref)
            );
        }
    }

    /// Out-of-line [`Self::context_switch`] path used when either `old_aspace` or `aspace` is a
    /// unified aspace and active-CPU tracking is enabled.
    ///
    /// Not marked `#[cold]` because Starnix workloads switch unified aspaces frequently; keeping
    /// it `#[inline(never)]` avoids spilling constituent deduplication sets in the non-unified
    /// fast path.
    ///
    /// # Safety
    /// Same preconditions as [`Self::context_switch`], with `hw_af == hw_af_enabled()`.
    #[inline(never)]
    unsafe fn context_switch_unified(
        old_aspace: Option<&ArmArchVmAspace>,
        aspace: Option<&ArmArchVmAspace>,
        hw_af: bool,
    ) {
        let old_set = Self::active_constituents(old_aspace);
        let new_set = Self::active_constituents(aspace);
        for ptr in new_set.into_iter().flatten() {
            if Some(ptr) != old_set[0] && Some(ptr) != old_set[1] {
                // SAFETY: Per `active_constituents`'s safety-usable invariant and the caller's
                // liveness precondition, `ptr` is non-null, aligned, initialized, live across the
                // switch and while loaded on this CPU, and has no aliasing `&mut`.
                let target = unsafe { ptr.as_ref() };
                if hw_af {
                    // `SeqCst` pairs with `accessed_since_last_check(true)` before exposing
                    // `target`'s page tables to this CPU's hardware walker.
                    let _prev = target.num_active_cpus.fetch_add(1, Ordering::SeqCst);
                    debug_assert!(_prev < SMP_MAX_CPUS as u32);
                    target.accessed_since_last_check.store(true, Ordering::SeqCst);
                } else {
                    // Relaxed: only observed by the adjacent debug assertion when HW AF is off.
                    let _prev = target.num_active_cpus.fetch_add(1, Ordering::Relaxed);
                    debug_assert!(_prev < SMP_MAX_CPUS as u32);
                }
            }
        }

        // SAFETY: Forwarded from caller; `hw_af` equals `hw_af_enabled()`.
        unsafe { Self::switch_hw_context(old_aspace, aspace, hw_af) };

        // Release under HW AF synchronizes with `accessed_since_last_check(true)`'s `SeqCst` load
        // of `num_active_cpus` after `TTBR0_EL1`/`TCR_EL1` + `isb()` stops walks on `old_aspace`;
        // Relaxed suffices when HW AF is off because `num_active_cpus` only feeds debug asserts.
        let order = if hw_af { Ordering::Release } else { Ordering::Relaxed };
        for ptr in old_set.into_iter().flatten() {
            if Some(ptr) != new_set[0] && Some(ptr) != new_set[1] {
                // SAFETY: Per `active_constituents`'s safety-usable invariant and the caller's
                // liveness precondition, `ptr` is non-null, aligned, initialized, live across the
                // switch, and has no aliasing `&mut`.
                let target = unsafe { ptr.as_ref() };
                let _prev = target.num_active_cpus.fetch_sub(1, order);
                debug_assert!(_prev > 0);
            }
        }
    }

    /// Swaps the user MMU hardware context (`TTBR0_EL1` and `TCR_EL1`) during a thread context
    /// switch. Assumes `old_aspace != aspace` and optimizes as such.
    ///
    /// Every user address space (including restricted and unified aspaces) runs with
    /// `tcr_flags_user()`. When ASIDs are enabled, switching between two user address spaces
    /// therefore only updates `TTBR0_EL1`, while switching to or from a kernel-only context updates
    /// `TCR_EL1` to enable or disable user table walks (`EPD0`). When ASIDs are disabled, switching
    /// to a user address space uses break-before-make ordering with `EPD0 = 1` around updating
    /// `TTBR0_EL1` and flushing the shared ASID before enabling `tcr_flags_user()`.
    ///
    /// # Safety
    /// `old_aspace` must match the user address space active on the current CPU (or `None` for
    /// kernel-only), `aspace` must be an initialized user `ArmArchVmAspace` (or `None`), if either
    /// is unified its constituent `shared` and `restricted` aspaces must remain live for the
    /// duration of the call (and while loaded on the CPU), and local interrupts/scheduler state
    /// must prevent migration across the switch.
    pub unsafe fn context_switch(
        old_aspace: Option<&ArmArchVmAspace>,
        aspace: Option<&ArmArchVmAspace>,
    ) {
        let hw_af = hw_af_enabled();
        let track_active = hw_af || cfg!(debug_assertions);
        if track_active
            && (old_aspace.is_some_and(Self::is_unified) || aspace.is_some_and(Self::is_unified))
        {
            // SAFETY: Forwarded from caller; `hw_af` equals `hw_af_enabled()`.
            unsafe { Self::context_switch_unified(old_aspace, aspace, hw_af) };
            return;
        }

        if track_active && let Some(target) = aspace {
            if hw_af {
                // `SeqCst` pairs with `accessed_since_last_check(true)` before exposing
                // `target`'s page tables to this CPU's hardware walker.
                let _prev = target.num_active_cpus.fetch_add(1, Ordering::SeqCst);
                debug_assert!(_prev < SMP_MAX_CPUS as u32);
                target.accessed_since_last_check.store(true, Ordering::SeqCst);
            } else {
                // Relaxed: only observed by the adjacent debug assertion when HW AF is off.
                let _prev = target.num_active_cpus.fetch_add(1, Ordering::Relaxed);
                debug_assert!(_prev < SMP_MAX_CPUS as u32);
            }
        }

        // SAFETY: Forwarded from caller; `hw_af` equals `hw_af_enabled()`.
        unsafe { Self::switch_hw_context(old_aspace, aspace, hw_af) };

        if track_active && let Some(target) = old_aspace {
            // Release under HW AF synchronizes with `accessed_since_last_check(true)`'s
            // `SeqCst` load of `num_active_cpus` after `TTBR0_EL1`/`TCR_EL1` + `isb()` stops
            // walks on `old_aspace`; Relaxed suffices when HW AF is off because
            // `num_active_cpus` only feeds debug asserts.
            let order = if hw_af { Ordering::Release } else { Ordering::Relaxed };
            let _prev = target.num_active_cpus.fetch_sub(1, order);
            debug_assert!(_prev > 0);
        }
    }

    /// Walks the guest stage-2 page tables under [`Self::lock`], cleaning and invalidating data
    /// caches to PoC for all normal-memory mappings in the kernel physmap.
    ///
    /// Periodically yields [`Self::lock`] at [`HARVEST_ENTRIES_BETWEEN_UNLOCKS`] boundaries when
    /// the lock is contested so sibling VCPUs are not stalled.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not an initialized `ArmAspaceType::Guest` address space.
    pub fn clean_invalidate_guest_cache(&self) {
        self.canary.assert();
        assert!(self.aspace_type == ArmAspaceType::Guest);

        let top_size_shift = self.top_size_shift.load(Ordering::Relaxed);
        let top_index_shift = self.top_index_shift.load(Ordering::Relaxed);
        let page_size_shift = self.page_size_shift.load(Ordering::Relaxed);
        assert!(
            page_size_shift == MMU_GUEST_PAGE_SIZE_SHIFT
                && top_index_shift >= page_size_shift
                && (top_index_shift - page_size_shift)
                    .is_multiple_of(page::TABLE_LEVEL_SHIFT as u32)
                && top_index_shift + (page::TABLE_LEVEL_SHIFT as u32) < usize::BITS
                && top_size_shift >= top_index_shift
                && top_size_shift < usize::BITS
                && (top_size_shift - top_index_shift) <= page::TABLE_LEVEL_SHIFT as u32
        );

        let mut current_vaddr_rel = 0usize;
        let mut remaining_size = 1usize << top_size_shift;

        while remaining_size != 0 {
            lock!(let guard = self.lock_lock());
            let tt_virt = self.tt_virt.load(Ordering::Relaxed);
            assert!(!tt_virt.is_null());
            let mut check_limit = HARVEST_ENTRIES_BETWEEN_UNLOCKS;
            let locked = LockedAspace::new(self, &guard);
            // SAFETY: `self` is an initialized `ArmAspaceType::Guest` address space with
            // `tt_virt` non-null and owned under `guard` (`self.lock`). Together with the
            // module-level `zr::static_assert!`s
            // (`MMU_GUEST_PAGE_SIZE_SHIFT == page::SHIFT as u32`,
            // `MMU_GUEST_PAGE_SIZE_SHIFT > 3`, `page::TABLE_LEVEL_SHIFT > 0`, and
            // `page::TABLE_LEVEL_SHIFT as u32 == MMU_GUEST_PAGE_SIZE_SHIFT - 3`), the `assert!`
            // above guarantees `page_size_shift == MMU_GUEST_PAGE_SIZE_SHIFT`,
            // `3 < page_size_shift < usize::BITS - 1`,
            // `page::TABLE_LEVEL_SHIFT as u32 == page_size_shift - 3`, and valid level-aligned
            // `top_index_shift` (`top_index_shift >= page_size_shift` and
            // `top_index_shift + (page::TABLE_LEVEL_SHIFT as u32) < usize::BITS`).
            // `current_vaddr_rel` and `remaining_size` start at `0` and `1usize << top_size_shift`
            // (both `page::SIZE`-aligned since `top_size_shift >= page::SHIFT as u32`), stay
            // `page::SIZE`-aligned and `<= 1usize << top_size_shift` inductively per
            // `clean_invalidate_cache`'s `# Safety` postconditions (`cleaned <= remaining_size`,
            // `cleaned > 0`, and `page::is_page_rounded(cleaned)`), satisfy `remaining_size > 0`
            // (loop guard), and satisfy `current_vaddr_rel + remaining_size ==
            // 1usize << top_size_shift <= (1usize <<
            // (top_index_shift + (page::TABLE_LEVEL_SHIFT as u32)))`. Finally, `check_limit ==
            // HARVEST_ENTRIES_BETWEEN_UNLOCKS > 0`.
            let cleaned = unsafe {
                locked.clean_invalidate_cache(
                    &mut check_limit,
                    current_vaddr_rel,
                    remaining_size,
                    top_index_shift,
                    page_size_shift,
                    tt_virt,
                )
            };
            debug_assert!(cleaned > 0);
            debug_assert!(cleaned <= remaining_size);
            remaining_size -= cleaned;
            current_vaddr_rel += cleaned;
        }
    }
}

/// Initializes parity bits and `num_mappings` counts on boot page table pages handed off from
/// physboot.
///
/// # Safety
///
/// Every page in `mmu_pages` must be a valid physmap-mapped boot page table page exclusively
/// owned by early boot handoff.
pub unsafe fn handoff_page_tables_from_physboot(mut mmu_pages: Pin<&mut VmPageDoublyLinkedList>) {
    while let Some(page_nn) = mmu_pages.as_mut().pop_front() {
        let page = VmPagePtr::new(page_nn);
        // SAFETY: Single-threaded physboot handoff owns all boot MMU pages in `mmu_pages`;
        // live `TTBR1_EL1` entries are accessed atomically through `&[Pte]`.
        unsafe {
            page.set_state(VmPageState::MMU);

            let pt_ptr: *const Pte =
                core::ptr::with_exposed_provenance(paddr_to_physmap(page.paddr()).0);
            assert!(!pt_ptr.is_null());
            let entries =
                core::slice::from_raw_parts(pt_ptr, page::SIZE / core::mem::size_of::<Pte>());
            let mut num_mappings: u32 = 0;
            for entry in entries {
                // Relaxed suffices: boot page tables are single-threaded during handoff and
                // atomic accesses only prevent data races with hardware page table walks.
                let pte = entry.load(Ordering::Relaxed);
                let with_parity = add_parity(pte);
                if with_parity != pte {
                    entry.store(with_parity, Ordering::Relaxed);
                }
                if (with_parity & MMU_PTE_VALID) != 0 {
                    num_mappings += 1;
                }
            }
            page.set_num_mappings(num_mappings);
        }
    }
}

/// Batches data-to-instruction cache maintenance and barriers across mapped page ranges.
#[derive(Default, pin_init::Zeroable)]
pub struct ArmVmICacheConsistencyManager {
    /// When set `sync_addr` will always clean to PoC, even if cleaning is not required by the
    /// implementation.
    clean_poc: bool,
    need_dsb: bool,
    need_invalidate: bool,
}

impl Drop for ArmVmICacheConsistencyManager {
    fn drop(&mut self) {
        self.finish();
    }
}

impl ArmVmICacheConsistencyManager {
    /// If a cache operation is going to be performed anyway on the addresses provided, then can
    /// avoid doing duplicate operations by insisting `sync_addr` cleans to the PoC. If `sync_addr`
    /// did not need to do any cache operation, due to CTR.IDC\[28\]=1, then this still forces it
    /// to do a clean to PoC. Note that the default clean, when CTR.IDC\[28\] = 0, is only to PoU.
    pub(super) fn force_clean_to_poc(&mut self) {
        self.clean_poc = true;
    }

    /// Cleans data cache and schedules or performs instruction cache invalidation across
    /// `start..start + len`.
    ///
    /// # Safety
    /// `start..start + len` must be a valid mapped kernel virtual address range.
    pub unsafe fn sync_addr(&mut self, start: usize, len: usize) {
        // Validate we are operating on a kernel address range.
        debug_assert!(is_kernel_address(start));

        // SAFETY: Only the boot CPU's `arm64_feature_init` writes `ARM64_CACHE_FEATURES`, before
        // secondary CPUs start and before any address space mappings run, so no write races with
        // this read.
        let features = unsafe { super::feature::ARM64_CACHE_FEATURES };

        // Use the physmap to clean the range. If we have been requested to clean to PoC then we
        // must do that now, otherwise we can either clean to POU or if the cpu allows it, skip
        // cleaning. Both of the clean functions have a DSB at the end to synchronize the DC cache
        // instructions.
        if self.clean_poc {
            // SAFETY: Caller guarantees `start..start + len` is a mapped kernel virtual range.
            unsafe { arch_clean_cache_range(start, len) };
        } else if !features.idc {
            // We need to clean to POU to maintain D->I cache coherency.
            // SAFETY: Caller guarantees `start..start + len` is a mapped kernel virtual range.
            unsafe { arm64_clean_cache_range_pou(start, len) };
        } else {
            // IDC == 1
            self.need_dsb = true;
        }

        // Do we need to invalidate the icache?
        if !features.dic {
            // yes
            // Are we VIPT or PIPT?
            if features.pipt {
                // We can invalidate just this alias of the page.
                if self.need_dsb {
                    // If we haven't DSBed earlier, we must now.
                    dsb_ishst();
                }
                // SAFETY: Caller guarantees `start..start + len` is a mapped kernel virtual range.
                unsafe { InvalidateInstructionCacheRange(start, len) };
            } else {
                // We will batch the icache global invalidate and perform it at the end.
                self.need_dsb = true;
                self.need_invalidate = true;
            }
        } else {
            // IF ctr.dic == 1, we do not need to invalidate the icache at all, but we will need to
            // insert an ISB at the end, so set need_invalidate here and sync later.
            self.need_invalidate = true;
        }
    }

    /// Completes any pending barriers or batched instruction cache invalidations.
    pub fn finish(&mut self) {
        if !self.need_invalidate {
            return;
        }

        // Previously we were instructed to DSB, so do so here before any icache flushing or
        // syncing.
        if self.need_dsb {
            dsb_ishst();
        }

        // SAFETY: Only the boot CPU's `arm64_feature_init` writes `ARM64_CACHE_FEATURES`, before
        // secondary CPUs start, so no write races with this read.
        let dic = unsafe { super::feature::ARM64_CACHE_FEATURES.dic };

        // In the ideal scenario where the cpu is both instruction to data and data to instruction
        // coherent, we only need a data barrier and instruction barrier to keep the cpu from
        // prefetching around the barrier.
        // NOTE 1: if DIC is set, then we do not need to concern ourselves with aliased pages,
        // and thus VIPT and PIPT are not relevant.
        // NOTE 2: if DIC is 1 then IDC must also be 1.
        if dic {
            isb();
            return;
        }

        // If we're here and `need_invalidate` is set we must be VIPT and we do not know all of
        // the virtual aliases of the sections we cleaned so our only option is to
        // dump the entire icache.
        invalidate_global_instruction_cache();
        self.need_invalidate = false;
    }
}

/// Zeroes a single `page::SIZE` page using `dc zva`.
///
/// # Safety
/// `_ptr` must point to a valid writable page-aligned (`page::SIZE`) Normal Cacheable memory
/// region of size `page::SIZE`, and `ARM64_CACHE_FEATURES.zva_size` must have been initialized to
/// a non-zero power-of-two cache block size `<= page::SIZE`.
pub unsafe fn arch_zero_page(_ptr: *mut core::ffi::c_void) {
    // SAFETY: Only the boot CPU's `arm64_feature_init` writes `ARM64_CACHE_FEATURES`, before
    // secondary CPUs start and before `arch_zero_page` is called, so no write races with this read.
    let zva_size = unsafe { super::feature::ARM64_CACHE_FEATURES.zva_size } as usize;

    let mut ptr = _ptr.expose_provenance();
    debug_assert!(
        zva_size != 0
            && zva_size <= page::SIZE
            && page::SIZE.is_multiple_of(zva_size)
            && is_rounded(ptr, page::SIZE)
    );
    let end_ptr = ptr + page::SIZE;
    while ptr < end_ptr {
        // SAFETY: Caller guarantees `_ptr.._ptr + page::SIZE` is valid Normal Cacheable page
        // memory, and `ptr` remains aligned within `_ptr..end_ptr`.
        unsafe {
            core::arch::asm!("dc zva, {p}", p = in(reg) ptr, options(nostack, preserves_flags));
        }
        ptr += zva_size;
    }
}

/// Translates `va` using hardware `AT` instructions and writes the resulting physical address to
/// `*pa`.
pub fn arm64_mmu_translate(
    va: VAddr,
    pa: &mut PAddr,
    user: bool,
    write: bool,
) -> Result<(), Status> {
    // disable interrupts around this operation to make the at/par instruction combination atomic
    let va = va.0;
    let par: u64;
    {
        let _irqd = crate::arch_rs::InterruptDisableGuard::new();

        // SAFETY: `AT` writes `PAR_EL1` without dereferencing memory; `_irqd` keeps local IRQs
        // disabled through the `PAR_EL1` read.
        unsafe {
            if user {
                if write {
                    core::arch::asm!(
                        "at s1e0w, {va}",
                        va = in(reg) va,
                        options(nostack, preserves_flags)
                    );
                } else {
                    core::arch::asm!(
                        "at s1e0r, {va}",
                        va = in(reg) va,
                        options(nostack, preserves_flags)
                    );
                }
            } else if write {
                core::arch::asm!(
                    "at s1e1w, {va}",
                    va = in(reg) va,
                    options(nostack, preserves_flags)
                );
            } else {
                core::arch::asm!(
                    "at s1e1r, {va}",
                    va = in(reg) va,
                    options(nostack, preserves_flags)
                );
            }
        }

        // Explicitly synchronize before reading from the PAR register, as documented as a
        // general requirement after modifying a control register that affects the result
        // of another one.
        isb();

        par = arm_rsr64!("par_el1");
    }

    // if bit 0 is clear, the translation succeeded
    if (par & 1) != 0 {
        return Err(Status::NOT_FOUND);
    }

    // physical address is stored in bits [51..12], naturally aligned
    let paddr = ((par & 0x000f_ffff_ffff_f000) as usize) | (va & (page::SIZE - 1));
    *pa = PAddr(paddr);

    Ok(())
}

/// Captures boot `TTBR0_EL1`/`TTBR1_EL1` root page table addresses and initializes the ASID
/// allocator.
///
/// # Safety
/// Must be called at most once during single-threaded early boot on the boot CPU after CPU MMU
/// features (`ARM64_MMU_FEATURES`) have been initialized and before secondary CPUs are started.
pub unsafe fn arm64_mmu_early_init() {
    root_lower_page_table_phys.store(TTBR0_EL1.read().addr(), Ordering::Relaxed);
    root_kernel_page_table_phys.store(TTBR1_EL1.read().addr(), Ordering::Relaxed);

    // SAFETY: Only the boot CPU's `arm64_feature_init` writes `ARM64_MMU_FEATURES`, before any
    // other CPU starts and before `arm64_mmu_early_init` runs, so no write races with this read.
    let mmu_features = unsafe { super::feature::ARM64_MMU_FEATURES };
    debug_assert_ne!(mmu_features.asid_width, Arm64AsidWidth::Unknown);

    let hw_af = boot_options::BootOptions::get().arm64_enable_hw_af && mmu_features.accessed_bit;
    FEAT_HW_AF_ENABLED.store(hw_af, Ordering::Relaxed);
    if hw_af {
        dprintf!(INFO, "mmu: hardware access flag enabled\n");
    } else {
        dprintf!(INFO, "mmu: hardware access flag disabled\n");
    }

    // Our current ASID allocation scheme is very naive and allocates a unique ASID to every
    // address space, which means that there are often not enough ASIDs when the machine uses 8-bit
    // ASIDs. Therefore, if we detect that we are only given 8-bit ASIDs, disable their use.
    let enabled = boot_options::BootOptions::get().arm64_enable_asid
        && mmu_features.asid_width != Arm64AsidWidth::Asid8;
    FEAT_ASID_ENABLED.store(enabled, Ordering::Relaxed);

    // After we've probed the feature set and parsed the boot options, initialize the asid
    // allocator.
    if enabled {
        // SAFETY: Caller guarantees single-threaded one-time boot CPU execution after CPU features
        // have been initialized and before any concurrent ASID allocator accesses.
        unsafe { asid_allocator_init() };
    } else {
        dprintf!(INFO, "mmu: not using ASIDs\n");
    }
}

/// Reports supported user address tagging hardware features
/// (`ZX_ARM64_FEATURE_ADDRESS_TAGGING_TBI`).
pub fn arch_address_tagging_features() -> u32 {
    zr::static_assert!((MMU_TCR_FLAGS_USER & MMU_TCR_TBI0) != 0);
    ZX_ARM64_FEATURE_ADDRESS_TAGGING_TBI
}

#[cfg(ktest)]
/// arm64 mmu tests
#[unittest::suite(name = "arm64_mmu")]
mod tests {
    use super::super::{
        KERNEL_ASPACE_BASE, KERNEL_ASPACE_SIZE, USER_ASPACE_BASE, USER_ASPACE_SIZE,
        USER_RESTRICTED_ASPACE_SIZE,
    };
    use crate::vm::physmap::physmap_size;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use regio::arm64::{SysReg, spec};
    use unittest::{
        assert_eq, assert_false, assert_ne, assert_ok, assert_true, expect_eq, expect_false,
        expect_ne, expect_ok, expect_true, subtest, test_helper, unwrap_ok,
    };

    const TEST_VIRTUAL_ADDRESS: usize = 1usize << 30; // arbitrary address

    // The layout of the aspaces that make up a shared process, as in `ProcessDispatcher`.
    const RESTRICTED_ASPACE_BASE: usize = USER_ASPACE_BASE;
    const RESTRICTED_ASPACE_SIZE: usize = USER_RESTRICTED_ASPACE_SIZE;
    const SHARED_ASPACE_BASE: usize = RESTRICTED_ASPACE_BASE + RESTRICTED_ASPACE_SIZE + page::SIZE;
    const SHARED_ASPACE_SIZE: usize = USER_ASPACE_BASE + USER_ASPACE_SIZE - SHARED_ASPACE_BASE;

    /// Declares shared, restricted, and unified aspaces under the given names and initializes
    /// them. The caller must destroy the unified aspace before the other two.
    macro_rules! init_unified_aspaces {
        ($shared:ident, $restricted:ident, $unified:ident) => {
            // SAFETY: `[SHARED_ASPACE_BASE, SHARED_ASPACE_BASE + SHARED_ASPACE_SIZE)` is a valid
            // shared user range, `paf` is `None`, and the caller destroys `$shared` before drop.
            let shared_init = unsafe {
                ArmArchVmAspace::new(
                    SHARED_ASPACE_BASE,
                    SHARED_ASPACE_SIZE,
                    ArmAspaceType::User,
                    None,
                )
            };
            stack_pin_init!(let $shared = shared_init);
            // SAFETY: `[RESTRICTED_ASPACE_BASE, RESTRICTED_ASPACE_BASE + RESTRICTED_ASPACE_SIZE)`
            // is a valid restricted user range, `paf` is `None`, and the caller destroys
            // `$restricted` before drop.
            let restricted_init = unsafe {
                ArmArchVmAspace::new(
                    RESTRICTED_ASPACE_BASE,
                    RESTRICTED_ASPACE_SIZE,
                    ArmAspaceType::User,
                    None,
                )
            };
            stack_pin_init!(let $restricted = restricted_init);
            // A unified aspace manages no mappings of its own, so it has an empty range.
            // SAFETY: `(0, 0)` is the valid empty range for a unified user aspace, `paf` is
            // `None`, and the caller destroys `$unified` before drop.
            let unified_init = unsafe { ArmArchVmAspace::new(0, 0, ArmAspaceType::User, None) };
            stack_pin_init!(let $unified = unified_init);

            {
                let mut destroy_shared = zr::defer(|| {
                    // SAFETY: `$shared` is local and inactive; `$unified` is destroyed first
                    // (LIFO) if its init ran, and `destroy()` permits uninitialized or partially
                    // initialized shared aspaces.
                    let _ = unsafe { $shared.destroy() };
                });
                // SAFETY: `$shared` is freshly constructed with the range of a shared aspace.
                assert_ok!(unsafe { $shared.init_shared() });
                let mut destroy_restricted = zr::defer(|| {
                    // SAFETY: `$restricted` is local and inactive; `$unified` is destroyed first
                    // (LIFO) if its init ran, and `destroy()` permits uninitialized aspaces.
                    let _ = unsafe { $restricted.destroy() };
                });
                // SAFETY: `$restricted` is freshly constructed with the range of a restricted
                // aspace.
                assert_ok!(unsafe { $restricted.init_restricted() });
                let mut destroy_unified = zr::defer(|| {
                    // SAFETY: `$unified` is local and inactive; `$shared` and `$restricted` are
                    // still live (destroyed later in LIFO order), and `destroy()` permits
                    // uninitialized aspaces.
                    let _ = unsafe { $unified.destroy() };
                });
                // SAFETY: `$unified` is freshly constructed, `$restricted` is still empty and
                // covers top-level entries disjoint from `$shared`, and both outlive `$unified`.
                assert_ok!(unsafe { $unified.init_unified(&$shared, &$restricted) });
                destroy_unified.cancel();
                destroy_restricted.cancel();
                destroy_shared.cancel();
            }
        };
    }

    #[doc = "new-from-flags"]
    #[test]
    fn new_from_flags() {
        // SAFETY: Valid user range, `paf` is `None`, and `init*` is never called before drop.
        let user_init =
            unsafe { ArmArchVmAspace::new_from_flags(USER_ASPACE_BASE, USER_ASPACE_SIZE, 0, None) };
        stack_pin_init!(let user = user_init);
        expect_true!(user.aspace_type == ArmAspaceType::User);

        // SAFETY: Valid kernel range, `paf` is `None`, and `init*` is never called before drop.
        let kernel_init = unsafe {
            ArmArchVmAspace::new_from_flags(
                KERNEL_ASPACE_BASE,
                KERNEL_ASPACE_SIZE,
                ARCH_ASPACE_FLAG_KERNEL,
                None,
            )
        };
        stack_pin_init!(let kernel = kernel_init);
        expect_true!(kernel.aspace_type == ArmAspaceType::Kernel);

        // SAFETY: Valid guest range, `paf` is `None`, and `init*` is never called before drop.
        let guest_init = unsafe {
            ArmArchVmAspace::new_from_flags(0, 2 * page::SIZE, ARCH_ASPACE_FLAG_GUEST, None)
        };
        stack_pin_init!(let guest = guest_init);
        expect_true!(guest.aspace_type == ArmAspaceType::Guest);
    }

    #[doc = "perms"]
    #[test]
    fn perms() {
        // SAFETY: `[USER_ASPACE_BASE, USER_ASPACE_BASE + USER_ASPACE_SIZE)` is a valid user range,
        // `paf` is `None`, and all mappings are unmapped and `destroy()` called before drop.
        let aspace_init = unsafe {
            ArmArchVmAspace::new(USER_ASPACE_BASE, USER_ASPACE_SIZE, ArmAspaceType::User, None)
        };
        stack_pin_init!(let aspace = aspace_init);
        // SAFETY: `aspace` is freshly constructed with valid user range `[USER_ASPACE_BASE, ...)`.
        expect_ok!(unsafe { aspace.init() });

        let map_query_test = subtest!(|mmu_perms: ArchMmuFlags| {
            let (vm_page, pa_typed) = pmm::alloc_page(0).expect("pmm::alloc_page failed");
            let pa = pa_typed.0 as u64;
            // SAFETY: `aspace` is initialized and never switched onto a CPU; `pa` is owned here.
            expect_ok!(unsafe {
                aspace.map(TEST_VIRTUAL_ADDRESS, &[pa_typed], mmu_perms, ExistingEntryAction::Error)
            });

            let mut query_pa = 0;
            let mut query_flags = 0;
            expect_ok!(aspace.query(TEST_VIRTUAL_ADDRESS).map(|(pa_out, flags_out)| {
                query_pa = pa_out;
                query_flags = flags_out;
            }));
            expect_eq!(pa, query_pa);
            expect_eq!(mmu_perms, query_flags);

            // FUTURE ENHANCEMENT: use a private api to read the terminal page table entry
            // and validate the bits that were set.

            // SAFETY: `aspace` is inactive so unmapping `TEST_VIRTUAL_ADDRESS` affects no runner.
            let unmap_res =
                unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 1, ARCH_UNMAP_OPTION_NONE) };
            expect_ok!(unmap_res);
            if unmap_res.is_ok() {
                // SAFETY: `vm_page` was allocated exclusively for this iteration and unmapped.
                unsafe { pmm::free_page(vm_page) };
            }
        });

        // map nox page, query to see that X bit isn't set
        expect_true!(map_query_test(ARCH_MMU_FLAG_PERM_READ));
        expect_true!(map_query_test(ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE));
        expect_true!(map_query_test(ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_EXECUTE));
        expect_true!(map_query_test(
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE
        ));

        // map X page, query to see that X bit is set
        expect_true!(map_query_test(ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ));
        expect_true!(map_query_test(
            ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE
        ));
        expect_true!(map_query_test(
            ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_EXECUTE
        ));
        expect_true!(map_query_test(
            ARCH_MMU_FLAG_PERM_USER
                | ARCH_MMU_FLAG_PERM_READ
                | ARCH_MMU_FLAG_PERM_WRITE
                | ARCH_MMU_FLAG_PERM_EXECUTE
        ));

        // TODO: https://fxbug.dev/42169684 Add a more comprehensive test that reads back the page
        // table entries and all the translation tables leading up to it to make sure the
        // permission bits are set properly. Requires plumbing through some code to the
        // ArmArchVmAspace to return a copy of all the levels of the translation tables and
        // terminal entry.

        // SAFETY: `aspace` was never active on any CPU and all mappings have been unmapped.
        expect_ok!(unsafe { aspace.destroy() });
    }

    #[doc = "destroy-without-init"]
    #[test]
    fn destroy_without_init() {
        // See that it's OK to Destroy even if Init was never called.
        // SAFETY: `[USER_ASPACE_BASE, USER_ASPACE_BASE + USER_ASPACE_SIZE)` is a valid user range,
        // `paf` is `None`, and `destroy()` is called before drop.
        let aspace_init = unsafe {
            ArmArchVmAspace::new(USER_ASPACE_BASE, USER_ASPACE_SIZE, ArmAspaceType::User, None)
        };
        stack_pin_init!(let aspace = aspace_init);
        // SAFETY: `aspace` is local, inactive, and `destroy()` permits uninitialized aspaces.
        assert_ok!(unsafe { aspace.destroy() });

        // See that double Destroy is also OK.
        // SAFETY: `aspace` remains local and inactive with `tt_virt == null`.
        assert_ok!(unsafe { aspace.destroy() });
    }

    #[doc = "non-physmap-exec"]
    #[test]
    fn non_physmap_exec() {
        // SAFETY: `[USER_ASPACE_BASE, USER_ASPACE_BASE + USER_ASPACE_SIZE)` is a valid user range,
        // `paf` is `None`, and `destroy_aspace` / explicit teardown destroys `aspace` before drop.
        let aspace_init = unsafe {
            ArmArchVmAspace::new(USER_ASPACE_BASE, USER_ASPACE_SIZE, ArmAspaceType::User, None)
        };
        stack_pin_init!(let aspace = aspace_init);
        let mut destroy_aspace = zr::defer(|| {
            // SAFETY: `aspace` is local and inactive, and `destroy()` permits uninitialized
            // aspaces.
            let _ = unsafe { aspace.destroy() };
        });
        // SAFETY: `aspace` is freshly constructed with valid user range `[USER_ASPACE_BASE, ...)`.
        assert_ok!(unsafe { aspace.init() });

        // Choose a physical address outside the physmap range to verify that cache maintenance
        // during executable mappings does not attempt to dereference an unmapped physmap virtual
        // address.
        let pa = page::round_up(physmap_size()) as u64;
        let pa_typed = PAddr(pa as usize);
        assert_false!(is_physmap_phys_addr(pa_typed));

        const RX_FLAGS: ArchMmuFlags =
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_EXECUTE | ARCH_MMU_FLAG_CACHED;
        const RO_FLAGS: ArchMmuFlags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_CACHED;

        // SAFETY: `aspace` is never switched onto a CPU so no hardware dereferences `pa`.
        expect_ok!(unsafe {
            aspace.map(TEST_VIRTUAL_ADDRESS, &[pa_typed], RX_FLAGS, ExistingEntryAction::Error)
        });
        let mut query_pa = 0;
        let mut query_flags = 0;
        expect_ok!(aspace.query(TEST_VIRTUAL_ADDRESS).map(|(pa_out, flags_out)| {
            query_pa = pa_out;
            query_flags = flags_out;
        }));
        expect_eq!(pa, query_pa);
        expect_eq!(RX_FLAGS, query_flags);
        // SAFETY: `aspace` is local and inactive.
        expect_ok!(unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 1, ARCH_UNMAP_OPTION_NONE) });

        // SAFETY: `aspace` is never switched onto a CPU so no hardware dereferences `pa`.
        expect_ok!(unsafe { aspace.map_contiguous(TEST_VIRTUAL_ADDRESS, pa, 1, RX_FLAGS) });
        // SAFETY: `aspace` is local and inactive.
        expect_ok!(unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 1, ARCH_UNMAP_OPTION_NONE) });

        // SAFETY: `aspace` is never switched onto a CPU so no hardware dereferences `pa`.
        expect_ok!(unsafe {
            aspace.map(TEST_VIRTUAL_ADDRESS, &[pa_typed], RO_FLAGS, ExistingEntryAction::Error)
        });
        // SAFETY: `aspace` is local and inactive.
        expect_ok!(unsafe {
            aspace.protect(TEST_VIRTUAL_ADDRESS, 1, RX_FLAGS, ARCH_UNMAP_OPTION_NONE)
        });
        // SAFETY: `aspace` is local and inactive.
        expect_ok!(unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 1, ARCH_UNMAP_OPTION_NONE) });

        destroy_aspace.cancel();
        // SAFETY: `aspace` was never active on any CPU and all mappings have been unmapped.
        expect_ok!(unsafe { aspace.destroy() });
    }

    #[doc = "upgrade-parity-and-ro-bbm"]
    #[test]
    fn upgrade_parity_and_ro_bbm() {
        // SAFETY: `[USER_ASPACE_BASE, USER_ASPACE_BASE + USER_ASPACE_SIZE)` is a valid user range,
        // `paf` is `None`, and `destroy_aspace` / explicit teardown destroys `aspace` before drop.
        let aspace_init = unsafe {
            ArmArchVmAspace::new(USER_ASPACE_BASE, USER_ASPACE_SIZE, ArmAspaceType::User, None)
        };
        stack_pin_init!(let aspace = aspace_init);
        let mut destroy_aspace = zr::defer(|| {
            // SAFETY: `aspace` is local and inactive; `unmap_pages` runs first (LIFO) if `map`
            // succeeded, and `destroy()` permits uninitialized aspaces.
            let _ = unsafe { aspace.destroy() };
        });
        // SAFETY: `aspace` is freshly constructed with valid user range `[USER_ASPACE_BASE, ...)`.
        assert_ok!(unsafe { aspace.init() });

        // Align `pa0` to `2 * page::SIZE` outside the physmap so `pa1 = pa0 | page::SIZE` toggles
        // bit 12 without carry, guaranteeing opposite popcount parities (`MMU_PTE_RES_PARITY` set
        // on exactly one of the two leaf PTEs).
        let pa0 = ((page::round_up(physmap_size()) + page::SIZE) & !(2 * page::SIZE - 1)) as u64;
        let pa1 = pa0 | (page::SIZE as u64);
        assert_ne!(pa0.count_ones() % 2, pa1.count_ones() % 2);
        let pa0_typed = PAddr(pa0 as usize);
        let pa1_typed = PAddr(pa1 as usize);

        const RW_FLAGS: ArchMmuFlags =
            ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE;
        const RO_FLAGS: ArchMmuFlags = ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ;

        // SAFETY: `aspace` is never switched onto a CPU so no hardware dereferences `pa0` or `pa1`.
        assert_ok!(unsafe {
            aspace.map(
                TEST_VIRTUAL_ADDRESS,
                &[pa0_typed, pa1_typed],
                RW_FLAGS,
                ExistingEntryAction::Error,
            )
        });
        let mut unmap_pages = zr::defer(|| {
            // SAFETY: `aspace` is initialized, local, and inactive, and `[TEST_VIRTUAL_ADDRESS,
            // TEST_VIRTUAL_ADDRESS + 2 * page::SIZE)` lies within `aspace`'s user bounds.
            let _ = unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 2, ARCH_UNMAP_OPTION_NONE) };
        });

        {
            lock!(let guard = aspace.lock_lock());
            let locked = LockedAspace::new(&aspace, &guard);
            let vaddr_base = aspace.vaddr_base.load(Ordering::Relaxed);
            let top_size_shift = aspace.top_size_shift.load(Ordering::Relaxed);
            let top_index_shift = aspace.top_index_shift.load(Ordering::Relaxed);
            let tt_virt = aspace.tt_virt.load(Ordering::Relaxed);

            // Re-upgrading unchanged non-RO entries across both parity states must skip PTE writes
            // and queue zero TLB invalidations.
            {
                stack_pin_init!(let cm = ConsistencyManager::new(&locked));
                let paddrs = [pa0_typed, pa1_typed];
                let mut cursor =
                    MappingCursor::new(&paddrs, page::SIZE, VAddr(TEST_VIRTUAL_ADDRESS));
                assert_true!(
                    cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift)
                );
                // SAFETY: `aspace` is initialized and `tt_virt` is protected by `guard`.
                let (res, mapped) = unsafe {
                    locked.map_page_table(
                        aspace.mmu_params_from_flags(RW_FLAGS),
                        false,
                        top_index_shift,
                        tt_virt,
                        ExistingEntryAction::Upgrade,
                        &mut cursor,
                        cm.as_mut(),
                    )
                };
                expect_ok!(res);
                expect_eq!(mapped, 0);
                expect_eq!(cm.num_pending_tlbs, 0);
            }

            // Upgrading with `ro = true` and the same output address must neither downgrade
            // permissions nor flush.
            {
                stack_pin_init!(let cm = ConsistencyManager::new(&locked));
                cm.as_mut().flush_entry(TEST_VIRTUAL_ADDRESS + 2 * page::SIZE, true);
                expect_eq!(cm.num_pending_tlbs, 1);

                let paddrs = [pa0_typed];
                let mut cursor =
                    MappingCursor::new(&paddrs, page::SIZE, VAddr(TEST_VIRTUAL_ADDRESS));
                assert_true!(
                    cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift)
                );
                // SAFETY: `aspace` is initialized and `tt_virt` is protected by `guard`.
                let (res, mapped) = unsafe {
                    locked.map_page_table(
                        aspace.mmu_params_from_flags(RO_FLAGS),
                        true,
                        top_index_shift,
                        tt_virt,
                        ExistingEntryAction::Upgrade,
                        &mut cursor,
                        cm.as_mut(),
                    )
                };
                expect_ok!(res);
                expect_eq!(mapped, 0);
                expect_eq!(cm.num_pending_tlbs, 1);
                let mut query_pa = 0;
                let mut query_flags = 0;
                expect_ok!(locked.query_locked(TEST_VIRTUAL_ADDRESS).map(|(pa_out, flags_out)| {
                    query_pa = pa_out;
                    query_flags = flags_out;
                }));
                expect_eq!(pa0, query_pa);
                expect_eq!(RW_FLAGS, query_flags);
            }

            // Upgrading with `ro = true` and a different output address must perform synchronous
            // break-before-make (draining `cm` via `cm.flush()`) before installing the new PTE.
            {
                stack_pin_init!(let cm = ConsistencyManager::new(&locked));
                cm.as_mut().flush_entry(TEST_VIRTUAL_ADDRESS + 2 * page::SIZE, true);
                expect_eq!(cm.num_pending_tlbs, 1);

                let paddrs = [pa1_typed];
                let mut cursor =
                    MappingCursor::new(&paddrs, page::SIZE, VAddr(TEST_VIRTUAL_ADDRESS));
                assert_true!(
                    cursor.set_vaddr_relative_offset(VAddr(vaddr_base), 1usize << top_size_shift)
                );
                // SAFETY: `aspace` is initialized and `tt_virt` is protected by `guard`.
                let (res, mapped) = unsafe {
                    locked.map_page_table(
                        aspace.mmu_params_from_flags(RO_FLAGS),
                        true,
                        top_index_shift,
                        tt_virt,
                        ExistingEntryAction::Upgrade,
                        &mut cursor,
                        cm.as_mut(),
                    )
                };
                expect_ok!(res);
                expect_eq!(mapped, 0);
                expect_eq!(cm.num_pending_tlbs, 0);
                let mut query_pa = 0;
                let mut query_flags = 0;
                expect_ok!(locked.query_locked(TEST_VIRTUAL_ADDRESS).map(|(pa_out, flags_out)| {
                    query_pa = pa_out;
                    query_flags = flags_out;
                }));
                expect_eq!(pa1, query_pa);
                expect_eq!(RO_FLAGS, query_flags);
            }
        }

        unmap_pages.cancel();
        // SAFETY: `aspace` is local and inactive; unmap both pages before teardown.
        expect_ok!(unsafe { aspace.unmap(TEST_VIRTUAL_ADDRESS, 2, ARCH_UNMAP_OPTION_NONE) });
        destroy_aspace.cancel();
        // SAFETY: `aspace` was never active on any CPU and all mappings have been unmapped.
        expect_ok!(unsafe { aspace.destroy() });
    }

    #[doc = "unified-asid"]
    #[test]
    fn unified_asid() {
        init_unified_aspaces!(shared, restricted, unified);

        // The ASID and L0 table pointer tracked on `restricted` for its attached unified aspace.
        let restricted_unified_state = || {
            lock!(let guard = restricted.lock_lock());
            (guard.state().unified_asid, guard.state().unified_tt_virt)
        };
        let top_pte = |aspace: &ArmArchVmAspace, index: usize| {
            lock!(let guard = aspace.lock_lock());
            let locked = LockedAspace::new(aspace, &guard);
            // Relaxed: read under `aspace.lock` (`guard`) on a test-local inactive aspace.
            let tt_virt = aspace.tt_virt.load(Ordering::Relaxed);
            let page_size_shift = aspace.page_size_shift.load(Ordering::Relaxed);
            // SAFETY: `aspace` is initialized and `tt_virt` is protected by `guard`.
            let table = unsafe { locked.page_table_slice(tt_virt, page_size_shift) };
            // Relaxed: reading L0 PTE under `aspace.lock` (`guard`); no concurrent writers.
            load_pte(&table[index], Ordering::Relaxed)
        };

        // The unified aspace owns its own top-level page table and ASID, distinct from both
        // constituent aspaces, and `restricted` tracks both for L0 mirroring and TLB shootdowns.
        expect_ne!(restricted.arch_table_phys(), unified.arch_table_phys());
        expect_ne!(shared.arch_table_phys(), unified.arch_table_phys());
        let (tracked_asid, tracked_tt_virt) = restricted_unified_state();
        // Relaxed: `unified` is a test-local aspace initialized above with no concurrent writers.
        let unified_tt_virt = unified.tt_virt.load(Ordering::Relaxed);
        expect_eq!(
            unified_tt_virt,
            tracked_tt_virt.map_or(core::ptr::null_mut(), core::ptr::NonNull::as_ptr)
        );
        if FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
            expect_ne!(restricted.arch_asid(), unified.arch_asid());
            expect_ne!(shared.arch_asid(), unified.arch_asid());
            expect_eq!(unified.arch_asid(), tracked_asid);
        } else {
            // Without ASIDs all user aspaces use the same one, so there is nothing more to cover.
            expect_eq!(MMU_ARM64_FIRST_USER_ASID, unified.arch_asid());
            expect_eq!(MMU_ARM64_UNUSED_ASID, tracked_asid);
        }

        // Shared top-level entries must be copied into `unified`, while `restricted`'s upper half
        // must remain completely invalid so restricted mode cannot walk into the shared region.
        let shared_start = SHARED_ASPACE_BASE >> MMU_USER_TOP_SHIFT;
        let shared_end = (SHARED_ASPACE_BASE + (SHARED_ASPACE_SIZE - 1)) >> MMU_USER_TOP_SHIFT;
        for i in shared_start..=shared_end {
            let s_pte = top_pte(&shared, i);
            let u_pte = top_pte(&unified, i);
            let r_pte = top_pte(&restricted, i);
            expect_eq!(s_pte & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
            expect_eq!(u_pte & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
            expect_eq!(s_pte & MMU_PTE_OUTPUT_ADDR_MASK, u_pte & MMU_PTE_OUTPUT_ADDR_MASK);
            expect_eq!(u_pte & TableDescriptor::UXN_TABLE_MASK, 0);
            expect_eq!(r_pte, MMU_PTE_DESCRIPTOR_INVALID);
        }

        // Run both ways of invalidating restricted mappings (entry by entry and by ASID) and
        // confirm top-level L0 entries mirror into `unified` on map and clear on unmap.
        let (vm_page, pa) = pmm::alloc_page(0).expect("pmm::alloc_page failed");
        let paddrs = [pa; MAX_PENDING_TLBS + 1];
        const USER_READ: ArchMmuFlags = ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ;
        let l0_index = TEST_VIRTUAL_ADDRESS >> MMU_USER_TOP_SHIFT;
        for count in [1, paddrs.len()] {
            // SAFETY: `restricted` is never switched onto a CPU; `pa` is owned here.
            expect_ok!(unsafe {
                restricted.map(
                    TEST_VIRTUAL_ADDRESS,
                    &paddrs[..count],
                    USER_READ,
                    ExistingEntryAction::Error,
                )
            });
            let r_pte = top_pte(&restricted, l0_index);
            let u_pte = top_pte(&unified, l0_index);
            expect_eq!(r_pte & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
            expect_eq!(u_pte & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
            expect_eq!(r_pte & MMU_PTE_OUTPUT_ADDR_MASK, u_pte & MMU_PTE_OUTPUT_ADDR_MASK);
            expect_eq!(r_pte & TableDescriptor::UXN_TABLE_MASK, 0);
            expect_eq!(u_pte & TableDescriptor::UXN_TABLE_MASK, TableDescriptor::UXN_TABLE_MASK);

            // SAFETY: `restricted` is inactive so unmapping the pages affects no runner.
            expect_ok!(unsafe {
                restricted.unmap(TEST_VIRTUAL_ADDRESS, count, ARCH_UNMAP_OPTION_NONE)
            });
            expect_eq!(top_pte(&restricted, l0_index), MMU_PTE_DESCRIPTOR_INVALID);
            expect_eq!(top_pte(&unified, l0_index), MMU_PTE_DESCRIPTOR_INVALID);
        }

        // Reclaiming an unaccessed top-level page table via `harvest_accessed` must also clear
        // the mirrored L0 entry in `unified`.
        // SAFETY: `restricted` is never switched onto a CPU; `pa` is owned here.
        expect_ok!(unsafe {
            restricted.map(TEST_VIRTUAL_ADDRESS, &[pa], USER_READ, ExistingEntryAction::Error)
        });
        expect_eq!(
            top_pte(&unified, l0_index) & MMU_PTE_DESCRIPTOR_MASK,
            MMU_PTE_L012_DESCRIPTOR_TABLE
        );
        let slot_pages = ((1usize << MMU_USER_TOP_SHIFT) - RESTRICTED_ASPACE_BASE) / page::SIZE;
        // First harvest clears the software AF bit on the L0 entry; second reclaims the L1 table.
        for _ in 0..2 {
            // SAFETY: `restricted` is local and inactive; `pa` remains live until freed below.
            expect_ok!(unsafe {
                restricted.harvest_accessed(
                    RESTRICTED_ASPACE_BASE,
                    slot_pages,
                    NonTerminalAction::FreeUnaccessed,
                    TerminalAction::UpdateAgeAndHarvest,
                )
            });
        }
        expect_eq!(top_pte(&restricted, l0_index), MMU_PTE_DESCRIPTOR_INVALID);
        expect_eq!(top_pte(&unified, l0_index), MMU_PTE_DESCRIPTOR_INVALID);

        // SAFETY: `vm_page` was allocated exclusively for this test and is unmapped again.
        unsafe { pmm::free_page(vm_page) };

        // SAFETY: `unified` was never active on any CPU and `shared` and `restricted` are live.
        expect_ok!(unsafe { unified.destroy() });
        let (tracked_asid, tracked_tt_virt) = restricted_unified_state();
        expect_eq!(MMU_ARM64_UNUSED_ASID, tracked_asid);
        expect_true!(tracked_tt_virt.is_none());
        // SAFETY: `restricted` was never active on any CPU, is empty, and `unified` is gone.
        expect_ok!(unsafe { restricted.destroy() });
        // SAFETY: `shared` was never active on any CPU, is empty, and `unified` is gone.
        expect_ok!(unsafe { shared.destroy() });
    }

    #[doc = "restricted-context-switch"]
    #[test]
    fn restricted_context_switch() {
        init_unified_aspaces!(shared, restricted, unified);

        {
            // With interrupts off this thread stays on this CPU and nothing else switches aspaces
            // on it, so the registers are ours to change as long as they are put back.
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();

            // Unit tests run with a user aspace of their own attached. Set it aside in favor of
            // the kernel-only configuration, which is what `context_switch` starts from and ends
            // in when it is given no aspace.
            let saved_ttbr = SysReg::<spec::TTBR0_EL1, u64>::new().read();
            let saved_tcr = SysReg::<spec::TCR_EL1, u64>::new().read();
            // SAFETY: Disables `TTBR0_EL1` user walks while preserving `TTBR1_EL1` kernel mappings.
            // Interrupts are disabled and nothing accesses user memory until the saved values are
            // written back below.
            unsafe { arm_wsr64!("tcr_el1", MMU_TCR_FLAGS_KERNEL) };
            isb();
            // SAFETY: User walks are disabled and synchronized, so clearing `ttbr0_el1` performs
            // no table walks and touches no Rust memory.
            unsafe { arm_wsr64!("ttbr0_el1", 0u64) };
            isb();

            #[test_helper]
            fn switch(from: Option<&ArmArchVmAspace>, to: Option<&ArmArchVmAspace>) -> bool {
                // SAFETY: Interrupts are disabled, `from` is what the previous switch left
                // active on this CPU (kernel-only at first), all test aspaces (including
                // `unified`'s constituents) stay live while loaded, and nothing accesses user
                // memory.
                unsafe { ArmArchVmAspace::context_switch(from, to) };

                let (expected_ttbr, expected_tcr) = match to {
                    Some(aspace) => (
                        (u64::from(aspace.arch_asid()) << 48) | aspace.arch_table_phys(),
                        tcr_flags_user(),
                    ),
                    None => (0, MMU_TCR_FLAGS_KERNEL),
                };
                expect_eq!(expected_ttbr, SysReg::<spec::TTBR0_EL1, u64>::new().read());
                expect_eq!(expected_tcr, SysReg::<spec::TCR_EL1, u64>::new().read());
            }

            // Every kind of switch into and out of a restricted aspace: from and to kernel-only,
            // its unified aspace, and an unrelated user aspace.
            expect_true!(switch(None, Some(&restricted)));
            expect_true!(switch(Some(&restricted), Some(&unified)));
            expect_true!(switch(Some(&unified), Some(&restricted)));
            expect_true!(switch(Some(&restricted), Some(&shared)));
            expect_true!(switch(Some(&shared), Some(&restricted)));
            expect_true!(switch(Some(&restricted), None));

            // Restore the registers that were active on entry using the same ordering as
            // `context_switch`: synchronize `TTBR0_EL1` while `EPD0 = 1`, flush the shared user
            // ASID before clearing `EPD0` when ASIDs are disabled, then restore and synchronize
            // `TCR_EL1`.
            // SAFETY: Kernel-only configuration (`EPD0 = 1`) is active again, so loading
            // `saved_ttbr` performs no table walks and touches no Rust memory.
            unsafe { arm_wsr64!("ttbr0_el1", saved_ttbr) };
            isb();
            // Relaxed: `FEAT_ASID_ENABLED` is written once during early boot in
            // `arm64_mmu_early_init` before secondary CPUs start or tests run.
            if !FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                arm64_tlbi_asid!(aside1, MMU_ARM64_FIRST_USER_ASID);
                dsb_ish();
                isb();
            }
            // SAFETY: `saved_ttbr` (and any required ASID flush) are synchronized above, and
            // `saved_tcr` is the value that was in effect on entry.
            unsafe { arm_wsr64!("tcr_el1", saved_tcr) };
            isb();
        }

        // SAFETY: `unified` is no longer active on any CPU and `shared` and `restricted` are live.
        expect_ok!(unsafe { unified.destroy() });
        // SAFETY: `restricted` is no longer active on any CPU, is empty, and `unified` is gone.
        expect_ok!(unsafe { restricted.destroy() });
        // SAFETY: `shared` is no longer active on any CPU, is empty, and `unified` is gone.
        expect_ok!(unsafe { shared.destroy() });
    }

    #[doc = "hw-af-parity-and-tracking"]
    #[test]
    fn hw_af_parity_and_tracking() {
        // Flipping `MMU_PTE_ATTR_AF` must preserve `compute_parity` and `MMU_PTE_RES_PARITY` across
        // both initial parity states, and `clear_pte_af` / `swap_pte` must preserve parity.
        for base in [
            0u64,
            MMU_PTE_L3_DESCRIPTOR_PAGE | MMU_PTE_ATTR_NORMAL_MEMORY,
            MMU_PTE_L3_DESCRIPTOR_PAGE | MMU_PTE_ATTR_NORMAL_MEMORY | (page::SIZE as u64),
        ] {
            let without_af = add_parity(base & !MMU_PTE_ATTR_AF);
            let with_af = without_af | MMU_PTE_ATTR_AF;
            expect_true!(compute_parity(without_af));
            expect_true!(compute_parity(with_af));
            expect_eq!(without_af & MMU_PTE_RES_PARITY, with_af & MMU_PTE_RES_PARITY);

            let slot = Pte::new(with_af);
            clear_pte_af(&slot, Ordering::Relaxed);
            expect_eq!(load_pte(&slot, Ordering::Relaxed), without_af);

            let swapped = swap_pte(&slot, MMU_PTE_DESCRIPTOR_INVALID, Ordering::Relaxed);
            expect_eq!(swapped, without_af);
            expect_eq!(load_pte(&slot, Ordering::Relaxed), MMU_PTE_DESCRIPTOR_INVALID);
        }

        // Verify unified/constituent `num_active_cpus` and `accessed_since_last_check` tracking,
        // plus TLBI elision and bottom-up software-AF retention when hardware AF is active.
        init_unified_aspaces!(shared, restricted, unified);
        let mut destroy_shared = zr::defer(|| {
            // SAFETY: `shared` is local, inactive, empty, and `unified` is destroyed first (LIFO).
            let _ = unsafe { shared.destroy() };
        });
        let mut destroy_restricted = zr::defer(|| {
            // SAFETY: `restricted` is local, inactive, unmapped first (LIFO), and `unified` is
            // destroyed first (LIFO).
            let _ = unsafe { restricted.destroy() };
        });
        let mut destroy_unified = zr::defer(|| {
            // SAFETY: `unified` is local and inactive, and its constituents remain live (destroyed
            // later in LIFO order).
            let _ = unsafe { unified.destroy() };
        });
        {
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();
            let saved_ttbr = SysReg::<spec::TTBR0_EL1, u64>::new().read();
            let saved_tcr = SysReg::<spec::TCR_EL1, u64>::new().read();
            // SAFETY: Interrupts are disabled; temporarily disable `TTBR0_EL1` walks while testing.
            unsafe { arm_wsr64!("tcr_el1", MMU_TCR_FLAGS_KERNEL) };
            isb();
            // SAFETY: `EPD0 = 1` is synchronized above.
            unsafe { arm_wsr64!("ttbr0_el1", 0u64) };
            isb();

            // SAFETY: Interrupts are disabled and all three aspaces (including `unified`'s
            // constituents) remain live across switches and while loaded on this CPU.
            unsafe { ArmArchVmAspace::context_switch(None, Some(&unified)) };
            if hw_af_enabled() {
                expect_eq!(shared.num_active_cpus.load(Ordering::Relaxed), 1);
                expect_eq!(restricted.num_active_cpus.load(Ordering::Relaxed), 1);
                // Active constituents stay reported as accessed across repeated clearing checks.
                expect_true!(shared.accessed_since_last_check(true));
                expect_true!(shared.accessed_since_last_check(true));
                expect_true!(restricted.accessed_since_last_check(true));
                expect_true!(restricted.accessed_since_last_check(true));

                // Switching `unified -> restricted` keeps `restricted` active and drops `shared`.
                // SAFETY: Interrupts are disabled and constituents remain live while loaded.
                unsafe { ArmArchVmAspace::context_switch(Some(&unified), Some(&restricted)) };
                expect_eq!(shared.num_active_cpus.load(Ordering::Relaxed), 0);
                expect_eq!(restricted.num_active_cpus.load(Ordering::Relaxed), 1);
                expect_true!(shared.accessed_since_last_check(true));
                expect_false!(shared.accessed_since_last_check(true));
                expect_true!(restricted.accessed_since_last_check(true));
                expect_true!(restricted.accessed_since_last_check(true));

                // Switching `restricted -> None` drops `restricted`.
                // SAFETY: Interrupts are disabled and `restricted` remains live across the switch.
                unsafe { ArmArchVmAspace::context_switch(Some(&restricted), None) };
                expect_eq!(restricted.num_active_cpus.load(Ordering::Relaxed), 0);
                expect_true!(restricted.accessed_since_last_check(true));
                expect_false!(restricted.accessed_since_last_check(true));
            } else {
                // SAFETY: Interrupts are disabled and constituents remain live across the switch.
                unsafe { ArmArchVmAspace::context_switch(Some(&unified), None) };
            }

            // SAFETY: `EPD0 = 1` is synchronized above.
            unsafe { arm_wsr64!("ttbr0_el1", saved_ttbr) };
            isb();
            if !FEAT_ASID_ENABLED.load(Ordering::Relaxed) {
                arm64_tlbi_asid!(aside1, MMU_ARM64_FIRST_USER_ASID);
                dsb_ish();
                isb();
            }
            // SAFETY: Restores the caller's original `TCR_EL1`.
            unsafe { arm_wsr64!("tcr_el1", saved_tcr) };
            isb();
        }

        if hw_af_enabled() {
            // Back the test mapping with a pinned VMO page (`VmPageState::OBJECT`) so harvesting
            // satisfies `PageQueues::mark_accessed`'s `# Safety` contract.
            let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page::SIZE as u64));
            assert_ok!(vmo.commit_range_pinned(0, page::SIZE as u64, false));
            let _unpin_vmo = zr::defer(|| vmo.unpin(0, page::SIZE as u64));
            let pa = unwrap_ok!(vmo.lookup_contiguous(0, page::SIZE as u64));

            const USER_READ: ArchMmuFlags = ARCH_MMU_FLAG_PERM_USER | ARCH_MMU_FLAG_PERM_READ;
            // SAFETY: `restricted` is local and inactive; `pa` is pinned in `vmo` until after
            // unmap below.
            assert_ok!(unsafe {
                restricted.map(TEST_VIRTUAL_ADDRESS, &[pa], USER_READ, ExistingEntryAction::Error)
            });
            let _unmap_page = zr::defer(|| {
                // SAFETY: `restricted` is local and inactive; unmap any residual mapping before
                // `destroy_restricted` and `_unpin_vmo` run (LIFO).
                let _ =
                    unsafe { restricted.unmap(TEST_VIRTUAL_ADDRESS, 1, ARCH_UNMAP_OPTION_NONE) };
            });

            let slot_size = (1usize << MMU_USER_TOP_SHIFT) - RESTRICTED_ASPACE_BASE;
            let slot_pages = slot_size / page::SIZE;

            // Step 1: Clear initial `AF` and `MMU_PTE_ATTR_RES_SOFTWARE_AF` installed by `map()`
            // while retaining the mapping.
            // SAFETY: `restricted` is local, inactive, and non-unified; `pa` is a pinned VMO page.
            assert_ok!(unsafe {
                restricted.harvest_accessed(
                    RESTRICTED_ASPACE_BASE,
                    slot_pages,
                    NonTerminalAction::FreeUnaccessed,
                    TerminalAction::UpdateAgeAndHarvest,
                )
            });
            assert_ok!(restricted.query(TEST_VIRTUAL_ADDRESS).map(|_| ()));

            // Step 2: Simulate a hardware `FEAT_HAFDBS` `0 -> 1` update on ONLY the terminal PTE
            // (leaving all parent descriptors with `MMU_PTE_ATTR_RES_SOFTWARE_AF == 0`), then run
            // a `Retain` scan and verify TLBI elision + bottom-up `SW_AF` propagation.
            {
                lock!(let guard = restricted.lock_lock());
                let locked = LockedAspace::new(&restricted, &guard);
                let page_size_shift = restricted.page_size_shift.load(Ordering::Relaxed);
                let top_index_shift = restricted.top_index_shift.load(Ordering::Relaxed);
                let tt_virt = restricted.tt_virt.load(Ordering::Relaxed);

                // Walk L0 -> L1 -> L2 -> L3 for `TEST_VIRTUAL_ADDRESS`, verifying parent `SW_AF`
                // was cleared in Step 1, and set only terminal `AF`.
                let mut cur_table = tt_virt;
                let mut shift = top_index_shift;
                let index_mask = (1usize << (page_size_shift - 3)) - 1;
                while shift > page_size_shift {
                    // SAFETY: `restricted` is initialized and `cur_table` is protected by `guard`.
                    let table = unsafe { locked.page_table_slice(cur_table, page_size_shift) };
                    let idx = (TEST_VIRTUAL_ADDRESS >> shift) & index_mask;
                    let entry = load_pte(&table[idx], Ordering::Relaxed);
                    assert_eq!(entry & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
                    expect_eq!(entry & MMU_PTE_ATTR_RES_SOFTWARE_AF, 0);
                    cur_table = paddr_to_pte_ptr(entry & MMU_PTE_OUTPUT_ADDR_MASK);
                    shift -= page_size_shift - 3;
                }
                // SAFETY: `restricted` is initialized; `cur_table` is the L3 table under `guard`.
                let l3 = unsafe { locked.page_table_slice(cur_table, page_size_shift) };
                let l3_idx = (TEST_VIRTUAL_ADDRESS >> page_size_shift) & index_mask;
                let leaf = load_pte(&l3[l3_idx], Ordering::Relaxed);
                assert_true!(is_pte_valid(leaf));
                expect_eq!(leaf & MMU_PTE_ATTR_AF, 0);
                // Atomically set only `AF` (modeling `FEAT_HAFDBS` hardware update).
                l3[l3_idx].fetch_or(MMU_PTE_ATTR_AF, Ordering::Relaxed);

                stack_pin_init!(let cm = ConsistencyManager::new(&locked));
                let aspace_base_rel = restricted.base;
                let aspace_end_rel = aspace_base_rel + restricted.size;
                let mut ctx = HarvestContext {
                    entry_limit: HARVEST_ENTRIES_BETWEEN_UNLOCKS,
                    orig_start_rel: RESTRICTED_ASPACE_BASE,
                    orig_end_rel: RESTRICTED_ASPACE_BASE + slot_size,
                    aspace_base_rel,
                    aspace_end_rel,
                    non_terminal_action: NonTerminalAction::Retain,
                    terminal_action: TerminalAction::UpdateAgeAndHarvest,
                    use_hw_af: true,
                    cm,
                };
                // SAFETY: `restricted` is initialized and non-unified, mapped page is pinned in
                // `vmo` (`VmPageState::OBJECT`), and `tt_virt` is protected by `guard`.
                let (_, any_accessed) = unsafe {
                    locked.harvest_accessed_page_table(
                        &mut ctx,
                        RESTRICTED_ASPACE_BASE,
                        RESTRICTED_ASPACE_BASE,
                        slot_size,
                        top_index_shift,
                        tt_virt,
                    )
                };
                expect_true!(any_accessed);
                expect_eq!(ctx.cm.num_pending_tlbs, 0);

                // Verify bottom-up `SW_AF` propagation restored parent `SW_AF` and cleared L3 `AF`.
                let mut check_table = tt_virt;
                let mut check_shift = top_index_shift;
                while check_shift > page_size_shift {
                    // SAFETY: `restricted` is initialized; `check_table` is protected by `guard`.
                    let table = unsafe { locked.page_table_slice(check_table, page_size_shift) };
                    let idx = (TEST_VIRTUAL_ADDRESS >> check_shift) & index_mask;
                    let entry = load_pte(&table[idx], Ordering::Relaxed);
                    assert_eq!(entry & MMU_PTE_DESCRIPTOR_MASK, MMU_PTE_L012_DESCRIPTOR_TABLE);
                    expect_ne!(entry & MMU_PTE_ATTR_RES_SOFTWARE_AF, 0);
                    check_table = paddr_to_pte_ptr(entry & MMU_PTE_OUTPUT_ADDR_MASK);
                    check_shift -= page_size_shift - 3;
                }
                expect_eq!(load_pte(&l3[l3_idx], Ordering::Relaxed) & MMU_PTE_ATTR_AF, 0);
            }

            // Step 3: First `FreeUnaccessed` retains via bottom-up `SW_AF` set in Step 2.
            // SAFETY: `restricted` is local, inactive, and non-unified; `pa` is a pinned VMO page.
            assert_ok!(unsafe {
                restricted.harvest_accessed(
                    RESTRICTED_ASPACE_BASE,
                    slot_pages,
                    NonTerminalAction::FreeUnaccessed,
                    TerminalAction::UpdateAgeAndHarvest,
                )
            });
            assert_ok!(restricted.query(TEST_VIRTUAL_ADDRESS).map(|_| ()));

            // Step 4: Second `FreeUnaccessed` reclaims the unaccessed table hierarchy.
            // SAFETY: `restricted` is local, inactive, and non-unified; `pa` is a pinned VMO page.
            assert_ok!(unsafe {
                restricted.harvest_accessed(
                    RESTRICTED_ASPACE_BASE,
                    slot_pages,
                    NonTerminalAction::FreeUnaccessed,
                    TerminalAction::UpdateAgeAndHarvest,
                )
            });
            assert_true!(restricted.query(TEST_VIRTUAL_ADDRESS).is_err());
        }

        destroy_unified.cancel();
        // SAFETY: `unified` is inactive and its constituents are live.
        expect_ok!(unsafe { unified.destroy() });
        destroy_restricted.cancel();
        // SAFETY: `restricted` is inactive, empty, and `unified` is gone.
        expect_ok!(unsafe { restricted.destroy() });
        destroy_shared.cancel();
        // SAFETY: `shared` is inactive, empty, and `unified` is gone.
        expect_ok!(unsafe { shared.destroy() });
    }
}
