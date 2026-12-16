// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The platform timer entry points for the generic RISC-V 64 platform, backed
//! by the SBI timer in `arch_rs::riscv64::timer`. Raw ticks read as zero until
//! that timer has been initialized.

use crate::arch_rs::riscv64::feature;
use crate::arch_rs::riscv64::timer::{
    riscv_sbi_current_ticks, riscv_sbi_set_oneshot_timer, riscv_sbi_timer_shutdown,
    riscv_sbi_timer_stop, timer_is_initialized,
};
use crate::platform_rs::timer::{
    GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS, GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES,
    GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS, GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES,
    GET_TICKS_SYNC_FLAG_NONE, timer_get_mono_ticks_offset,
};
use core::arch::asm;
use zx_status::Status;
use zx_types::{zx_instant_mono_ticks_t, zx_ticks_t};

/// Reads the raw platform ticks, ordered against the surrounding memory
/// accesses as the `GET_TICKS_SYNC_FLAG_*` bits in `FLAGS` demand.
///
/// This function is required to return zero if it is invoked before the timer
/// hardware is initialized (see
/// [`crate::platform_rs::timer::platform_current_raw_ticks_synchronized`]).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn platform_current_raw_ticks_synchronized<const FLAGS: u8>() -> zx_ticks_t {
    if !timer_is_initialized() {
        core::hint::cold_path();
        return 0;
    }

    // If the caller requested that the read of the current raw ticks be synchronized with respect
    // to previous loads and/or stores, ensure that we emit a fence instruction guaranteeing this
    // as described in section 6.1.1 ("CSR Access Ordering") in "The RISC-V Instruction Set Manual,
    // Volume I, Unprivileged Architecture" Version 20250508. The specification provides more detail
    // on this approach, but in summary:
    // * The timer is read via a CSR, which is modeled as a device input operation in the RISC-V
    //   memory model. As such, the successor set must consist of the "i" operand.
    // * Depending on `FLAGS`, the predecessor set must be "r", "w", or "rw".
    const AFTER_PREVIOUS_LOADS_AND_STORES: u8 =
        GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS | GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES;
    if FLAGS & AFTER_PREVIOUS_LOADS_AND_STORES == AFTER_PREVIOUS_LOADS_AND_STORES {
        // SAFETY: a fence takes no operands and only orders the surrounding
        // accesses, which is exactly what the caller asked for.
        unsafe { asm!("fence rw, i", options(nostack)) };
    } else if FLAGS & GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS != GET_TICKS_SYNC_FLAG_NONE {
        // SAFETY: as above.
        unsafe { asm!("fence r, i", options(nostack)) };
    } else if FLAGS & GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES != GET_TICKS_SYNC_FLAG_NONE {
        // SAFETY: as above.
        unsafe { asm!("fence w, i", options(nostack)) };
    }

    // Redirect the current ticks call to the arch timer.
    let ticks = riscv_sbi_current_ticks();

    // If the caller requested that the read of the current raw ticks be synchronized with respect
    // to subsequent loads and/or stores, then once again ensure that we emit a fence instruction.
    // Once again, timer reads are modeled as a device input operation, so:
    // * The predecessor set must consist of the "i" operand.
    // * Depending on `FLAGS`, the successor set must be "r", "w", or "rw".
    const BEFORE_SUBSEQUENT_LOADS_AND_STORES: u8 =
        GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES;
    if FLAGS & BEFORE_SUBSEQUENT_LOADS_AND_STORES == BEFORE_SUBSEQUENT_LOADS_AND_STORES {
        // SAFETY: as above.
        unsafe { asm!("fence i, rw", options(nostack)) };
    } else if FLAGS & GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS != GET_TICKS_SYNC_FLAG_NONE {
        // SAFETY: as above.
        unsafe { asm!("fence i, r", options(nostack)) };
    } else if FLAGS & GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES != GET_TICKS_SYNC_FLAG_NONE {
        // SAFETY: as above.
        unsafe { asm!("fence i, w", options(nostack)) };
    }
    ticks
}

/// Converts an [`libarch::EarlyTicks`] sample (its `time` field, a raw `rdtime`
/// value) to monotonic ticks.
pub fn platform_convert_early_ticks(sample: libarch::EarlyTicks) -> zx_instant_mono_ticks_t {
    // Sum wraps modulo 2^64 to apply a signed monotonic offset to the raw u64 counter.
    (sample.time as zx_ticks_t).wrapping_add(timer_get_mono_ticks_offset())
}

/// Arms the oneshot timer of the current CPU to fire at `deadline` raw ticks.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
pub fn platform_set_oneshot_timer(deadline: zx_ticks_t) -> Result<(), Status> {
    debug_assert!(timer_is_initialized());
    riscv_sbi_set_oneshot_timer(deadline)
}

/// Stops the timer of the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
pub fn platform_stop_timer() {
    debug_assert!(timer_is_initialized());
    let _ = riscv_sbi_timer_stop();
}

/// Shuts the timer of the current CPU down, ahead of taking the CPU offline.
pub fn platform_shutdown_timer() {
    debug_assert!(timer_is_initialized());
    let _ = riscv_sbi_timer_shutdown();
}

/// Whether user mode may read the tick registers directly.
pub fn platform_usermode_can_access_tick_registers() -> bool {
    // If the cpu claims to have Zicntr support, then it's relatively cheap for user
    // space to access the time CSR via rdtime instruction.
    feature::has_zicntr()
}
