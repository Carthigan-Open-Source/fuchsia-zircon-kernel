// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMU driver modules shared across SMMUv2 and SMMUv3.
//!
//! The driver is organized into:
//! - [`common`]: Architecture-version-agnostic VMSAv8-64 page table, address space, page cache,
//!   boot mode parsing, and `SmmuEnv` environment abstractions reusable by both SMMUv2 and SMMUv3.
//! - [`v2`]: ARM SMMUv2 controller, context bank, stream matching register group, BTI, PMT, and
//!   register definitions.
//! - [`unit_tests`]: Native Rust component unit tests shared between the host test binary and the
//!   in-kernel `#[ktest]` suite.
//!
//! Submodules are marked `pub` so that the standalone host test crate (`tests/host_lib.rs`) can
//! mount and test their internals directly.

pub mod common;
#[cfg(any(ktest, not(is_kernel)))]
pub mod unit_tests;
pub mod v2;

/// Validates `"kernel.arm-smmu-mode"` and creates, initializes, and registers all
/// [`v2::Smmu`] instances described by `(v2_configs, v2_count)`.
///
/// # Safety
///
/// - [`boot_options::BootOptions::get()`] must have been initialized by the kernel boot path
///   before calling this function.
/// - If `v2_count > 0`, `v2_configs` must be non-null, properly aligned, and point to
///   `v2_count` valid, initialized [`v2::ZbiDcfgArmSmmuDriver`] elements for the duration
///   of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_arm_smmu_init(
    v2_configs: *const v2::ZbiDcfgArmSmmuDriver,
    v2_count: usize,
) {
    assert!(v2_count == 0 || (!v2_configs.is_null() && v2_configs.is_aligned()));
    // SAFETY: Validated non-null and aligned above when `v2_count > 0`; caller guarantees the
    // pointed-to array contains `v2_count` valid, initialized elements for the call duration.
    let v2_slice = unsafe { zr::slice_from_raw_parts(v2_configs, v2_count) };
    if v2_slice.is_empty() {
        return;
    }

    // If we have any SMMU descriptions in the ZBI, check the `kernel.arm-smmu-mode` boot option
    // for parse errors and print a warning if we see any. The SMMU driver tolerates these
    // errors, falling back on default values for the operational mode.
    let mode_bytes = &boot_options::BootOptions::get().arm_smmu_mode;
    if !common::validate_smmu_mode_bytes(mode_bytes) {
        debug::dprintf!(
            INFO,
            "WARNING - Parse errors present in kernel.arm-smmu-mode string \"{}\"\n",
            common::EscapedName::new(mode_bytes)
        );
    }

    for config in v2_slice {
        if let Err(status) = v2::Smmu::create(config) {
            debug::dprintf!(
                INFO,
                "WARNING - Failed to construct ARM SMMU @ {:#010x} result {}\n",
                config.mmio_phys,
                status.into_raw()
            );
        }
    }
}
