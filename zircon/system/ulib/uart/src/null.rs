// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Null (bit-bucket) UART driver and configuration constants.

use crate::config::Config;
use crate::driver::{Driver as UartDriver, InterruptResult};
use crate::handoff::Handoff;

/// Canonical driver configuration name used in `kernel.serial=none`.
pub const NAME: &str = "none";

/// Bit-bucket no-op UART driver selected by `kernel.serial=none` or as the unconfigured default.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Driver;

impl UartDriver for Driver {
    fn config(&self) -> Config {
        Config::None
    }

    fn handoff(&self) -> Handoff {
        Handoff::None
    }

    fn tx_space(&mut self) -> usize {
        usize::MAX
    }

    fn fill_tx_fifo(&mut self, bytes: &[u8]) -> usize {
        bytes.len()
    }

    fn read(&mut self) -> Option<u8> {
        None
    }

    fn enable_tx_interrupt(&mut self, _enable: bool) {}

    fn enable_rx_interrupt(&mut self, _enable: bool) {}

    fn handle_interrupt(&mut self, _rx_buf: &mut [u8]) -> InterruptResult {
        InterruptResult::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_driver_is_noop_bit_bucket() {
        let mut drv = Driver;
        assert_eq!(drv.config(), Config::None);
        assert_eq!(drv.handoff(), Handoff::None);
        assert_eq!(drv.tx_space(), usize::MAX);
        assert_eq!(drv.fill_tx_fifo(b"hello"), 5);
        assert_eq!(drv.read(), None);

        drv.init_interrupt_pre_unmask();

        drv.enable_tx_interrupt(true);
        drv.enable_rx_interrupt(true);
        let mut rx = [0u8; 8];
        assert_eq!(drv.handle_interrupt(&mut rx), InterruptResult::default());
    }
}
