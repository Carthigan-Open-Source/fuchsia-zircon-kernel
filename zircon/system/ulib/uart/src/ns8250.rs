// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! NS16550/NS8250 UART family configuration constants (MMIO32, MMIO8, PXA, and x86 PIO).

/// Number of register slots in an NS8250 register bank.
const IO_SLOTS: usize = 8;

/// Canonical driver configuration name for 32-bit-scaled MMIO NS8250.
pub const MMIO32_NAME: &str = cfg_select! {
    any(target_arch = "x86_64", target_arch = "x86") => "mmio",
    _ => "ns8250",
};

/// Canonical driver configuration name for 8-bit unscaled MMIO NS8250.
pub const MMIO8_NAME: &str = "ns8250-8bit";

/// Canonical driver configuration name for XScale/SpacemiT PXA 8250-compatible UART.
pub const PXA_NAME: &str = "pxa";

/// Canonical driver configuration name for x86 port-mapped NS8250.
pub const PIO_NAME: &str = "ioport";

/// Register bank size (in bytes) for 32-bit-scaled NS8250 MMIO (`8 * 4`).
pub const MMIO32_SIZE: usize = IO_SLOTS * size_of::<u32>();

/// Register bank size (in bytes) for 8-bit NS8250 MMIO (`8 * 1`).
pub const MMIO8_SIZE: usize = IO_SLOTS;

/// Consecutive I/O port count for x86 NS8250 PIO.
pub const PIO_COUNT: u16 = IO_SLOTS as u16;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for 32-bit-scaled MMIO NS8250 UART.
pub const MMIO32_ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::I8250_MMIO32_UART;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for 8-bit unscaled MMIO NS8250 UART.
pub const MMIO8_ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::I8250_MMIO8_UART;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for XScale/SpacemiT PXA UART.
pub const PXA_ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::PXA_UART;

/// `ZBI_TYPE_KERNEL_DRIVER` driver type for x86 PIO NS8250 UART.
pub const PIO_ZBI_DRIVER_TYPE: zbi::KernelDriver = zbi::KernelDriver::I8250_PIO_UART;

/// Legacy x86 COM1 configuration (`0x3f8`, IRQ 4), matching `kernel.serial=legacy`.
pub const LEGACY_PIO_CONFIG: zbi::DcfgSimplePio =
    zbi::DcfgSimplePio { base: 0x3f8, reserved: 0, irq: 4 };

/// Default QEMU RISC-V 64-bit NS8250 MMIO8 configuration (`0x1000_0000`, IRQ 10).
pub const QEMU_MMIO8_CONFIG: zbi::DcfgSimple =
    zbi::DcfgSimple { mmio_phys: 0x1000_0000, irq: 10, flags: 0 };

/// Devicetree `compatible` strings matching standard NS8250/NS16550 UARTs.
pub const DEVICETREE_COMPATIBLES: &[&str] =
    &["ns8250", "ns16450", "ns16550a", "ns16550", "ns16750", "ns16850"];

/// Devicetree `compatible` strings matching XScale/SpacemiT PXA 8250-compatible UARTs.
pub const PXA_DEVICETREE_COMPATIBLES: &[&str] = &["spacemit,pxa-uart"];
