// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod crashlog;
pub mod debug;
pub mod efi;
pub mod efi_bootbyte;
pub mod efi_crashlog;
mod efi_ffi;
#[cfg(ktest)]
mod efi_test;
pub mod halt_helper;
pub mod halt_token;
pub mod mapped_crashlog;
pub mod power;
pub mod timer;

#[cfg(target_arch = "aarch64")]
pub use crate::generic_arm::platform_is_efi_expected;
#[cfg(target_arch = "riscv64")]
pub use crate::generic_riscv64::platform_is_efi_expected;
#[cfg(target_arch = "x86_64")]
pub use crate::platform_pc::platform_is_efi_expected;
pub use efi_bootbyte::efi_bootbyte_set_reason;
pub use halt_token::HaltToken;
