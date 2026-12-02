// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Zero-logic C FFI shims forwarding `<arch/aspace.h>` to `super::mmu`.

use core::mem::MaybeUninit;

use zx_status::Status;

use super::mmu::{X86ArchVmAspace, X86VmICacheConsistencyManager};
use crate::kernel::types::{PAddr, VAddr};
use crate::vm::arch_vm_aspace::{
    ArchAspaceFlags, ArchMmuFlags, ArchUnmapOptions, ExistingEntryAction, NonTerminalAction,
    PageAllocFn, TerminalAction,
};

/// Initializes an [`X86ArchVmAspace`] in place.
///
/// # Safety
///
/// - `ptr` must be non-null, aligned to `align_of::<X86ArchVmAspace>()`, valid for writes of
///   `size_of::<X86ArchVmAspace>()` bytes, and remain pinned in place without moving until
///   `rust_x86_aspace_destruct` is called on it.
/// - `(VAddr(base), size, mmu_flags)` must satisfy [`X86ArchVmAspace::init_in_place`]'s
///   address-range preconditions: either `size > 0`, `base.checked_add(size - 1)` does not
///   overflow `usize`, and `[base, base + size)` lies within the guest physical range
///   `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces (`ARCH_ASPACE_FLAG_GUEST` without
///   `ARCH_ASPACE_FLAG_KERNEL`) or within the non-aliased canonical host virtual range for MMU
///   aspaces, or `(VAddr(base), size) == (VAddr(0), 0)` with `mmu_flags == 0` when the aspace will
///   only be initialized via [`X86ArchVmAspace::init_unified`] (`rust_x86_aspace_init_unified`).
/// - `paf` must satisfy [`X86ArchVmAspace::init_in_place`]'s PMM page-allocation preconditions
///   (returning freshly allocated, exclusively owned, non-loaned, unlinked, physmap-mapped PMM
///   `VmPage`s in `VmPageState::ALLOC` state).
// SAFETY: `rust_x86_aspace_construct` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_construct(
    ptr: *mut X86ArchVmAspace,
    base: usize,
    size: usize,
    mmu_flags: ArchAspaceFlags,
    paf: Option<PageAllocFn>,
) {
    // SAFETY: Caller guarantees `ptr` is valid, aligned, pinned storage for `X86ArchVmAspace`, and
    // upholds `X86ArchVmAspace::init_in_place`'s `(base, size, mmu_flags)` and `paf` contracts.
    unsafe { X86ArchVmAspace::init_in_place(ptr, VAddr(base), size, mmu_flags, paf) };
}

/// Drops an [`X86ArchVmAspace`] in place.
///
/// # Safety
///
/// `ptr` must point to a live pinned `X86ArchVmAspace` previously initialized via
/// `rust_x86_aspace_construct` and not yet dropped, with exclusive access for drop.
// SAFETY: `rust_x86_aspace_destruct` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_destruct(ptr: *mut X86ArchVmAspace) {
    // SAFETY: Caller guarantees `ptr` is initialized, exclusively owned, and dropped at most once.
    unsafe { core::ptr::drop_in_place(ptr) };
}

/// Initializes a standalone [`X86ArchVmAspace`].
///
/// # Safety
///
/// `aspace` must satisfy [`X86ArchVmAspace::init`]'s non-empty range, lifecycle, early MMU
/// initialization, and (for kernel aspaces) physboot handoff preconditions.
// SAFETY: `rust_x86_aspace_init` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_init(aspace: &X86ArchVmAspace) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::init` preconditions on `aspace`.
    unsafe { aspace.init() }
}

/// Initializes a restricted user [`X86ArchVmAspace`].
///
/// # Safety
///
/// `aspace` must satisfy [`X86ArchVmAspace::init_restricted`]'s preconditions.
// SAFETY: `rust_x86_aspace_init_restricted` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_init_restricted(
    aspace: &X86ArchVmAspace,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::init_restricted` preconditions on `aspace`.
    unsafe { aspace.init_restricted() }
}

/// Initializes a shared user [`X86ArchVmAspace`].
///
/// # Safety
///
/// `aspace` must satisfy [`X86ArchVmAspace::init_shared`]'s preconditions.
// SAFETY: `rust_x86_aspace_init_shared` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_init_shared(aspace: &X86ArchVmAspace) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::init_shared` preconditions on `aspace`.
    unsafe { aspace.init_shared() }
}

