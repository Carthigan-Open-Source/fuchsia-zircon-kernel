// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use zx_status::Status;
use zx_types::{ZX_OK, zx_status_t};

use super::mmu;

// TODO(https://fxbug.dev/565800638): Remove these FFI shims once X86PageTableMmu,
// X86PageTableEpt, and X86ArchVmAspace are ported to Rust.

/// Checks if the physical address is valid and page-aligned.
// SAFETY: `x86_mmu_check_paddr` is a unique linker symbol matching the `extern "C"` declaration
// in `<arch/x86/mmu.h>`.
#[unsafe(no_mangle)]
extern "C" fn x86_mmu_check_paddr(paddr: usize) -> bool {
    mmu::x86_mmu_check_paddr(paddr)
}

/// Checks if the virtual address is page-aligned and canonical.
// SAFETY: `rust_x86_mmu_check_vaddr` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_mmu_check_vaddr(vaddr: usize) -> bool {
    mmu::x86_mmu_check_vaddr(vaddr)
}

/// Returns whether the system supports 1 GiB huge pages.
// SAFETY: `rust_x86_mmu_supports_huge_pages` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_mmu_supports_huge_pages() -> bool {
    mmu::supports_huge_pages()
}

/// Returns the number of page table pages handed off from physboot.
// SAFETY: `rust_x86_num_handoff_mmu_pages` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_num_handoff_mmu_pages() -> u64 {
    mmu::num_handoff_mmu_pages()
}

/// Allocates a free PCID from the global PCID allocator and writes it to `out_pcid` on success.
// SAFETY: `rust_x86_pcid_try_alloc` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_pcid_try_alloc(out_pcid: &mut u16) -> zx_status_t {
    match mmu::pcid_try_alloc() {
        Ok(pcid) => {
            *out_pcid = pcid;
            ZX_OK
        }
        Err(status) => status.into_raw(),
    }
}

/// Releases `pcid` back to the global PCID allocator.
// SAFETY: `rust_x86_pcid_free` is a unique linker symbol matching its `extern "C"` declaration.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_pcid_free(pcid: u16) -> zx_status_t {
    Status::result_into_raw(mmu::pcid_free(pcid))
}

/// Invalidates any TLB entry for virtual address `addr` on the current CPU.
///
/// # Safety
///
/// The caller must ensure that the current privilege level is CPL 0.
// SAFETY: `rust_x86_invlpg` is a unique linker symbol matching its `extern "C"` declaration.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_invlpg(addr: usize) {
    // SAFETY: Caller guarantees CPL 0.
    unsafe { mmu::invlpg(addr) };
}

/// Invalidates non-global TLB entries for `(addr, pcid)` on the current CPU using `INVPCID`.
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `INVPCID` is supported, `addr` is canonical,
/// `pcid < 4096`, and `CR4.PCIDE == 1` if `pcid != 0`.
// SAFETY: `rust_x86_invpcid_va_pcid` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_invpcid_va_pcid(addr: usize, pcid: u16) {
    // SAFETY: Caller guarantees CPL 0, `INVPCID` support, canonical `addr`, `pcid < 4096`, and
    // `CR4.PCIDE == 1` when `pcid != 0`.
    unsafe { mmu::invpcid_va_pcid(addr, pcid) };
}

/// Invalidates all TLB entries for `pcid`, excluding global entries.
///
/// # Safety
///
/// The caller must ensure that CPL is 0, interrupts are disabled (`ints_disabled()`, so the
/// `CR3` read-rewrite sequence cannot be preempted or race with an address-space switch), and
/// `feature::early_init_percpu` has completed. If `pcid != MMU_X86_UNUSED_PCID` and `INVPCID` is
/// supported, `pcid < 4096` and `CR4.PCIDE == 1` must hold.
// SAFETY: `rust_x86_tlb_nonglobal_invalidate` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_tlb_nonglobal_invalidate(pcid: u16) {
    // SAFETY: Caller upholds `mmu::tlb_nonglobal_invalidate` preconditions (including CPL 0 and
    // interrupts disabled).
    unsafe { mmu::tlb_nonglobal_invalidate(pcid) };
}

/// Invalidates all TLB entries for all contexts, including global entries.
///
/// # Safety
///
/// The caller must ensure that CPL is 0, interrupts are disabled (`ints_disabled()`, so the
/// `CR4.PGE` toggle cannot be preempted or observe concurrent `CR4` updates),
/// `feature::early_init_percpu` has completed, and if `INVPCID` is not supported, `CR4.PGE` is
/// currently enabled.
// SAFETY: `rust_x86_tlb_global_invalidate` is a unique linker symbol matching its `extern "C"`
// declaration.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_x86_tlb_global_invalidate() {
    // SAFETY: Caller upholds `mmu::tlb_global_invalidate` preconditions (including CPL 0 and
    // interrupts disabled).
    unsafe { mmu::tlb_global_invalidate() };
}
