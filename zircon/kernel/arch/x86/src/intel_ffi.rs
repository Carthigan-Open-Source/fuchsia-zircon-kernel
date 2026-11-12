// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::cpuid::RealCpuId;
use super::intel;
use super::platform_access::RealMsrAccess;

/// FFI wrapper for `x86_intel_get_patch_level`.
///
/// # Safety
///
/// The caller must ensure that the current privilege level is CPL 0 on an Intel processor and that
/// early-boot CPUID feature detection has initialized `X86_FEATURE_HYPERVISOR`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_x86_intel_get_patch_level() -> u32 {
    // SAFETY: Upheld by caller.
    unsafe { intel::x86_intel_get_patch_level() }
}

/// FFI wrapper for `x86_intel_cpu_has_rsb_fallback` using real hardware `CPUID` and `MSR` access.
///
/// # Safety
///
/// The caller must ensure that the current privilege level is CPL 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_x86_intel_cpu_has_rsb_fallback() -> bool {
    // TODO(61093): Replace with newer lib/arch and hwreg counterparts.
    let cpuid = RealCpuId;
    let msr = RealMsrAccess;
    intel::x86_intel_cpu_has_rsb_fallback(&cpuid, &msr)
}
