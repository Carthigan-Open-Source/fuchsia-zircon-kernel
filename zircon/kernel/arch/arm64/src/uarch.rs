// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Microarchitecture-specific workarounds and optimizations

use super::feature::arm64_microarch;
use super::mp::read_percpu_field;
use crate::psci::psci_get_version;

/// Returns whether the calling CPU's microarchitecture needs the Spectre V2 mitigation.
pub fn arm64_uarch_needs_spectre_v2_mitigation() -> bool {
    const CORTEX_A57: u32 = arm64_microarch::ARM_CORTEX_A57 as u32;
    const CORTEX_A72: u32 = arm64_microarch::ARM_CORTEX_A72 as u32;
    const CORTEX_A73: u32 = arm64_microarch::ARM_CORTEX_A73 as u32;
    const CORTEX_A75: u32 = arm64_microarch::ARM_CORTEX_A75 as u32;
    const CN99XX: u32 = arm64_microarch::CAVIUM_CN99XX as u32;
    matches!(
        read_percpu_field!(microarch),
        CORTEX_A57 | CORTEX_A72 | CORTEX_A73 | CORTEX_A75 | CN99XX
    )
}

/// Spectre V2 mitigation for the calling CPU: a PSCI call, which firmware on affected cores uses
/// to invalidate the indirect branch predictors.
pub fn arm64_uarch_do_spectre_v2_mitigation() {
    // Certain processors are vulnerable to branch target injection attacks (Spectre V2), where the
    // targets of indirect branches may be controlled by hostile code under speculation. The wrong
    // path speculation may leak secrets via cache side channels.
    //
    // Invalidate indirect branch predictors to guard the kernel by executing a PSCI call
    // TODO(https://fxbug.dev/42108888): Use SMCCC ARCH_WORKAROUND and v1.1 calling convention if
    // available.
    psci_get_version();
}