/// Initializes a unified user [`X86ArchVmAspace`] backed by `shared` and `restricted`.
///
/// # Safety
///
/// `aspace`, `shared`, and `restricted` must satisfy [`X86ArchVmAspace::init_unified`]'s role,
/// non-overlapping PML4 range (`restricted_end < shared_start`), unattached-restricted, and
/// lifetime preconditions until `aspace.destroy()` completes.
// SAFETY: `rust_x86_aspace_init_unified` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_init_unified(
    aspace: &X86ArchVmAspace,
    shared: &X86ArchVmAspace,
    restricted: &X86ArchVmAspace,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::init_unified` preconditions on all three aspaces.
    unsafe { aspace.init_unified(shared, restricted) }
}

/// Destroys the page tables and PCID owned by `aspace`.
///
/// # Safety
///
/// `aspace` must satisfy [`X86ArchVmAspace::destroy`]'s exclusive teardown and unified lifecycle
/// preconditions.
// SAFETY: `rust_x86_aspace_destroy` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_destroy(aspace: &X86ArchVmAspace) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::destroy` preconditions on `aspace`.
    unsafe { aspace.destroy() }
}

/// Maps `count` physical pages from `phys` at `vaddr`.
///
/// # Safety
///
/// - When `count > 0`, `phys` must be non-null, aligned to `align_of::<PAddr>()`, point to `count`
///   initialized `PAddr` values within a single allocated object of size `<= isize::MAX as usize`,
///   and not be mutated concurrently for the duration of this call.
/// - Caller must uphold [`X86ArchVmAspace::map`] preconditions (initialized, non-unified `aspace`,
///   valid physical addresses, non-overflowing `count * page::SIZE`, and full
///   `[vaddr, vaddr + count * page::SIZE)` within owned policy-valid aspace bounds: canonical for
///   host MMU aspaces, or unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
// SAFETY: `rust_x86_aspace_map` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_map(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    phys: *const PAddr,
    count: usize,
    mmu_flags: ArchMmuFlags,
    existing_action: ExistingEntryAction,
) -> Result<(), Status> {
    // SAFETY: Caller guarantees that when `count > 0`, `phys` is non-null, aligned to
    // `align_of::<PAddr>()`, points to `count` initialized `PAddr` values within a single
    // allocation of size `<= isize::MAX as usize`, and is not mutated concurrently for this call.
    let phys_slice = unsafe { zr::slice_from_raw_parts(phys, count) };
    // SAFETY: Caller upholds `X86ArchVmAspace::map` preconditions.
    unsafe { aspace.map(VAddr(vaddr), phys_slice, mmu_flags, existing_action) }
}

/// Maps `count` physically contiguous pages starting at `paddr` to `vaddr`.
///
/// # Safety
///
/// Caller must uphold [`X86ArchVmAspace::map_contiguous`] preconditions (initialized, non-unified
/// `aspace`, valid contiguous physical range, non-overflowing `count * page::SIZE`, and full
/// `[vaddr, vaddr + count * page::SIZE)` within owned policy-valid aspace bounds: canonical for
/// host MMU aspaces, or unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
// SAFETY: `rust_x86_aspace_map_contiguous` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_map_contiguous(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    paddr: usize,
    count: usize,
    mmu_flags: ArchMmuFlags,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::map_contiguous` preconditions.
    unsafe { aspace.map_contiguous(VAddr(vaddr), PAddr(paddr), count, mmu_flags) }
}

/// Unmaps `count` pages starting at `vaddr`.
///
/// # Safety
///
/// Caller must uphold [`X86ArchVmAspace::unmap`] preconditions (initialized, non-unified `aspace`,
/// non-overflowing `count * page::SIZE`, full `[vaddr, vaddr + count * page::SIZE)` within owned
/// policy-valid aspace bounds (canonical for host MMU aspaces, or unsigned
/// `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces), and VMO ownership in
/// `VmPageState::OBJECT` of any mapped RAM `VmPage` when `ARCH_UNMAP_OPTION_HARVEST` is set in
/// `enlarge`).
// SAFETY: `rust_x86_aspace_unmap` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_unmap(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    count: usize,
    enlarge: ArchUnmapOptions,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::unmap` preconditions.
    unsafe { aspace.unmap(VAddr(vaddr), count, enlarge) }
}

/// Updates permissions on `count` pages starting at `vaddr`.
///
/// # Safety
///
/// Caller must uphold [`X86ArchVmAspace::protect`] preconditions (initialized, non-unified
/// `aspace`, valid `mmu_flags` for present mappings, non-overflowing `count * page::SIZE`, and
/// full `[vaddr, vaddr + count * page::SIZE)` within owned policy-valid aspace bounds: canonical
/// for host MMU aspaces, or unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces).
// SAFETY: `rust_x86_aspace_protect` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_protect(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    count: usize,
    mmu_flags: ArchMmuFlags,
    enlarge: ArchUnmapOptions,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::protect` preconditions.
    unsafe { aspace.protect(VAddr(vaddr), count, mmu_flags, enlarge) }
}

