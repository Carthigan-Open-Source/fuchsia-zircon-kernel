// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Synopsys DesignWare APB 8250 UART configuration constants.

/// Canonical driver configuration name used in `kernel.serial=dw8250,...`.
pub const NAME: &str = "dw8250";

/// Register bank size (in bytes) for DesignWare 8250 (`0x100 * 4`).
pub const MMIO_SIZE: usize = 0x100 * size_of::<u32>();

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for DesignWare 8250 UART.
pub const ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::DW8250_UART;

/// Devicetree `compatible` strings matching DesignWare APB 8250 UART.
pub const DEVICETREE_COMPATIBLES: &[&str] = &["snps,dw-apb-uart", "goog,goog-dw-apb-uart"];
