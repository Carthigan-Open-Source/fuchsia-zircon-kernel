// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_OPS_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_OPS_H_

#include <zircon/compiler.h>

#ifndef __ASSEMBLER__

#include <arch/x86.h>
#include <arch/x86/mp.h>
#include <ktl/atomic.h>

/* override of some routines */
inline void arch_enable_ints() {
  ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
  __asm__ volatile("sti");
}

inline void arch_disable_ints() {
  __asm__ volatile("cli");
  ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
}

inline bool arch_ints_disabled() {
  x86_flags_t state;

  __asm__ volatile(
      "pushfq;"
      "popq %%rax"
      : "=a"(state)::"memory");

  return !(state & (1 << 9));
}

inline uint32_t arch_cpu_features() {
  return 0;  // Use cpuid instead.
}

constexpr uint32_t arch_cpu_sve_features() { return 0; }

extern "C" {
uint32_t arch_dcache_line_size();
uint32_t arch_icache_line_size();
}  // extern "C"

constexpr uint32_t arch_vm_features() { return 0; }

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_OPS_H_
