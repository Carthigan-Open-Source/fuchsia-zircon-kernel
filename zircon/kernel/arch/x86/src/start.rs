// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2015 Intel Corporation
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Early x86-64 kernel entry point (`PhysbootHandoff` / `_start`).

// TODO(https://fxbug.dev/379891035): The only thing that happens now in this
// routine, apart from jumping to `lk_main()`, is kASan setup. That should
// happen holistically during address space setup in physboot, at which point
// this file can be deleted and the kernel entrypoint can be made to be
// `lk_main()`.

#[cfg(sanitize = "address")]
use core::mem::{align_of, offset_of, size_of};

#[cfg(sanitize = "address")]
use phys_handoff::BootConstants;
use phys_handoff::Handoff;

use super::KERNEL_ASPACE_SIZE;
#[cfg(sanitize = "address")]
use super::feature::BootStatic;
#[cfg(sanitize = "address")]
use super::mmu::{
    KASAN_SHADOW_PD, KASAN_SHADOW_PT, KASAN_ZERO_PAGE, NO_OF_PT_ENTRIES, PDP_SHIFT,
    UPPER_512GIB_PAGE_TABLE_PHYS, X86_KERNEL_KASAN_INITIAL_PD_FLAGS,
    X86_KERNEL_KASAN_INITIAL_PT_FLAGS, X86_PT_BASE_ADDRESS_MASK,
};
#[cfg(sanitize = "address")]
use super::registers::X86_CR3_BASE_MASK;
#[cfg(sanitize = "address")]
use crate::instrumentation::asan::{KASAN_SHADOW_OFFSET, X86_KERNEL_KASAN_PDP_ENTRIES};

// We assume `KERNEL_ASPACE_SIZE` <= 512 GiB.
zr::static_assert!(KERNEL_ASPACE_SIZE <= 0x0000_0080_0000_0000);

#[cfg(sanitize = "address")]
const LAST_PT_ENTRY_BYTE_OFFSET: usize = (NO_OF_PT_ENTRIES - 1) * size_of::<u64>();

#[cfg(sanitize = "address")]
const PDP_HIGH_SHADOW_OFFSET: usize = (KASAN_SHADOW_OFFSET >> PDP_SHIFT) & (NO_OF_PT_ENTRIES - 1);

#[cfg(sanitize = "address")]
const PDP_HIGH_SHADOW_BYTE_OFFSET: usize = PDP_HIGH_SHADOW_OFFSET * size_of::<u64>();

#[cfg(sanitize = "address")]
zr::static_assert!(PDP_SHIFT == 30);
#[cfg(sanitize = "address")]
zr::static_assert!(NO_OF_PT_ENTRIES == 512);
#[cfg(sanitize = "address")]
zr::static_assert!(KASAN_SHADOW_OFFSET >= 0xffff_ff80_0000_0000);
#[cfg(sanitize = "address")]
zr::static_assert!(KASAN_SHADOW_OFFSET & ((1usize << PDP_SHIFT) - 1) == 0);
#[cfg(sanitize = "address")]
zr::static_assert!(PDP_HIGH_SHADOW_OFFSET + X86_KERNEL_KASAN_PDP_ENTRIES <= NO_OF_PT_ENTRIES);
#[cfg(sanitize = "address")]
zr::static_assert!(size_of::<BootStatic<usize>>() == size_of::<u64>());
#[cfg(sanitize = "address")]
zr::static_assert!(align_of::<BootStatic<usize>>() == align_of::<u64>());
#[cfg(sanitize = "address")]
zr::static_assert!(size_of::<usize>() == size_of::<u64>());
#[cfg(sanitize = "address")]
const _: fn(&BootConstants) -> usize = |c| c.kernel_physical_load_address;

