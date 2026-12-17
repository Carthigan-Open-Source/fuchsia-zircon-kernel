// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Qualcomm QUPv3 GENI UART configuration constants.

/// Canonical driver configuration name used in `kernel.serial=geni,...`.
pub const NAME: &str = "geni";

/// Register bank size (in bytes) for Qualcomm QUPv3 GENI UART.
pub const MMIO_SIZE: usize = 0x4000;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for Qualcomm QUPv3 GENI UART.
pub const ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::GENI_UART;

/// Devicetree `compatible` strings matching Qualcomm QUPv3 GENI UART.
pub const DEVICETREE_COMPATIBLES: &[&str] = &["qcom,geni-debug-uart"];
