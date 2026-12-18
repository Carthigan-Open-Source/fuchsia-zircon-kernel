// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_

// Offsets into `X86Percpu` (pointed to by `gs:` in the kernel), used by assembly and C++.
// Validated at compile time in `//zircon/kernel/arch/x86/src/mp.rs`.
#define PERCPU_CURRENT_THREAD_OFFSET 0x8
//      ZX_TLS_STACK_GUARD_OFFSET      0x10
//      ZX_TLS_UNSAFE_SP_OFFSET        0x18
#define PERCPU_SAVED_USER_SP_OFFSET 0x20
#define PERCPU_IN_RESTRICTED_MODE 0x28
#define PERCPU_GPF_RETURN_OFFSET 0x50
#define PERCPU_CPU_NUM_OFFSET 0x58
#define PERCPU_HIGH_LEVEL_PERCPU_OFFSET 0x68
#define PERCPU_DEFAULT_TSS_OFFSET 0x70
#define PERCPU_INTERRUPT_STACKS_NMI_OFFSET 0x20e0

// offset of default_tss.rsp0
#define PERCPU_KERNEL_SP_OFFSET (PERCPU_DEFAULT_TSS_OFFSET + 4)

#define INTERRUPT_STACK_SIZE (4096)

#ifndef __ASSEMBLER__

#include <stddef.h>
#include <stdint.h>

#include <arch/x86.h>
#include <kernel/cpu.h>

struct percpu;

template <typename T, size_t Offset>
[[gnu::always_inline]] inline T x86_read_percpu_field() {
  static_assert((Offset & (alignof(T) - 1)) == 0, "Bad offset alignment");
  if constexpr (sizeof(T) == sizeof(uint32_t)) {
    return reinterpret_cast<T>(x86_read_gs_offset32(Offset));
  } else {
    static_assert(sizeof(T) == sizeof(uint64_t));
    return reinterpret_cast<T>(x86_read_gs_offset64(Offset));
  }
}

// Return a pointer to the high-level percpu struct for the calling CPU.
inline percpu* arch_get_curr_percpu() {
  return x86_read_percpu_field<percpu*, PERCPU_HIGH_LEVEL_PERCPU_OFFSET>();
}

inline cpu_num_t arch_curr_cpu_num() {
  return x86_read_percpu_field<cpu_num_t, PERCPU_CPU_NUM_OFFSET>();
}

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_
