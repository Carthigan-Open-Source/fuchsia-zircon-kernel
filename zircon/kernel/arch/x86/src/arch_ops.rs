// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! x86 overrides of the fast arch routines (`<arch/arch_ops.h>`), and the x86 specific routines
//! to disable and reenable local interrupts on the current cpu (`<arch/arch_interrupt.h>`).

use core::sync::atomic::{Ordering, compiler_fence};

use super::registers::X86_FLAGS_IF;
use super::x86::{x86_cli, x86_restore_flags, x86_save_flags};

/// Enables interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_enable_ints() {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: Kernel code runs at CPL 0, where `sti` sets `RFLAGS.IF`. It leaves the status flags
    // and the stack alone. The block is not `nomem`, so, like the C++ `__asm__ volatile`, the
    // compiler treats it as touching memory and does not move memory accesses across it.
    unsafe {
        core::arch::asm!("sti", options(nostack, preserves_flags));
    }
}

/// Disables interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_disable_ints() {
    // SAFETY: Kernel code runs at CPL 0.
    unsafe { x86_cli() };
    compiler_fence(Ordering::SeqCst);
}

/// Returns true if interrupts are disabled on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_ints_disabled() -> bool {
    (x86_save_flags() & X86_FLAGS_IF) == 0
}

/// Returns the architectural CPU feature flags, which x86 does not report.
#[inline(always)]
pub fn arch_cpu_features() -> u32 {
    0 // Use cpuid instead.
}

/// Returns the architectural SVE CPU feature flags, which are 0 on x86.
#[inline(always)]
pub const fn arch_cpu_sve_features() -> u32 {
    0
}

/// Returns the architecture-specific VM feature flags (`ZX_VM_FEATURE_*`).
#[inline(always)]
pub const fn arch_vm_features() -> u32 {
    0
}

/// Saves the current `RFLAGS` (in particular, whether interrupts are enabled) and disables
/// interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[must_use]
#[inline(always)]
pub fn arch_interrupt_save() -> u64 {
    let state = x86_save_flags();
    if (state & X86_FLAGS_IF) != 0 {
        // SAFETY: Kernel code runs at CPL 0.
        unsafe { x86_cli() };
    }

    // Prevent the compiler from moving code into or out of the "interrupts
    // disabled" region.
    compiler_fence(Ordering::SeqCst);

    state
}

/// Restores the interrupt state on the current CPU to `old_state`, which [`arch_interrupt_save`]
/// returned.
///
/// Saves and restores are meant to nest, so that this only re-enables interrupts that were
/// enabled before the outermost save still in effect. That is a correctness requirement, as for
/// [`arch_enable_ints`], not a memory-safety one.
///
/// # Safety
///
/// `old_state` must be 0 or an `RFLAGS` value that [`arch_interrupt_save`] read in kernel code.
/// Such a value was read at CPL 0 with `DF`, `TF`, `NT` and `AC` clear and `IOPL` 0: kernel code
/// runs with them so, exception entry clears `AC`, and only user-copy assembly sets it.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn arch_interrupt_restore(old_state: u64) {
    // Prevent the compiler from moving code into or out of the "interrupts
    // disabled" region.
    compiler_fence(Ordering::SeqCst);

    if (old_state & X86_FLAGS_IF) != 0 {
        // SAFETY: Kernel code runs at CPL 0, and the caller guarantees that `old_state` is an
        // `RFLAGS` value read in kernel code, so `DF`, `TF`, `NT` and `AC` are clear in it.
        unsafe { x86_restore_flags(old_state) };
    }
}
