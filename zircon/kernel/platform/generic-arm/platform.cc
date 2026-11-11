// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/zx/result.h>
#include <platform.h>
#include <zircon/boot/crash-reason.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <dev/power.h>
#include <kernel/cpu.h>

#include <ktl/enforce.h>

extern "C" {

// The Rust platform's entry points, behind the C++-linkage declarations of <platform.h>.

void rust_platform_early_init();
void rust_platform_prevm_init();
void rust_platform_init();
void rust_platform_panic_start(bool halt_others);
void rust_platform_halt_cpu() __NO_RETURN;
bool rust_platform_supports_suspend_cpu();
zx_status_t rust_platform_suspend_cpu(bool allow_domain);
bool rust_platform_supports_suspend_system();
zx_status_t rust_platform_suspend_system();
zx_status_t rust_platform_get_cpu_state(cpu_num_t cpu_id, power_cpu_state* out_state);
void rust_platform_specific_halt(platform_halt_action suggested_action,
                                 zircon_crash_reason_t reason, bool halt_on_panic) __NO_RETURN;

}  // extern "C"

void platform_early_init() { rust_platform_early_init(); }

void platform_prevm_init() { rust_platform_prevm_init(); }

void platform_init() { rust_platform_init(); }

void platform_panic_start(PanicStartHaltOtherCpus option) {
  rust_platform_panic_start(option == PanicStartHaltOtherCpus::Yes);
}

void platform_halt_cpu() { rust_platform_halt_cpu(); }

bool platform_supports_suspend_cpu() { return rust_platform_supports_suspend_cpu(); }

zx_status_t platform_suspend_cpu(PlatformAllowDomainPowerDown allow_domain) {
  return rust_platform_suspend_cpu(allow_domain == PlatformAllowDomainPowerDown::Yes);
}

bool platform_supports_suspend_system() { return rust_platform_supports_suspend_system(); }

zx_status_t platform_suspend_system() { return rust_platform_suspend_system(); }

zx::result<power_cpu_state> platform_get_cpu_state(cpu_num_t cpu_id) {
  power_cpu_state state{};
  if (zx_status_t status = rust_platform_get_cpu_state(cpu_id, &state); status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(state);
}

void platform_specific_halt(platform_halt_action suggested_action, zircon_crash_reason_t reason,
                            bool halt_on_panic) {
  rust_platform_specific_halt(suggested_action, reason, halt_on_panic);
}
