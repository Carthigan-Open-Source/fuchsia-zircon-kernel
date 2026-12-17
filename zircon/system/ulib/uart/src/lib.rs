// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal `#![no_std]` debug serial console (UART) driver library for Zircon.

#![no_std]

#[cfg(test)]
extern crate std;

mod acpi;
pub mod all;
pub mod amlogic;
mod config;
mod devicetree;
pub mod dw8250;
pub mod exynos_usi;
pub mod geni;
pub mod ns8250;
pub mod null;
mod parse;
pub mod pl011;

pub use config::{AddressRange, Config};
pub use devicetree::DevicetreeProperties;
pub use parse::ParseConfigError;
