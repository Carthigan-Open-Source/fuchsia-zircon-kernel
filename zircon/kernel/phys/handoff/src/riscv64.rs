// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/riscv64/handoff.h>`.

use libarch::riscv64::RiscvFeatures;
use stdbind::Optional;

use crate::bindings;

/// This holds (or points to) all riscv64-specific data that is handed off from physboot to the
/// kernel proper at boot time.
#[repr(C)]
pub struct ArchHandoff {
    pub boot_hart_id: u64,

    /// The lowest common denominator of all supported features/extensions across all harts.
    pub cpu_features: RiscvFeatures,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_RISCV_PLIC`) payload.
    pub plic_driver: Optional<zbi::DcfgRiscvPlicDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_RISCV_GENERIC_TIMER`) payload.
    pub generic_timer_driver: Optional<zbi::DcfgRiscvGenericTimerDriver>,
}

check_cpp_layout!(struct ArchHandoff as bindings::ArchPhysHandoff {
    boot_hart_id,
    cpu_features,
    plic_driver,
    generic_timer_driver,
});
