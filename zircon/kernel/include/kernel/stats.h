// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_STATS_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_STATS_H_

#include <sys/types.h>

// per cpu guest statistics
struct guest_stats {
  ulong vm_entries;
  ulong vm_exits;
#if defined(__aarch64__)
  ulong wfi_wfe_instructions;
  ulong instruction_aborts;
  ulong data_aborts;
  ulong system_instructions;
  ulong smc_instructions;
  ulong interrupts;
#elif defined(__x86_64__)
  ulong interrupts;
  ulong interrupt_windows;
  ulong cpuid_instructions;
  ulong hlt_instructions;
  ulong control_register_accesses;
  ulong io_instructions;
  ulong rdmsr_instructions;
  ulong wrmsr_instructions;
  ulong ept_violations;
  ulong xsetbv_instructions;
  ulong pause_instructions;
  ulong vmcall_instructions;
#endif
};

// include after the guest_stats definition above, since it is part of the percpu structure
#include <kernel/percpu.h>

#define GUEST_STATS_INC(name)                                                    \
  do {                                                                           \
    __atomic_fetch_add(&percpu::GetCurrent().gstats.name, 1u, __ATOMIC_RELAXED); \
  } while (0)

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_STATS_H_