/// x86-64 kernel entry point invoked by physboot (`PhysbootHandoff` / `_start`).
///
/// Under KASAN (`#[cfg(sanitize = "address")]`), this maps the initial read-only zeroed KASAN
/// shadow region into the live kernel address space before tail-jumping to
/// [`crate::top::main::lk_main`].
///
/// # Safety
///
/// Must only be entered once by physboot on CPU 0 at kernel handoff (via
/// `ZirconAbiSpec::entry`), never returning, with the following architectural state:
///
/// - Interrupts disabled, `DF == 0`, and `%rbp == 0`.
/// - `%rsp` aligned to `%rsp % 16 == 8` (matching a `call` entry with a zero return address at
///   `[%rsp]`) and backed by valid, writable boot machine stack memory below `%rsp`.
/// - `%gs.base` pointing to physboot's temporary per-CPU ABI region.
/// - `%rdi` (`_handoff`) pointing to an initialized `Handoff` satisfying
///   [`crate::top::main::lk_main`]'s `# Safety` contract.
/// - Under KASAN (`#[cfg(sanitize = "address")]`):
///   - `CR3` holds an identity-mapped root page table (physical address within
///     `X86_CR3_BASE_MASK`) whose last entry (`PML4[511]`, covering `[-512 GiB, 0)`) is present and
///     points to an identity-mapped, writable PDP table (physical address within
///     `X86_PT_BASE_ADDRESS_MASK`) whose `X86_KERNEL_KASAN_PDP_ENTRIES` entries starting at
///     `PDP_HIGH_SHADOW_OFFSET` are unused/unmapped.
///   - The kernel image `[__executable_start, _end)` (including writable `.bss` holding
///     `KASAN_ZERO_PAGE`, `KASAN_SHADOW_PT`, `KASAN_SHADOW_PD`, and
///     `UPPER_512GIB_PAGE_TABLE_PHYS`) is mapped physically contiguously starting at page-aligned
///     `kBootConstants.kernel_physical_load_address`, which physboot has already initialized.
// SAFETY:
// - `#[unsafe(export_name = "PhysbootHandoff")]`: `PhysbootHandoff` is the globally unique x86-64
//   kernel entrypoint matching `ZirconAbiSpec::entry`, and `_start` is unique across the kernel.
// - `#[unsafe(naked)]` / `naked_asm!`: preserves `_handoff` in `%rdi`, preserves physboot's
//   `%rsp % 16 == 8` System V stack alignment and `%rbp == 0` into `lk_main` via tail
//   `jmp {lk_main}`, and clobbering callee-saved `%rbx`/`%r14` under KASAN is unobservable because
//   `lk_main` diverges (`-> !`). Under KASAN, all PML4/PDP accesses are valid and in-bounds by
//   `# Safety` and the `KASAN_SHADOW_OFFSET` / `PDP_HIGH_SHADOW_OFFSET` static assertions; writes
//   to `UPPER_512GIB_PAGE_TABLE_PHYS` and `KASAN_SHADOW_{PT,PD}` are aligned, in-bounds, and
//   race-free by `# Safety` (single-threaded CPU 0, `DF == 0`) and the static layout assertions;
//   the `qword ptr` load from `BOOT_CONSTANTS` and contiguous `.bss` physical translation follow
//   from `# Safety`, `offset_of!`, and the field type/width assertions; and `lk_main`'s `# Safety`
//   contract is discharged by this function's `# Safety` preconditions.
#[unsafe(naked)]
#[unsafe(export_name = "PhysbootHandoff")]
pub(crate) unsafe extern "C" fn physboot_handoff(_handoff: *mut Handoff) {
    #[cfg(sanitize = "address")]
    core::arch::naked_asm!(
        ".cfi_startproc",
        ".globl _start",
        ".hidden _start",
        "_start = PhysbootHandoff",

        // Save off the handoff pointer in a register that won't get clobbered.
        "mov r14, rdi",

        // We modify the currently live address space below.
        "movabs rax, {cr3_base_mask}",
        "mov rcx, cr3",
        "and rcx, rax",  // `rcx` now holds the root page table address.

        // Pick out the table pointed to by the last entry, covering [-512 GiB, 0);
        // save it for reference later both outside of this and below to link in
        // the following table.
        "add rcx, {last_pt_entry_byte_offset}",
        "mov rcx, qword ptr [rcx]",
        "movabs rax, {pt_base_address_mask}",
        "and rcx, rax",
        "mov qword ptr [rip + {upper_512gib_page_table_phys}], rcx",

        // After these instructions, virtual addresses may be translated to physical
        // ones by subtracting `rbx`.
        "lea rbx, [rip + {executable_start}]",
        "sub rbx, qword ptr [rip + {boot_constants} + {offsetof_loadaddr}]",

        // kASAN tracks memory validity with a 'shadow map' starting at a fixed offset. The shadow
        // map tracks the validity of accesses within an eight-byte region with one byte - zero
        // means that all bytes are valid, non-zero tracks either fine-grained validity or various
        // invalid states.
        //
        // At boot, start with a shadow map of all zeros, allowing every access. Efficiently
        // encode the zeroed shadow map by using a single page of zeros and pointing all kASAN page
        // tables at it.
        //
        // The shadow map covers 512 GiB of kernel address space which is the current virtual
        // address space of the kernel. This requires 64 GiB of kernel virtual address space, which
        // requires 64 PDP entries.
        // TODO(https://fxbug.dev/42104852): Unmap the shadow's shadow, the region of shadow memory
        // covering the shadow map. This should never be accessed.
        // Make the kasan Page Tables point to the zero page.
        "mov ecx, {no_of_pt_entries}",
        "lea rdi, [rip + {kasan_shadow_pt}]",
        "lea rax, [rip + {kasan_zero_page}]",
        "sub rax, rbx",  // Translate to physical address.
        "or rax, {initial_pt_flags}",
        "rep stosq",

        // Make the Page Directory point to the Page Table.
        "mov ecx, {no_of_pt_entries}",
        "lea rdi, [rip + {kasan_shadow_pd}]",
        "lea rax, [rip + {kasan_shadow_pt}]",
        "sub rax, rbx",  // Translate to physical address.
        "or rax, {initial_pd_flags}",
        "rep stosq",

        // Put the page directory entry into the upper 512 GiB table. It's 64 entries starting from
        // the index corresponding to the `KASAN_SHADOW_OFFSET` virtual address.
        // 64 PDP entries span 64 GiB of shadow map, covering 512 GiB of kernel address space.
        "mov rdi, qword ptr [rip + {upper_512gib_page_table_phys}]",
        "add rdi, {pdp_high_shadow_byte_offset}",
        "mov ecx, {kasan_pdp_entries}",
        "lea rax, [rip + {kasan_shadow_pd}]",
        "sub rax, rbx",  // Translate to physical address.
        "or rax, {initial_pd_flags}",
        "rep stosq",

        // Tail-jump to `lk_main`, preserving physboot's `%rsp % 16 == 8` alignment and zero return
        // address.
        "mov rdi, r14",
        "jmp {lk_main}",
        ".cfi_endproc",

        cr3_base_mask = const X86_CR3_BASE_MASK,
        last_pt_entry_byte_offset = const LAST_PT_ENTRY_BYTE_OFFSET,
        pt_base_address_mask = const X86_PT_BASE_ADDRESS_MASK,
        upper_512gib_page_table_phys = sym UPPER_512GIB_PAGE_TABLE_PHYS,
        executable_start = sym crate::top::handoff::__executable_start,
        boot_constants = sym crate::top::handoff::BOOT_CONSTANTS,
        offsetof_loadaddr = const offset_of!(BootConstants, kernel_physical_load_address),
        no_of_pt_entries = const NO_OF_PT_ENTRIES,
        kasan_shadow_pt = sym KASAN_SHADOW_PT,
        kasan_zero_page = sym KASAN_ZERO_PAGE,
        initial_pt_flags = const X86_KERNEL_KASAN_INITIAL_PT_FLAGS,
        kasan_shadow_pd = sym KASAN_SHADOW_PD,
        initial_pd_flags = const X86_KERNEL_KASAN_INITIAL_PD_FLAGS,
        pdp_high_shadow_byte_offset = const PDP_HIGH_SHADOW_BYTE_OFFSET,
        kasan_pdp_entries = const X86_KERNEL_KASAN_PDP_ENTRIES,
        lk_main = sym crate::top::main::lk_main,
    );

    #[cfg(not(sanitize = "address"))]
    core::arch::naked_asm!(
        ".cfi_startproc",
        ".globl _start",
        ".hidden _start",
        "_start = PhysbootHandoff",

        // Tail-jump to `lk_main`, preserving physboot's `%rsp % 16 == 8` alignment and zero return
        // address.
        "jmp {lk_main}",
        ".cfi_endproc",

        lk_main = sym crate::top::main::lk_main,
    );
}
