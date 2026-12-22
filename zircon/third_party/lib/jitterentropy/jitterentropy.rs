// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kernel platform clock hooks for the third-party jitterentropy C library.

#[cfg(target_arch = "x86_64")]
use crate::arch_rs::x86::feature::{X86_FEATURE_INVAR_TSC, x86_feature_test};

#[cfg(target_arch = "x86_64")]
fn have_clock() -> bool {
    // Jitterentropy will make use of the TSC as a clock source if the clock source is
    // rate-invariant across all power and core frequency state transitions. This property is
    // enumerated in the 'Invariant TSC' bit (CPUID Leaf 8000_0007, EDX[8]). See AMD CPUID
    // Specification (doc #25481) 'TscInvariant' or the Intel SDM Volume 3, section 17.15.1
    // 'Invariant TSC'. The boot CPUID cache is populated in `post_handoff_bootstrap` before
    // early-boot PRNG seeding.
    x86_feature_test(X86_FEATURE_INVAR_TSC)
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn have_clock() -> bool {
    true
}

#[cfg(target_arch = "x86_64")]
fn get_nstime() -> u64 {
    // When running during boot, in particular before the VMM is up, our timers haven't been
    // calibrated yet. But, we only ever get here if `jent_have_clock` returned true, so our system
    // at least has an invariant TSC. We could do some arithmetic to convert TSC -> nanoseconds,
    // but raw TSC is perfectly reasonable to use too (jitterentropy doesn't care about the unit of
    // time, just that the clock source is monotonic, invariant, and high resolution).
    libarch::x86::cycles()
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn get_nstime() -> u64 {
    crate::platform_rs::timer::current_mono_ticks().0.cast_unsigned()
}

/// Reports whether the platform has a suitable clock source for jitterentropy.
// SAFETY: Symbol name is unique across the kernel link unit and matches the C declaration
// `bool jent_have_clock(void)` in `arch/internal.h`.
#[unsafe(no_mangle)]
extern "C" fn jent_have_clock() -> bool {
    have_clock()
}

/// Writes a timestamp sample to `out` for jitterentropy's timing measurements.
///
/// # Safety
///
/// The caller must ensure that for the full duration of the call:
///
/// - `out` is non-null, properly aligned for `u64`, and valid for writes of a `u64`.
/// - No other access (from another thread, CPU, or interrupt handler) reads or writes the pointee,
///   and no Rust reference aliases the pointee.
// SAFETY: Symbol name is unique across the kernel link unit and matches the C declaration
// `void jent_get_nstime(uint64_t* out)` in `arch/internal.h`.
#[unsafe(no_mangle)]
unsafe extern "C" fn jent_get_nstime(out: *mut u64) {
    let ticks = get_nstime();
    // SAFETY: By `# Safety`, `out` is non-null, properly aligned for `u64`, valid for writes of a
    // `u64`, and exclusively accessible with no concurrent accesses or aliasing Rust references
    // for the full duration of the call. `get_nstime` reads only the clock source and does not
    // touch `out`, so the non-atomic write cannot race or alias.
    unsafe { out.write(ticks) };
}
