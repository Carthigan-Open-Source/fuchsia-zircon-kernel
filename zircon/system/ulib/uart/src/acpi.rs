// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use acpi_lite::{AcpiDebugPortDescriptor, AcpiDebugPortType};

use crate::config::Config;

impl Config {
    /// Matches an ACPI DBG2 debug port descriptor into a UART [`Config`].
    ///
    /// Returns `None` if a PIO descriptor's base address does not fit in a `u16`.
    pub fn from_acpi_debug_port(debug_port: &AcpiDebugPortDescriptor) -> Option<Self> {
        match debug_port.r#type {
            AcpiDebugPortType::Mmio => Some(Self::Ns8250Mmio32(zbi::DcfgSimple {
                mmio_phys: debug_port.address as u64,
                irq: 0,
                flags: 0,
            })),
            AcpiDebugPortType::Pio => {
                let base = u16::try_from(debug_port.address).ok()?;
                Some(Self::Ns8250Pio(zbi::DcfgSimplePio { base, reserved: 0, irq: 0 }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_mmio_debug_port() {
        let desc =
            AcpiDebugPortDescriptor { r#type: AcpiDebugPortType::Mmio, address: 1234, length: 4 };
        assert_eq!(
            Config::from_acpi_debug_port(&desc),
            Some(Config::Ns8250Mmio32(zbi::DcfgSimple { mmio_phys: 1234, irq: 0, flags: 0 }))
        );
    }

    #[test]
    fn acpi_pio_debug_port() {
        let desc =
            AcpiDebugPortDescriptor { r#type: AcpiDebugPortType::Pio, address: 4321, length: 2 };
        assert_eq!(
            Config::from_acpi_debug_port(&desc),
            Some(Config::Ns8250Pio(zbi::DcfgSimplePio { base: 4321, reserved: 0, irq: 0 }))
        );
    }

    #[test]
    fn acpi_pio_address_overflow_returns_none() {
        let desc = AcpiDebugPortDescriptor {
            r#type: AcpiDebugPortType::Pio,
            address: usize::from(u16::MAX) + 1,
            length: 2,
        };
        assert_eq!(Config::from_acpi_debug_port(&desc), None);
    }
}
