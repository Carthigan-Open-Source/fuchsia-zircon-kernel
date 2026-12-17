// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The generic ARM64 platform: `<platform.h>` entry points and dispatch of the
//! physboot driver handoff.

pub mod dev_init;
pub mod platform;

#[cfg(ktest)]
pub use platform::platform_suspend_off_cpu_refuse_for_testing;
pub use platform::{
    platform_arm_idle_wakeup_timer, platform_disarm_idle_wakeup_timer, platform_early_init,
    platform_get_cpu_state, platform_halt_cpu, platform_init, platform_init_idle_wakeup_timer,
    platform_is_efi_expected, platform_is_idle_state_supported, platform_mp_cpu_unplug,
    platform_mp_prep_cpu_unplug, platform_on_idle_states_updated, platform_panic_start,
    platform_prevm_init, platform_resume_off_cpu, platform_specific_halt, platform_start_cpu,
    platform_supports_cpu_idle, platform_supports_suspend_cpu, platform_supports_suspend_off_cpu,
    platform_supports_suspend_system, platform_suspend_cpu, platform_suspend_off_cpu,
    platform_suspend_system, topology_init,
};
