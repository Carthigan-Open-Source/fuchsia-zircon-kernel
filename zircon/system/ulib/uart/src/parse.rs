// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::fmt;
use core::str::FromStr;

use zr::ParseInt;

use crate::config::Config;
use crate::{amlogic, dw8250, exynos_usi, geni, ns8250, null, pl011};

/// Error returned when parsing a `kernel.serial=` configuration string fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseConfigError;

impl fmt::Display for ParseConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid kernel.serial configuration")
    }
}

impl core::error::Error for ParseConfigError {}

/// Parses a single integer token as [`ParseInt::parse_int`] parses a `u64`.
fn parse_u64(token: &str) -> Result<u64, ParseConfigError> {
    u64::parse_int(token).map_err(|_| ParseConfigError)
}

/// Formats `value` as lowercase hex with a `0x` prefix, except `0` is formatted as `"0"`.
fn write_hex(f: &mut fmt::Formatter<'_>, value: u64) -> fmt::Result {
    if value == 0 { f.write_str("0") } else { write!(f, "{value:#x}") }
}

impl FromStr for Config {
    type Err = ParseConfigError;

    /// Parses a `kernel.serial=` configuration string, whose integers are each parsed as
    /// [`ParseInt::parse_int`] parses a `u64`.
    //
    // TODO(https://fxbug.dev/591559854): `kernel.serial=` is not yet parsed here but by
    // `crate::all::Config`, which defers to the C++ `ParseInts()`. That differs in its integer
    // syntax: a leading `0` makes for octal, `0X` is as good as `0x`, a negative value wraps, and
    // neither `0o` nor `0b` is admitted. Migrating the option to this parser changes its syntax
    // accordingly.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split(',');
        let name = parts.next().ok_or(ParseConfigError)?;
        let a = parts.next();
        let b = parts.next();
        let c = parts.next();
        if parts.next().is_some() {
            return Err(ParseConfigError);
        }

