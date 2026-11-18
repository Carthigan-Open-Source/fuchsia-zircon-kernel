// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_

#include <stdio.h>
#include <zircon/types.h>

#include <kernel/cpu.h>

struct arm64_dap_processor_state;

extern "C" {

// Implemented in Rust (arch.rs); backs ArchIdlePowerThread::EnterIdleState().
void arch_enter_idle_state();

bool cpp_arm64_dap_is_enabled();
zx_status_t cpp_arm64_dap_read_processor_state(cpu_num_t victim, arm64_dap_processor_state* state);
void cpp_arm64_dap_processor_state_dump(const arm64_dap_processor_state* state, FILE* fp);

}  // extern "C"

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_
