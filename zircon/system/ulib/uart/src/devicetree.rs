// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::config::Config;
use crate::{amlogic, dw8250, geni, ns8250, pl011};

const ZERO_DCFG_SIMPLE: zbi::DcfgSimple = zbi::DcfgSimple { mmio_phys: 0, irq: 0, flags: 0 };

/// Minimal set of Devicetree node properties needed to select a UART driver variant.
///
/// The caller (typically a boot shim) decodes `compatible`, `reg-io-width`, and `reg-shift`
/// from the chosen Devicetree node, selects the driver variant with [`Config::from_devicetree`],
/// and then populates the returned configuration's MMIO address and interrupt metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevicetreeProperties<'a> {
    /// Ordered list of `compatible` strings from the Devicetree node (most-specific first).
    pub compatible: &'a [&'a str],
    /// Optional `reg-io-width` property value in bytes.
    pub reg_io_width: Option<u32>,
    /// Optional `reg-shift` property value (log2 register stride).
    pub reg_shift: Option<u32>,
}

impl Config {
    /// Selects a UART driver variant from Devicetree node properties, returning a zeroed
    /// configuration of the matched variant (ready for the boot shim to populate MMIO and IRQ
    /// fields), or `None` if no supported driver matches.
    pub fn from_devicetree(props: &DevicetreeProperties<'_>) -> Option<Self> {
        let is_mmio32 = props.reg_io_width == Some(4) && props.reg_shift == Some(2);
        let is_mmio8 = props.reg_io_width.unwrap_or(1) == 1 && props.reg_shift.unwrap_or(0) == 0;

        for &compat in props.compatible {
            if ns8250::DEVICETREE_COMPATIBLES.contains(&compat) {
                if is_mmio32 {
                    return Some(Self::Ns8250Mmio32(ZERO_DCFG_SIMPLE));
                }
                if is_mmio8 {
                    return Some(Self::Ns8250Mmio8(ZERO_DCFG_SIMPLE));
                }
            } else if ns8250::PXA_DEVICETREE_COMPATIBLES.contains(&compat) {
                return Some(Self::Ns8250Pxa(ZERO_DCFG_SIMPLE));
            } else if dw8250::DEVICETREE_COMPATIBLES.contains(&compat) {
                if is_mmio32 {
                    return Some(Self::Dw8250(ZERO_DCFG_SIMPLE));
                }
            } else if amlogic::DEVICETREE_COMPATIBLES.contains(&compat) {
                return Some(Self::Amlogic(ZERO_DCFG_SIMPLE));
            } else if geni::DEVICETREE_COMPATIBLES.contains(&compat) {
                return Some(Self::Geni(ZERO_DCFG_SIMPLE));
            } else if pl011::DEVICETREE_COMPATIBLES.contains(&compat) {
                return Some(Self::Pl011(ZERO_DCFG_SIMPLE));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_ns8250_mmio8_and_mmio32() {
        let props_default = DevicetreeProperties {
            compatible: &["foo,bar", "ns16550a"],
            reg_io_width: None,
            reg_shift: None,
        };
        assert_eq!(
            Config::from_devicetree(&props_default),
            Some(Config::Ns8250Mmio8(ZERO_DCFG_SIMPLE))
        );

        let props_mmio32 = DevicetreeProperties {
            compatible: &["foo,bar", "ns16550a"],
            reg_io_width: Some(4),
            reg_shift: Some(2),
        };
        assert_eq!(
            Config::from_devicetree(&props_mmio32),
            Some(Config::Ns8250Mmio32(ZERO_DCFG_SIMPLE))
        );

        // Unsupported io-width/shift combination fails to match.
        let props_bad_width = DevicetreeProperties {
            compatible: &["ns16550a"],
            reg_io_width: Some(2),
            reg_shift: Some(1),
        };
        assert_eq!(Config::from_devicetree(&props_bad_width), None);
    }

    #[test]
    fn select_dw8250_requires_mmio32_stride() {
        let compatibles = &["foo,bar", "snps,dw-apb-uart", "goog,goog-dw-apb-uart"];
        let without_stride =
            DevicetreeProperties { compatible: compatibles, reg_io_width: None, reg_shift: None };
        assert_eq!(Config::from_devicetree(&without_stride), None);

        let with_stride = DevicetreeProperties {
            compatible: compatibles,
            reg_io_width: Some(4),
            reg_shift: Some(2),
        };
        assert_eq!(Config::from_devicetree(&with_stride), Some(Config::Dw8250(ZERO_DCFG_SIMPLE)));
    }

    #[test]
    fn select_other_supported_drivers() {
        assert_eq!(
            Config::from_devicetree(&DevicetreeProperties {
                compatible: &["foo", "arm,pl011"],
                reg_io_width: None,
                reg_shift: None,
            }),
            Some(Config::Pl011(ZERO_DCFG_SIMPLE))
        );
        assert_eq!(
            Config::from_devicetree(&DevicetreeProperties {
                compatible: &["foo", "amlogic,meson-gx-uart"],
                reg_io_width: None,
                reg_shift: None,
            }),
            Some(Config::Amlogic(ZERO_DCFG_SIMPLE))
        );
        assert_eq!(
            Config::from_devicetree(&DevicetreeProperties {
                compatible: &["qcom,geni-debug-uart"],
                reg_io_width: None,
                reg_shift: None,
            }),
            Some(Config::Geni(ZERO_DCFG_SIMPLE))
        );
        assert_eq!(
            Config::from_devicetree(&DevicetreeProperties {
                compatible: &["spacemit,pxa-uart"],
                reg_io_width: None,
                reg_shift: None,
            }),
            Some(Config::Ns8250Pxa(ZERO_DCFG_SIMPLE))
        );
        assert_eq!(
            Config::from_devicetree(&DevicetreeProperties {
                compatible: &["unknown,uart"],
                reg_io_width: Some(4),
                reg_shift: Some(2),
            }),
            None
        );
    }
}
