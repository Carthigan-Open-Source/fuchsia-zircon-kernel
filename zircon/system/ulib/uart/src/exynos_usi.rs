// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Samsung Exynos USI UART configuration constants.

/// Canonical driver configuration name used in `kernel.serial=exynos_usi,...`.
pub const NAME: &str = "exynos_usi";

/// Register bank size (in bytes) for Samsung Exynos USI UART (registers reach `0xdc`).
pub const MMIO_SIZE: usize = 0xe0;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for Samsung Exynos USI UART.
pub const ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::EXYNOS_USI_UART;
