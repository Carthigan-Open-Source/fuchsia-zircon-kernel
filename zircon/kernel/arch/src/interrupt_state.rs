// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The saved interrupt state and the routines that save and restore it.
//!
//! This is a separate module so that no other code in the crate can reach the private field of
//! [`InterruptSavedState`]: only [`arch_interrupt_save`] and `Default` construct one.

#[cfg(target_arch = "aarch64")]
use super::arm64;
#[cfg(target_arch = "riscv64")]
use super::riscv64;
#[cfg(target_arch = "x86_64")]
use super::x86;

/// The saved interrupt state, representing architecture-specific interrupt flags
/// (`interrupt_saved_state_t`, which is `x86_flags_t` on x86).
///
/// # Safety-usable invariant
///
/// The value held is either 0 (`Default`, which has `IF` clear) or an `RFLAGS` value that
/// [`arch_interrupt_save`] read in kernel code, so it satisfies the `# Safety` contract of
/// `x86::arch_interrupt_restore`. The field is private to this module, and nothing here
/// constructs a value any other way.
#[cfg(target_arch = "x86_64")]
#[must_use = "saved interrupt state must be passed to a matching restore"]
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterruptSavedState(u64);

/// The saved interrupt state, representing architecture-specific interrupt flags
/// (`interrupt_saved_state_t`, which is `bool` on arm64 and riscv64).
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
#[must_use = "saved interrupt state must be passed to a matching restore"]
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterruptSavedState(bool);

/// Save the current interrupt state (specifically, whether interrupts are enabled)
/// and disable interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_interrupt_save() -> InterruptSavedState {
    #[cfg(target_arch = "aarch64")]
    {
        InterruptSavedState(arm64::arch_interrupt_save())
    }
    #[cfg(target_arch = "riscv64")]
    {
        InterruptSavedState(riscv64::arch_interrupt_save())
    }
    #[cfg(target_arch = "x86_64")]
    {
        InterruptSavedState(x86::arch_interrupt_save())
    }
}

/// Restore the interrupt state on the current CPU to a previously saved state.
///
/// Saves and restores are meant to nest: restore `state` only after releasing every spinlock and
/// [`super::InterruptDisableGuard`] acquired since the [`arch_interrupt_save`] that returned it.
/// That is a correctness requirement, as for [`super::enable_ints`], not a memory-safety one.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_interrupt_restore(state: InterruptSavedState) {
    #[cfg(target_arch = "aarch64")]
    {
        arm64::arch_interrupt_restore(state.0)
    }
    #[cfg(target_arch = "riscv64")]
    {
        riscv64::arch_interrupt_restore(state.0)
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: By the `InterruptSavedState` safety-usable invariant, `state.0` is either 0 or
        // an `RFLAGS` value that `arch_interrupt_save` read in kernel code.
        unsafe { x86::arch_interrupt_restore(state.0) }
    }
}
