// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::sync::atomic::AtomicU32;

use super::{Iframe, UserEntryState};
use crate::kernel::thread::Thread;

// SAFETY: Foreign assembly symbol defined in `uspace_entry.S` with matching C ABI.
unsafe extern "C" {
    /// Enters user space by restoring `iframe` and executing `swapgs; iretq`
    /// (`x86_uspace_entry` in `uspace_entry.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that interrupts are disabled, `%gs.base` and the current CPU's TSS
    /// `rsp0` are initialized, and `iframe` points to a valid user-space [`Iframe`].
    #[cfg(sanitize = "safestack")]
    pub fn x86_uspace_entry(iframe: *const Iframe, unsafe_sp: usize) -> !;

    /// Enters user space by restoring `iframe` and executing `swapgs; iretq`
    /// (`x86_uspace_entry` in `uspace_entry.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that interrupts are disabled, `%gs.base` and the current CPU's TSS
    /// `rsp0` are initialized, and `iframe` points to a valid user-space [`Iframe`].
    #[cfg(not(sanitize = "safestack"))]
    pub fn x86_uspace_entry(iframe: *const Iframe) -> !;
}

/// FFI entry point for [`super::arch::prepare_uspace`].
///
/// # Safety
///
/// The caller must ensure that `out` points to valid, writable memory for an [`Iframe`] and this
/// function is called at CPL 0 on the thread about to enter user space, and `state.tp` is a
/// canonical virtual address.
// SAFETY: The symbol name is unique and matches the C FFI declaration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_prepare_uspace(state: &UserEntryState, out: *mut Iframe) {
    // SAFETY: Caller guarantees `out` is a valid pointer, CPL 0 context holds, and
    // `state.tp` is canonical.
    unsafe { super::arch::prepare_uspace(state, out) };
}

/// FFI entry point for [`super::arch::enter_uspace`].
///
/// # Safety
///
/// The caller must ensure that interrupts are disabled, `%gs.base` and the current CPU's TSS
/// `rsp0` are initialized for the current thread, and `iframe` points to a valid user-space
/// [`Iframe`] with a canonical user `ip`, `cs == USER_CODE_64_SELECTOR`,
/// `user_ss == USER_DATA_SELECTOR`,
/// `flags & X86_FLAGS_IOPL_MASK == 0`, and `flags & X86_FLAGS_IF != 0`.
/// Under `#[cfg(sanitize = "safestack")]`, the caller must also ensure that `%gs.base`'s
/// `current_thread` slot points to a valid running `Thread` with an initialized `KernelStack`.
// SAFETY: The symbol name is unique and matches the C FFI declaration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_enter_uspace(iframe: *const Iframe) -> ! {
    // SAFETY: Caller guarantees `iframe` is valid and user-entry preconditions hold.
    unsafe { super::arch::enter_uspace(iframe) }
}

/// FFI entry point for [`super::arch::secondary_entry`], called from `start16.S`.
///
/// # Safety
///
/// The caller must ensure that this function is called at CPL 0 in 64-bit mode with interrupts
/// disabled (`ints_disabled()`) and `CR3[11:0] == 0` on a newly started Application Processor
/// after CPU 0 has finalized feature and MTRR/PAT state (`feature::early_init_percpu`,
/// `mmu::early_init` / `mmu_mem_type_init`, and `feature::cpu_feature_init`), with no concurrent
/// hot-unplug of this CPU or mutation of that shared state, `aps_still_booting` pointing to a
/// valid `AtomicU32` bitmask, and `thread` pointing to this AP's live (not freed) bootstrap
/// `Thread`. (APs may bring up concurrently: `mmu::percpu_init` only writes this CPU's
/// CR0/CR4/EFER and reads CPU-0-finalized feature state, and `pat_sync(cpu_mask)` takes the
/// self-only path.)
// SAFETY: The symbol name is unique and matches the C FFI declaration.
#[unsafe(no_mangle)]
#[sanitize(safestack = "off")]
pub unsafe extern "C" fn x86_secondary_entry(
    aps_still_booting: *const AtomicU32,
    thread: *mut Thread,
) -> ! {
    // SAFETY: Caller guarantees CPL 0 in 64-bit mode with interrupts disabled (`ints_disabled()`),
    // `CR3[11:0] == 0`, finalized boot CPU feature and MTRR/PAT state (`mmu::early_init`), no
    // concurrent hot-unplug of this CPU or mutation of that shared state, and valid
    // `aps_still_booting`/`thread` pointers (concurrent AP bringup is safe because
    // `mmu::percpu_init` only writes this CPU's CR0/CR4/EFER and `pat_sync(cpu_mask)` takes the
    // self-only path).
    unsafe { super::arch::secondary_entry(aps_still_booting, thread) }
}
