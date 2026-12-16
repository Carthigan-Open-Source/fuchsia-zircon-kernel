// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! arm64 overrides of the routines that disable and reenable local interrupts on the current cpu
//! (`<arch/arm64/interrupt.h>` and `<arch/arch_interrupt.h>`).

use core::arch::asm;
use core::sync::atomic::{Ordering, compiler_fence};

// Clear/set both I and A bits to prevent arbitrary nesting of IRQ and SError.

/// Enables interrupts (IRQ and SError) on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_enable_ints() {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: Kernel code runs at EL1, where `msr daifclr, #6` clears `PSTATE.I` and `PSTATE.A`.
    // It leaves NZCV and the stack alone. The block is not `nomem`, matching the C++ "memory"
    // clobber.
    unsafe { asm!("msr daifclr, #6", options(nostack, preserves_flags)) };
}

/// Disables interrupts (IRQ and SError) on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_disable_ints() {
    // SAFETY: Kernel code runs at EL1, where `msr daifset, #6` sets `PSTATE.I` and `PSTATE.A`.
    // It leaves NZCV and the stack alone. The block is not `nomem`, matching the C++ "memory"
    // clobber.
    unsafe { asm!("msr daifset, #6", options(nostack, preserves_flags)) };
    compiler_fence(Ordering::SeqCst);
}

/// Returns true if interrupts are disabled on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_ints_disabled() -> bool {
    let mut state: u64;

    // SAFETY: Kernel code runs at EL1, where reading DAIF has no side effects. The block is not
    // `pure`, so, like the C++ `__asm__ volatile`, each call reads DAIF afresh.
    unsafe { asm!("mrs {state}, daif", state = out(reg) state, options(nostack, preserves_flags)) };
    state &= 1 << 7;

    state != 0
}

/// Saves whether interrupts are enabled and disables them on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[must_use]
#[inline(always)]
pub fn arch_interrupt_save() -> bool {
    let mut state = false;
    if !arch_ints_disabled() {
        state = true;
        arch_disable_ints();
    }
    state
}

/// Re-enables interrupts on the current CPU if `old_state`, which [`arch_interrupt_save`]
/// returned, says they were enabled.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_interrupt_restore(old_state: bool) {
    if old_state {
        arch_enable_ints();
    }
}
