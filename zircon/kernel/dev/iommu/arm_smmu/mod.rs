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
//! - [`v3`]: ARM SMMUv3 controller, stream table, context descriptors, queues, BTI, PMT, and
//!   register and structure definitions.
//! - [`unit_tests`]: Native Rust component unit tests for the in-kernel `#[ktest]` suite.

pub(crate) mod common;
#[cfg(any(ktest, not(is_kernel)))]
pub(crate) mod unit_tests;
pub(crate) mod v2;
pub(crate) mod v3;

/// Validates `"kernel.arm64.smmu-mode"` and creates, initializes, and registers all [`v2::SmmuV2`]
/// and [`v3::SmmuV3`] instances described by `v2_configs` and `v3_configs`.
///
/// # Safety
///
/// - `LK_INIT_LEVEL_EARLIEST` init hooks and [`boot_options::BootOptions::get()`] must have been
///   initialized by the kernel boot path before calling this function.
/// - Each element's `mmio_phys` in `v3_configs` must describe a genuine SMMUv3 Non-secure
///   register frame.
pub unsafe fn init(
    v2_configs: &[zbi::DcfgArmSmmuV2Driver],
    v3_configs: &[zbi::DcfgArmSmmuV3Driver],
) {
    if v2_configs.is_empty() && v3_configs.is_empty() {
        return;
    }

    common::warn_on_invalid_boot_options();

    for config in v2_configs {
        if let Err(status) = v2::SmmuV2::create(config) {
            debug::dprintf!(
                INFO,
                "WARNING - Failed to construct ARM SMMU @ {:#010x} result {}\n",
                config.mmio_phys,
                status.into_raw()
            );
        }
    }

    zr::static_assert!(
        core::mem::size_of::<zbi::DcfgArmSmmuV3Driver>()
            == core::mem::size_of::<v3::ZbiDcfgArmSmmuV3Driver>()
    );
    zr::static_assert!(
        core::mem::align_of::<zbi::DcfgArmSmmuV3Driver>()
            == core::mem::align_of::<v3::ZbiDcfgArmSmmuV3Driver>()
    );
    for config in v3_configs {
        // SAFETY: `zbi::DcfgArmSmmuV3Driver` and `v3::ZbiDcfgArmSmmuV3Driver` are both `#[repr(C)]`
        // with identical layout; caller guarantees `LK_INIT_LEVEL_EARLIEST` init hooks have run
        // and each `config.mmio_phys` describes a genuine SMMUv3 Non-secure register frame.
        let config = unsafe {
            &*(config as *const zbi::DcfgArmSmmuV3Driver).cast::<v3::ZbiDcfgArmSmmuV3Driver>()
        };
        if let Err(status) = unsafe { v3::SmmuV3::create(config) } {
            debug::dprintf!(
                INFO,
                "WARNING - Failed to construct ARM SMMUv3 @ {:#010x} result {}\n",
                config.mmio_phys,
                status.into_raw()
            );
        }
    }
}
