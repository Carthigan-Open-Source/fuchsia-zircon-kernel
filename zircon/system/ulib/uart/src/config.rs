// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{amlogic, dw8250, exynos_usi, geni, ns8250, null, pl011};

/// A half-open address range `[addr, addr + size)`.
///
/// `addr + size` never overflows `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressRange {
    addr: u64,
    size: u64,
}

impl AddressRange {
    /// Constructs a new address range `[addr, addr + size)`.
    ///
    /// If `addr + size > u64::MAX`, `size` is reduced so `addr + size` does not overflow.
    pub const fn new(addr: u64, size: u64) -> Self {
        let end = addr.saturating_add(size);
        Self { addr, size: end - addr }
    }

    /// Returns the start address of the range.
    pub const fn addr(&self) -> u64 {
        self.addr
    }

    /// Returns the size of the range.
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Returns the exclusive end address of the range (`addr + size`).
    pub const fn end(&self) -> u64 {
        self.addr + self.size
    }
}

/// A selected UART hardware configuration prior to driver instantiation.
///
/// All supported hardware variants are always present regardless of `target_arch`, so
/// boot-option parsing and ZBI inspection behave uniformly across host tools and targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Config {
    /// No debug serial console (bit-bucket null driver).
    #[default]
    None,
    /// 32-bit-scaled MMIO NS16550/NS8250 UART.
    Ns8250Mmio32(zbi::DcfgSimple),
    /// 8-bit unscaled MMIO NS16550/NS8250 UART.
    Ns8250Mmio8(zbi::DcfgSimple),
    /// XScale/SpacemiT PXA 8250-compatible UART (32-bit-scaled MMIO).
    Ns8250Pxa(zbi::DcfgSimple),
    /// x86 port-mapped NS16550/NS8250 UART.
    Ns8250Pio(zbi::DcfgSimplePio),
    /// Synopsys DesignWare APB 8250 UART (32-bit-scaled MMIO).
    Dw8250(zbi::DcfgSimple),
    /// ARM PrimeCell PL011 UART.
    Pl011(zbi::DcfgSimple),
    /// Amlogic Meson UART.
    Amlogic(zbi::DcfgSimple),
    /// Qualcomm QUPv3 GENI UART.
    Geni(zbi::DcfgSimple),
    /// Samsung Exynos USI UART.
    ExynosUsi(zbi::DcfgSimple),
}

