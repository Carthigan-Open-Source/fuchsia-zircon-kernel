// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Amlogic Meson UART configuration constants.

/// Canonical driver configuration name used in `kernel.serial=amlogic,...`.
pub const NAME: &str = "amlogic";

/// Register bank size (in bytes) for Amlogic Meson UART (registers reach `REG5` at `0x10`).
pub const MMIO_SIZE: usize = 0x14;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for Amlogic Meson UART.
pub const ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::AMLOGIC_UART;

/// Devicetree `compatible` strings matching Amlogic Meson UART.
pub const DEVICETREE_COMPATIBLES: &[&str] = &["amlogic,meson-gx-uart", "amlogic,meson-ao-uart"];