        match (name, a, b, c) {
            (null::NAME, None, None, None) => Ok(Self::None),
            ("legacy", None, None, None) => Ok(Self::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG)),
            ("qemu", None, None, None) => Ok(Self::Pl011(pl011::QEMU_CONFIG)),
            (ns8250::PIO_NAME, Some(base), Some(irq), None) => {
                Ok(Self::Ns8250Pio(zbi::DcfgSimplePio {
                    base: parse_u64(base)? as u16,
                    reserved: 0,
                    irq: parse_u64(irq)? as u32,
                }))
            }
            (name, Some(mmio_phys), Some(irq), flags) => {
                let ctor: fn(zbi::DcfgSimple) -> Self = match name {
                    "mmio" | "ns8250" => Self::Ns8250Mmio32,
                    ns8250::MMIO8_NAME => Self::Ns8250Mmio8,
                    ns8250::PXA_NAME => Self::Ns8250Pxa,
                    dw8250::NAME => Self::Dw8250,
                    pl011::NAME => Self::Pl011,
                    amlogic::NAME => Self::Amlogic,
                    geni::NAME => Self::Geni,
                    exynos_usi::NAME => Self::ExynosUsi,
                    _ => return Err(ParseConfigError),
                };
                Ok(ctor(zbi::DcfgSimple {
                    mmio_phys: parse_u64(mmio_phys)?,
                    irq: parse_u64(irq)? as u32,
                    flags: match flags {
                        Some(f) => parse_u64(f)? as u32,
                        None => 0,
                    },
                }))
            }
            _ => Err(ParseConfigError),
        }
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        if let Self::Ns8250Pio(cfg) = self {
            f.write_str(",")?;
            write_hex(f, u64::from(cfg.base))?;
            f.write_str(",")?;
            write_hex(f, u64::from(cfg.irq))
        } else if let Some(cfg) = self.simple_dcfg() {
            f.write_str(",")?;
            write_hex(f, cfg.mmio_phys)?;
            f.write_str(",")?;
            write_hex(f, u64::from(cfg.irq))?;
            f.write_str(",")?;
            write_hex(f, u64::from(cfg.flags))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::format;

    use super::*;

    #[test]
    fn parse_integer_syntax() {
        let config =
            |mmio_phys, irq, flags| Ok(Config::Pl011(zbi::DcfgSimple { mmio_phys, irq, flags }));

        assert_eq!("pl011,0,0".parse::<Config>(), config(0, 0, 0));
        assert_eq!("pl011,12,+34,56".parse::<Config>(), config(12, 34, 56));
        assert_eq!("pl011,0xa,0o17,0b101".parse::<Config>(), config(0xa, 0o17, 0b101));
        assert_eq!("pl011,+0xa,2".parse::<Config>(), config(0xa, 2, 0));
        assert_eq!("pl011,0xffffffffffffffff,2".parse::<Config>(), config(u64::MAX, 2, 0));
        // A leading zero does not make for octal.
        assert_eq!("pl011,010,09".parse::<Config>(), config(10, 9, 0));

        let pio = |base, irq| Ok(Config::Ns8250Pio(zbi::DcfgSimplePio { base, reserved: 0, irq }));

        assert_eq!("ioport,0x3f8,+4".parse::<Config>(), pio(0x3f8, 4));
        assert_eq!("ioport,0o1770,0b100".parse::<Config>(), pio(0o1770, 0b100));
        assert_eq!("ioport,010,09".parse::<Config>(), pio(10, 9));

        for bad in [
            "ioport,-1,4",
            "ioport,0x3f8,-4",
            "ioport,0X3f8,4",
            "ioport,0x3f8,0x+4",
            "ioport,0x10000000000000000,4",
            "pl011,,2",
            "pl011,abc,2",
            "pl011,0x,2",
            "pl011,-1,2",
            "pl011,-0,2",
            "pl011,++1,2",
            "pl011,0x+1,2",
            "pl011,0X1,2",
            "pl011,1,2,-3",
            "pl011,0x10000000000000000,2",
        ] {
            assert_eq!(bad.parse::<Config>(), Err(ParseConfigError), "expected error for {bad:?}");
        }
    }

    #[test]
    fn parse_special_aliases() {
        assert_eq!("none".parse::<Config>(), Ok(Config::None));
        assert_eq!("legacy".parse::<Config>(), Ok(Config::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG)));
        assert_eq!("qemu".parse::<Config>(), Ok(Config::Pl011(pl011::QEMU_CONFIG)));

        assert_eq!(format!("{}", Config::None), "none");
        assert_eq!(format!("{}", Config::Ns8250Pio(ns8250::LEGACY_PIO_CONFIG)), "ioport,0x3f8,0x4");
        assert_eq!(
            format!("{}", Config::Pl011(pl011::QEMU_CONFIG)),
            format!(
                "pl011,0x9000000,0x21,{:#x}",
                zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED.bits()
                    | zbi::KernelDriverIrqFlags::POLARITY_HIGH.bits()
            )
        );
    }

    #[test]
    fn parse_and_display_all_drivers() {
        let cases: &[(&str, Config)] = &[
            (
                "ns8250,0xa,0xb",
                Config::Ns8250Mmio32(zbi::DcfgSimple { mmio_phys: 0xa, irq: 0xb, flags: 0 }),
            ),
            (
                "mmio,0xa,0xb,0xc",
                Config::Ns8250Mmio32(zbi::DcfgSimple { mmio_phys: 0xa, irq: 0xb, flags: 0xc }),
            ),
            (
                "ns8250-8bit,0x10000000,10",
                Config::Ns8250Mmio8(zbi::DcfgSimple { mmio_phys: 0x1000_0000, irq: 10, flags: 0 }),
            ),
            (
                "pxa,0xd4017000,42,0xa",
                Config::Ns8250Pxa(zbi::DcfgSimple { mmio_phys: 0xd401_7000, irq: 42, flags: 0xa }),
            ),
            (
                "ioport,0x3f8,4",
                Config::Ns8250Pio(zbi::DcfgSimplePio { base: 0x3f8, reserved: 0, irq: 4 }),
            ),
            (
                "dw8250,0x12340000,0x20,0x6",
                Config::Dw8250(zbi::DcfgSimple { mmio_phys: 0x1234_0000, irq: 0x20, flags: 0x6 }),
            ),
            (
                "pl011,0xa,0xb,0xc",
                Config::Pl011(zbi::DcfgSimple { mmio_phys: 0xa, irq: 0xb, flags: 0xc }),
            ),
            (
                "amlogic,0xff803000,225",
                Config::Amlogic(zbi::DcfgSimple { mmio_phys: 0xff80_3000, irq: 225, flags: 0 }),
            ),
            (
                "geni,0x998000,355,0xa",
                Config::Geni(zbi::DcfgSimple { mmio_phys: 0x99_8000, irq: 355, flags: 0xa }),
            ),
            (
                "exynos_usi,0x10870000,100",
                Config::ExynosUsi(zbi::DcfgSimple { mmio_phys: 0x1087_0000, irq: 100, flags: 0 }),
            ),
        ];

        for &(input, expected) in cases {
            let parsed: Config =
                input.parse().unwrap_or_else(|_| panic!("failed to parse {input}"));
            assert_eq!(parsed, expected, "input={input}");
            // Display -> FromStr round-trip must preserve the Config exactly.
            let displayed = format!("{parsed}");
            let reparsed: Config =
                displayed.parse().unwrap_or_else(|_| panic!("failed to reparse {displayed}"));
            assert_eq!(reparsed, expected, "displayed={displayed}");
        }
    }

    #[test]
    fn parse_invalid_inputs() {
        for bad in [
            "",
            "unknown,0x1,2",
            "none,0x1,2",
            "none,",
            "pl011",
            "pl011,0x1",
            "pl011,0x1,2,",
            "pl011,0x1,2,3,4",
            "pl011,0x1,2,garbage",
            "ioport,0x3f8",
            "ioport,0x3f8,4,0",
            "legacy,0x3f8,4",
            "qemu,0x1,2",
        ] {
            assert_eq!(bad.parse::<Config>(), Err(ParseConfigError), "expected error for {bad:?}");
        }
    }

    #[test]
    fn display_zero_omits_hex_prefix() {
        let cfg = Config::Pl011(zbi::DcfgSimple { mmio_phys: 0, irq: 0, flags: 0 });
        assert_eq!(format!("{cfg}"), "pl011,0,0,0");

        let pio = Config::Ns8250Pio(zbi::DcfgSimplePio { base: 0, reserved: 0, irq: 0 });
        assert_eq!(format!("{pio}"), "ioport,0,0");
    }
}
