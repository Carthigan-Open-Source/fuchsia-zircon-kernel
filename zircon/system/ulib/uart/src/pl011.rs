// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! ARM PrimeCell PL011 UART configuration constants.

/// Canonical driver configuration name used in `kernel.serial=pl011,...`.
pub const NAME: &str = "pl011";

/// Register bank size (in bytes) for ARM PrimeCell PL011 (registers reach `ICR` at `0x44`).
pub const MMIO_SIZE: usize = 0x48;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for ARM PrimeCell PL011 UART.
pub const ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::PL011_UART;

/// QEMU ARM64 PL011 configuration (`0x0900_0000`, IRQ 33, level-triggered active-high),
/// matching `kernel.serial=qemu`.
pub const QEMU_CONFIG: zbi::DcfgSimple = zbi::DcfgSimple {
    mmio_phys: 0x0900_0000,
    irq: 33,
    flags: zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED.bits()
        | zbi::KernelDriverIrqFlags::POLARITY_HIGH.bits(),
};

/// Devicetree `compatible` strings matching ARM PrimeCell PL011 UART.
pub const DEVICETREE_COMPATIBLES: &[&str] = &["arm,primecell", "arm,pl011"];
