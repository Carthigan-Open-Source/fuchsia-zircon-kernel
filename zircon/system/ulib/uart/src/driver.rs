// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::config::Config;
use crate::crlf::for_each_crlf_chunk;
use crate::handoff::Handoff;

/// Pure-data outcome returned by [`Driver::handle_interrupt`].
///
/// The driver performs only register I/O under the caller's lock and reports received bytes,
/// RX backpressure, and TX readiness back to the caller so queue writes and event wakeups
/// happen safely after the UART spinlock is released.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterruptResult {
    /// Number of received bytes written into the prefix `rx_buf[..rx_count]`.
    pub rx_count: usize,
    /// `true` if hardware still had RX data available when `rx_buf` filled, so the driver
    /// disabled the device's RX interrupt to prevent an interrupt storm.
    pub rx_throttled: bool,
    /// `true` if a TX-ready interrupt fired and the driver disabled the device's TX interrupt;
    /// the caller should wake any blocked writer after releasing the UART lock.
    pub tx_ready: bool,
}

/// Uniform runtime interface implemented by every Zircon debug UART driver.
///
/// Drivers perform no internal locking; callers must serialize all `&mut self` accesses.
/// Hardware initialization (`init`) is intentionally excluded from this trait because every
/// live [`crate::Uart`] is constructed either via [`crate::Uart::init_with_mmio`] (which runs
/// hardware init once) or via [`crate::Uart::from_handoff`] (which attaches to
/// already-initialized hardware without resetting FIFOs mid-stream).
pub trait Driver: Send + Sync {
    /// Returns the static boot configuration of this UART.
    fn config(&self) -> Config;

    /// Returns the pointer-free handoff snapshot capturing configuration and any hardware
    /// parameters discovered during initialization.
    fn handoff(&self) -> Handoff;

    /// Returns the number of bytes that can be written immediately to the TX FIFO without
    /// blocking (`0` if the FIFO cannot currently accept more data).
    fn tx_space(&mut self) -> usize;

    /// Writes up to `bytes.len()` bytes into the hardware TX FIFO, returning the number of
    /// bytes accepted. Callers should pass at most [`Self::tx_space`] bytes.
    fn fill_tx_fifo(&mut self, bytes: &[u8]) -> usize;

    /// Performs a single non-blocking polled read of one received byte, if available.
    fn read(&mut self) -> Option<u8>;

    /// Performs device-side interrupt setup that must run before unmasking the interrupt
    /// controller line.
    ///
    /// Callers must acquire the UART lock, call [`Self::init_interrupt_pre_unmask`], release the
    /// lock, and only then unmask the interrupt controller line so the UART lock is never held
    /// across interrupt-controller locks.
    fn init_interrupt_pre_unmask(&mut self) {}

    /// Enables or disables the device's TX-ready interrupt.
    fn enable_tx_interrupt(&mut self, enable: bool);

    /// Enables or disables the device's RX-available interrupt.
    fn enable_rx_interrupt(&mut self, enable: bool);

    /// Services a hardware interrupt, draining available RX bytes into `rx_buf` and handling
    /// TX-ready / error conditions.
    fn handle_interrupt(&mut self, rx_buf: &mut [u8]) -> InterruptResult;

    /// Writes `bytes` synchronously using polled waiting (`libarch::r#yield`), translating
    /// `\n` to `\r\n`.
    ///
    /// Intended for single-threaded early boot and lockless panic paths where no spinlock needs
    /// to be released while spinning.
    fn write_polled(&mut self, bytes: &[u8]) {
        for_each_crlf_chunk(bytes, |mut chunk| {
            while !chunk.is_empty() {
                let space = self.tx_space();
                if space == 0 {
                    libarch::r#yield();
                    continue;
                }
                let to_write = chunk.len().min(space);
                let written = self.fill_tx_fifo(&chunk[..to_write]);
                chunk = &chunk[written..];
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    struct FakeTxDriver {
        space_schedule: Vec<usize>,
        schedule_idx: usize,
        written: Vec<u8>,
    }

    impl Driver for FakeTxDriver {
        fn config(&self) -> Config {
            Config::None
        }
        fn handoff(&self) -> Handoff {
            Handoff::None
        }
        fn tx_space(&mut self) -> usize {
            if self.schedule_idx < self.space_schedule.len() {
                let s = self.space_schedule[self.schedule_idx];
                self.schedule_idx += 1;
                s
            } else {
                4
            }
        }
        fn fill_tx_fifo(&mut self, bytes: &[u8]) -> usize {
            self.written.extend_from_slice(bytes);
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

    #[test]
    fn write_polled_handles_zero_space_and_crlf() {
        let mut drv = FakeTxDriver {
            space_schedule: Vec::from([0, 2, 0, 3, 1, 10]),
            schedule_idx: 0,
            written: Vec::new(),
        };
        let dyn_drv: &mut dyn Driver = &mut drv;
        dyn_drv.write_polled(b"hi\n42");
        assert_eq!(drv.written, b"hi\r\n42");
    }
}
