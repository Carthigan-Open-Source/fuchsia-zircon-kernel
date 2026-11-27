// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_KTRACE_H_
#define ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_KTRACE_H_

#include <stdint.h>

enum VcpuExit : uint8_t {
  VCPU_UNDERFLOW_MAINTENANCE_INTERRUPT = 0,
  VCPU_PHYSICAL_INTERRUPT = 1,
  VCPU_WFI_INSTRUCTION = 2,
  VCPU_WFE_INSTRUCTION = 3,
  VCPU_SMC_INSTRUCTION = 4,
  VCPU_SYSTEM_INSTRUCTION = 5,
  VCPU_INSTRUCTION_ABORT = 6,
  VCPU_DATA_ABORT = 7,
  VCPU_SERROR_INTERRUPT = 8,
  VCPU_NOT_SUPPORTED = 9,
  VCPU_FAILURE = 10,
};
static_assert(sizeof(VcpuExit) == sizeof(uint8_t));
static_assert(VCPU_FAILURE == 10);

extern "C" {
void rust_ktrace_vcpu_enter();
void rust_ktrace_vcpu_exit(uint8_t exit, uint64_t exit_address);
}

inline void ktrace_vcpu_enter() { rust_ktrace_vcpu_enter(); }

inline void ktrace_vcpu_exit(VcpuExit exit, uint64_t exit_address) {
  rust_ktrace_vcpu_exit(static_cast<uint8_t>(exit), exit_address);
}

#endif  // ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_KTRACE_H_
