// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/riscv64/handoff.h>`.

use libarch::riscv64::RiscvFeatures;
use stdbind::Optional;

use crate::sys::{zbi_dcfg_riscv_generic_timer_driver_t, zbi_dcfg_riscv_plic_driver_t};

/// This holds (or points to) all riscv64-specific data that is handed off from physboot to the
/// kernel proper at boot time.
#[repr(C)]
pub struct ArchPhysHandoff {
    pub boot_hart_id: u64,

    /// The lowest common denominator of all supported features/extensions across all harts.
    pub cpu_features: RiscvFeatures,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_RISCV_PLIC`) payload.
    pub plic_driver: Optional<zbi_dcfg_riscv_plic_driver_t>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_RISCV_GENERIC_TIMER`) payload.
    pub generic_timer_driver: Optional<zbi_dcfg_riscv_generic_timer_driver_t>,
}
