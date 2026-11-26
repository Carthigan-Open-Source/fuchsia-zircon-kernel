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

/// Validates `"kernel.arm-smmu-mode"` and creates, initializes, and registers all [`v2::SmmuV2`]
/// instances described by `v2_configs`.
pub fn init(v2_configs: &[v2::ZbiDcfgArmSmmuV2Driver]) {
    if v2_configs.is_empty() {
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
}