impl Config {
    /// Default UART configuration for QEMU on the current target architecture.
    pub const QEMU: Self = cfg_select! {
        target_arch = "aarch64" => Self::Pl011(pl011::QEMU_CONFIG),
        any(target_arch = "x86_64", target_arch = "x86") => {
            Self::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG)
        }
        target_arch = "riscv64" => Self::Ns8250Mmio8(ns8250::QEMU_MMIO8_CONFIG),
        _ => Self::None,
    };

    /// Returns the underlying [`zbi::DcfgSimple`] for MMIO-backed UART configurations, or `None`
    /// for `None` and x86 PIO configurations.
    pub(crate) const fn simple_dcfg(&self) -> Option<&zbi::DcfgSimple> {
        match self {
            Self::None | Self::Ns8250Pio(_) => None,
            Self::Ns8250Mmio32(cfg)
            | Self::Ns8250Mmio8(cfg)
            | Self::Ns8250Pxa(cfg)
            | Self::Dw8250(cfg)
            | Self::Pl011(cfg)
            | Self::Amlogic(cfg)
            | Self::Geni(cfg)
            | Self::ExynosUsi(cfg) => Some(cfg),
        }
    }

    /// Canonical driver configuration name used in `kernel.serial=<name>,...`.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::None => null::NAME,
            Self::Ns8250Mmio32(_) => ns8250::MMIO32_NAME,
            Self::Ns8250Mmio8(_) => ns8250::MMIO8_NAME,
            Self::Ns8250Pxa(_) => ns8250::PXA_NAME,
            Self::Ns8250Pio(_) => ns8250::PIO_NAME,
            Self::Dw8250(_) => dw8250::NAME,
            Self::Pl011(_) => pl011::NAME,
            Self::Amlogic(_) => amlogic::NAME,
            Self::Geni(_) => geni::NAME,
            Self::ExynosUsi(_) => exynos_usi::NAME,
        }
    }

    /// Returns the physical MMIO address range for MMIO-backed UART configurations, or `None` for
    /// `None` and x86 PIO configurations.
    pub const fn mmio_range(&self) -> Option<AddressRange> {
        let (addr, size) = match self {
            Self::None | Self::Ns8250Pio(_) => return None,
            Self::Ns8250Mmio32(cfg) | Self::Ns8250Pxa(cfg) => (cfg.mmio_phys, ns8250::MMIO32_SIZE),
            Self::Ns8250Mmio8(cfg) => (cfg.mmio_phys, ns8250::MMIO8_SIZE),
            Self::Dw8250(cfg) => (cfg.mmio_phys, dw8250::MMIO_SIZE),
            Self::Pl011(cfg) => (cfg.mmio_phys, pl011::MMIO_SIZE),
            Self::Amlogic(cfg) => (cfg.mmio_phys, amlogic::MMIO_SIZE),
            Self::Geni(cfg) => (cfg.mmio_phys, geni::MMIO_SIZE),
            Self::ExynosUsi(cfg) => (cfg.mmio_phys, exynos_usi::MMIO_SIZE),
        };
        Some(AddressRange::new(addr, size as u64))
    }

    /// Returns the x86 I/O port address range for PIO-backed UART configurations.
    pub const fn io_port_range(&self) -> Option<AddressRange> {
        match self {
            Self::Ns8250Pio(cfg) => {
                Some(AddressRange::new(cfg.base as u64, ns8250::PIO_COUNT as u64))
            }
            _ => None,
        }
    }

    /// Returns the raw IRQ number configured for the UART, if any driver is selected.
    ///
    /// Note that `Some(0)` is preserved verbatim so platform layers can apply their own
    /// architecture-specific interpretation (e.g., IRQ 0 meaning polling mode on x86).
    pub const fn irq(&self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::Ns8250Pio(cfg) => Some(cfg.irq),
            _ => match self.simple_dcfg() {
                Some(cfg) => Some(cfg.irq),
                None => None,
            },
        }
    }

    /// Returns the IRQ trigger/polarity flags for simple MMIO configurations, or empty flags
    /// for `None` and PIO configurations.
    pub const fn irq_flags(&self) -> zbi::KernelDriverIrqFlags {
        match self.simple_dcfg() {
            Some(cfg) => zbi::KernelDriverIrqFlags::from_bits_truncate(cfg.flags),
            None => zbi::KernelDriverIrqFlags::empty(),
        }
    }

    /// Returns the `ZBI_TYPE_KERNEL_DRIVER` driver type for this configuration, or `None` for
    /// `Config::None`.
    pub const fn zbi_driver_type(&self) -> Option<zbi::KernelDriver> {
        match self {
            Self::None => None,
            Self::Ns8250Mmio32(_) => Some(ns8250::MMIO32_ZBI_DRIVER_TYPE),
            Self::Ns8250Mmio8(_) => Some(ns8250::MMIO8_ZBI_DRIVER_TYPE),
            Self::Ns8250Pxa(_) => Some(ns8250::PXA_ZBI_DRIVER_TYPE),
            Self::Ns8250Pio(_) => Some(ns8250::PIO_ZBI_DRIVER_TYPE),
            Self::Dw8250(_) => Some(dw8250::ZBI_DRIVER_TYPE),
            Self::Pl011(_) => Some(pl011::ZBI_DRIVER_TYPE),
            Self::Amlogic(_) => Some(amlogic::ZBI_DRIVER_TYPE),
            Self::Geni(_) => Some(geni::ZBI_DRIVER_TYPE),
            Self::ExynosUsi(_) => Some(exynos_usi::ZBI_DRIVER_TYPE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_range_saturates_on_overflow() {
        let range = AddressRange::new(u64::MAX - 3, 0x10);
        assert_eq!(range.addr(), u64::MAX - 3);
        assert_eq!(range.size(), 3);
        assert_eq!(range.end(), u64::MAX);

        let at_max = AddressRange::new(u64::MAX, 1);
        assert_eq!(at_max.addr(), u64::MAX);
        assert_eq!(at_max.size(), 0);
        assert_eq!(at_max.end(), u64::MAX);
    }

    #[test]
    fn pl011_mmio_span_covers_icr() {
        let cfg = Config::Pl011(pl011::QEMU_CONFIG);
        let range = cfg.mmio_range().unwrap();
        assert_eq!(range, AddressRange::new(0x0900_0000, 0x48));
        assert_eq!(range.addr(), 0x0900_0000);
        assert_eq!(range.size(), 0x48);
        assert_eq!(range.end(), 0x0900_0048);
        assert!(range.size() >= 0x44 + 2);
        assert_eq!(cfg.irq(), Some(33));
        assert_eq!(
            cfg.irq_flags(),
            zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED | zbi::KernelDriverIrqFlags::POLARITY_HIGH
        );
    }

    #[test]
    fn resource_metadata_across_variants() {
        assert_eq!(Config::None.mmio_range(), None);
        assert_eq!(Config::None.io_port_range(), None);
        assert_eq!(Config::None.irq(), None);
        assert_eq!(Config::None.irq_flags(), zbi::KernelDriverIrqFlags::empty());
        assert_eq!(Config::None.zbi_driver_type(), None);

        let pio = Config::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG);
        assert_eq!(pio.mmio_range(), None);
        assert_eq!(pio.io_port_range(), Some(AddressRange::new(0x3f8, 8)));
        assert_eq!(pio.irq(), Some(4));
        assert_eq!(pio.irq_flags(), zbi::KernelDriverIrqFlags::empty());

        let simple = zbi::DcfgSimple { mmio_phys: 0x1234_0000, irq: 7, flags: 0 };
        assert_eq!(
            Config::Ns8250Mmio32(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0x20))
        );
        assert_eq!(
            Config::Ns8250Mmio8(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0x08))
        );
        assert_eq!(
            Config::Ns8250Pxa(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0x20))
        );
        assert_eq!(
            Config::Dw8250(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0x400))
        );
        assert_eq!(
            Config::Amlogic(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0x14))
        );
        assert_eq!(Config::Geni(simple).mmio_range(), Some(AddressRange::new(0x1234_0000, 0x4000)));
        assert_eq!(
            Config::ExynosUsi(simple).mmio_range(),
            Some(AddressRange::new(0x1234_0000, 0xe0))
        );
    }

    #[test]
    fn zbi_driver_type_all_variants() {
        let simple = zbi::DcfgSimple { mmio_phys: 0xfeed_face_0000, irq: 42, flags: 0 };
        let cases: &[(Config, Option<zbi::KernelDriver>)] = &[
            (Config::None, None),
            (Config::Ns8250Mmio32(simple), Some(zbi::KernelDriver::I8250_MMIO32_UART)),
            (Config::Ns8250Mmio8(simple), Some(zbi::KernelDriver::I8250_MMIO8_UART)),
            (Config::Ns8250Pxa(simple), Some(zbi::KernelDriver::PXA_UART)),
            (Config::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG), Some(zbi::KernelDriver::I8250_PIO_UART)),
            (Config::Dw8250(simple), Some(zbi::KernelDriver::DW8250_UART)),
            (Config::Pl011(simple), Some(zbi::KernelDriver::PL011_UART)),
            (Config::Amlogic(simple), Some(zbi::KernelDriver::AMLOGIC_UART)),
            (Config::Geni(simple), Some(zbi::KernelDriver::GENI_UART)),
            (Config::ExynosUsi(simple), Some(zbi::KernelDriver::EXYNOS_USI_UART)),
        ];

        for &(cfg, expected) in cases {
            assert_eq!(cfg.zbi_driver_type(), expected);
        }
    }
}
