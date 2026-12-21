// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::fmt;
use core::ptr::NonNull;

use crate::config::Config;
use crate::driver::{Driver, InterruptResult};
use crate::handoff::Handoff;
use crate::null;

/// Inline static-storage container holding whichever single concrete UART driver is active
/// on the current target architecture.
///
/// The active driver is stored inline rather than behind a heap-allocated trait object
/// (such as `Box<dyn Driver>`) so `#![no_std]` callers (such as early boot before a heap is
/// initialized, or lockless panic paths) can construct and drive the serial console without
/// dynamic allocation.
///
/// `Uart` is a newtype struct over a private enum rather than a public enum so the concrete
/// driver types remain crate-private. Only drivers supported on the compiled `target_arch`
/// are included in the internal enum, keeping binaries free of dead driver code without
/// forcing callers outside this crate to deal with architecture-specific variants or
/// `#[cfg]` gates.
pub struct Uart(Inner);

enum Inner {
    Null(null::Driver),
}

impl Default for Uart {
    fn default() -> Self {
        Self::null()
    }
}

impl fmt::Debug for Uart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Uart").field(&self.handoff()).finish()
    }
}

impl Uart {
    /// Constructs a no-op null UART driver.
    pub const fn null() -> Self {
        Self(Inner::Null(null::Driver))
    }

    /// Constructs a live UART driver from `config` using `mmio_base` as the base virtual
    /// address (required for MMIO configurations; ignored for `Config::None` and x86 PIO),
    /// and executes one-time hardware initialization.
    ///
    /// Returns `None` if `config` is not supported on this `target_arch`, if an MMIO
    /// configuration is given `mmio_base == None`, a pointer misaligned for the driver's access
    /// width, or an address whose byte span wraps `usize`, or if an x86 PIO configuration's
    /// 8-port window overflows 16-bit port space (`base > 0xfff8`).
    ///
    /// Callers are responsible for serializing concurrent hardware register accesses for
    /// functional correctness (for example, via a spinlock in normal runtime).
    ///
    /// # Safety
    ///
    /// - For MMIO configurations: `mmio_base` (when `Some(ptr)` and properly aligned) must have
    ///   provenance over a single contiguous, non-wrapping MMIO mapping covering at least the
    ///   driver's register byte span (`Ns8250Mmio8`: `0x08` bytes, 1-byte access width;
    ///   `Ns8250Mmio32` / `Ns8250Pxa`: `0x20` bytes, 4-byte access width; `Dw8250`: `0x400`
    ///   bytes, 4-byte access width; `Pl011`: `0x48` bytes, 2-byte access width; `Amlogic`:
    ///   `0x14` bytes, 4-byte access width; `Geni`: `0x4000` bytes, 4-byte access width;
    ///   `ExynosUsi`: `0xe0` bytes, 4-byte access width) that remains mapped for the entire
    ///   lifetime of the returned `Uart`. Volatile reads and safe writes (writing any value of
    ///   the driver's access width) across that byte span must never trap or cause undefined
    ///   behavior.
    /// - For x86 PIO configurations: the current execution privilege level must permit `in` and
    ///   `out` across the 8 consecutive I/O ports `base..base + 8` without trapping, and writing
    ///   any `u8` value to those ports cannot cause undefined behavior.
    pub unsafe fn init_with_mmio(config: Config, _mmio_base: Option<NonNull<u8>>) -> Option<Self> {
        match config {
            Config::None => Some(Self(Inner::Null(null::Driver))),
            _ => None,
        }
    }

    /// Reconstructs a live UART driver from `handoff` (produced by an earlier program or boot
    /// stage) using `mmio_base` as the caller's virtual MMIO mapping, **without** re-running
    /// hardware initialization.
    ///
    /// For meaningful serial I/O, `handoff` should describe hardware that has already been
    /// initialized. Callers are responsible for serializing concurrent hardware register
    /// accesses during normal runtime.
    ///
    /// Returns `None` if `handoff` is not supported on this `target_arch`, if an MMIO handoff
    /// is given `mmio_base == None`, a misaligned pointer, or an address whose byte span wraps
    /// `usize`, or if an x86 PIO handoff's 8-port window overflows 16-bit port space.
    ///
    /// # Safety
    ///
    /// Same MMIO and x86 PIO preconditions as [`Self::init_with_mmio`], applied to
    /// `handoff.config()`.
    pub unsafe fn from_handoff(handoff: Handoff, _mmio_base: Option<NonNull<u8>>) -> Option<Self> {
        match handoff {
            Handoff::None => Some(Self(Inner::Null(null::Driver))),
        }
    }

    fn as_driver(&self) -> &(dyn Driver + 'static) {
        match &self.0 {
            Inner::Null(d) => d,
        }
    }

    fn as_driver_mut(&mut self) -> &mut (dyn Driver + 'static) {
        match &mut self.0 {
            Inner::Null(d) => d,
        }
    }
}

impl Driver for Uart {
    fn config(&self) -> Config {
        self.as_driver().config()
    }

    fn handoff(&self) -> Handoff {
        self.as_driver().handoff()
    }

    fn tx_space(&mut self) -> usize {
        self.as_driver_mut().tx_space()
    }

    fn fill_tx_fifo(&mut self, bytes: &[u8]) -> usize {
        self.as_driver_mut().fill_tx_fifo(bytes)
    }

    fn read(&mut self) -> Option<u8> {
        self.as_driver_mut().read()
    }

    fn init_interrupt_pre_unmask(&mut self) {
        self.as_driver_mut().init_interrupt_pre_unmask()
    }

    fn enable_tx_interrupt(&mut self, enable: bool) {
        self.as_driver_mut().enable_tx_interrupt(enable)
    }

    fn enable_rx_interrupt(&mut self, enable: bool) {
        self.as_driver_mut().enable_rx_interrupt(enable)
    }

    fn handle_interrupt(&mut self, rx_buf: &mut [u8]) -> InterruptResult {
        self.as_driver_mut().handle_interrupt(rx_buf)
    }

    fn write_polled(&mut self, bytes: &[u8]) {
        self.as_driver_mut().write_polled(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::format;

    use super::*;

    #[test]
    fn uart_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Uart>();
    }

    #[test]
    fn null_uart_lifecycle_and_driver_impl() {
        fn assert_driver<D: Driver>(d: &mut D) {
            assert_eq!(d.config(), Config::None);
            assert_eq!(d.handoff(), Handoff::None);
            assert_eq!(d.tx_space(), usize::MAX);
            d.init_interrupt_pre_unmask();
            d.write_polled(b"ok\n");
        }

        let mut uart = Uart::default();
        assert_driver(&mut uart);
        assert_eq!(format!("{uart:?}"), "Uart(None)");

        // SAFETY: `Config::None` and `Handoff::None` perform no hardware I/O.
        let init_null = unsafe { Uart::init_with_mmio(Config::None, None) }.unwrap();
        assert_eq!(init_null.config(), Config::None);
        // SAFETY: `Handoff::None` performs no hardware I/O.
        let handoff_null = unsafe { Uart::from_handoff(Handoff::None, None) }.unwrap();
        assert_eq!(handoff_null.handoff(), Handoff::None);
    }
}