/// Queries the physical address and MMU flags mapped at `vaddr`.
///
/// # Safety
///
/// If non-null, `paddr` and `mmu_flags` must be properly aligned (`align_of::<PAddr>()` and
/// `align_of::<ArchMmuFlags>()`), valid for writes, and must not alias `*aspace` or each other.
// SAFETY: `rust_x86_aspace_query` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_query(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    paddr: *mut PAddr,
    mmu_flags: *mut ArchMmuFlags,
) -> Result<(), Status> {
    // SAFETY: Caller guarantees non-null `paddr` is aligned, valid for writes, and non-aliasing;
    // `MaybeUninit<PAddr>` allows pointing to an uninitialized caller out-parameter slot.
    let out_paddr = unsafe { paddr.cast::<MaybeUninit<PAddr>>().as_mut() };
    // SAFETY: Caller guarantees non-null `mmu_flags` is aligned, valid for writes, and
    // non-aliasing; `MaybeUninit<ArchMmuFlags>` allows pointing to an uninitialized caller
    // out-parameter slot.
    let out_flags = unsafe { mmu_flags.cast::<MaybeUninit<ArchMmuFlags>>().as_mut() };
    aspace.query(VAddr(vaddr), out_paddr, out_flags)
}

/// Picks a virtual address spot within `base..end`.
// SAFETY: `rust_x86_aspace_pick_spot` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_aspace_pick_spot(
    aspace: &X86ArchVmAspace,
    base: usize,
    end: usize,
    align: usize,
    size: usize,
    mmu_flags: ArchMmuFlags,
) -> usize {
    aspace.pick_spot(VAddr(base), VAddr(end), align, size, mmu_flags).0
}

/// Harvests accessed bits across `[vaddr, vaddr + count * page::SIZE)`.
///
/// # Safety
///
/// Caller must uphold [`X86ArchVmAspace::harvest_accessed`] preconditions (initialized,
/// non-unified `aspace`, non-overflowing `count * page::SIZE`, full
/// `[vaddr, vaddr + count * page::SIZE)` within owned policy-valid aspace bounds (canonical for
/// host MMU aspaces, or unsigned `[0, 1 << MMU_GUEST_SIZE_SHIFT)` for guest EPT/NPT aspaces),
/// and VMO ownership in `VmPageState::OBJECT` of any 4-KiB (`PtL`) leaf RAM `VmPage` in that
/// range).
// SAFETY: `rust_x86_aspace_harvest_accessed` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_harvest_accessed(
    aspace: &X86ArchVmAspace,
    vaddr: usize,
    count: usize,
    non_terminal_action: NonTerminalAction,
    terminal_action: TerminalAction,
) -> Result<(), Status> {
    // SAFETY: Caller upholds `X86ArchVmAspace::harvest_accessed` preconditions.
    unsafe { aspace.harvest_accessed(VAddr(vaddr), count, non_terminal_action, terminal_action) }
}

/// Returns whether the address space has been accessed since the last check.
// SAFETY: `rust_x86_aspace_accessed_since_last_check` is a unique linker symbol matching
// `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_aspace_accessed_since_last_check(
    aspace: &X86ArchVmAspace,
    clear: bool,
) -> bool {
    aspace.accessed_since_last_check(clear)
}

/// Returns the root physical translation table address of `aspace`, or 0 if uninitialized.
// SAFETY: `rust_x86_aspace_arch_table_phys` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_aspace_arch_table_phys(aspace: &X86ArchVmAspace) -> usize {
    aspace.arch_table_phys().0
}

/// Switches the active user address space hardware context on the current CPU.
///
/// # Safety
///
/// `from` and `to` must satisfy [`X86ArchVmAspace::context_switch`]'s preconditions on the current
/// CPU (including `early_init()` having completed when `to` is `None`).
// SAFETY: `rust_x86_aspace_context_switch` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_aspace_context_switch(
    from: Option<&X86ArchVmAspace>,
    to: Option<&X86ArchVmAspace>,
) {
    // SAFETY: Caller upholds `X86ArchVmAspace::context_switch` preconditions on the current CPU.
    unsafe { X86ArchVmAspace::context_switch(from, to) };
}

/// Marks that instruction serialization is required when `rust_x86_icache_finish` runs.
// SAFETY: `rust_x86_icache_sync_addr` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_icache_sync_addr(
    state: &mut X86VmICacheConsistencyManager,
    start: usize,
    len: usize,
) {
    state.sync_addr(start, len);
}

/// Executes instruction serialization on `state` if any ranges were queued.
// SAFETY: `rust_x86_icache_finish` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_icache_finish(state: &mut X86VmICacheConsistencyManager) {
    state.finish();
}
