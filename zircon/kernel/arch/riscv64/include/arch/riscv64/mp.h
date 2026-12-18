// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_

// Offsets of fields of `Riscv64Percpu` (pointed to by `s11`).
// Validated at compile time in `//zircon/kernel/arch/riscv64/src/mp.rs`.
// NOLINTBEGIN(modernize-macro-to-enum)
#define PERCPU_CPU_NUM_OFFSET 0
#define PERCPU_HIGH_LEVEL_PERCPU_OFFSET 16
// NOLINTEND(modernize-macro-to-enum)
#define PERCPU_IN_RESTRICTED_MODE 24

#ifndef __ASSEMBLER__

#include <stddef.h>
#include <stdint.h>

#include <kernel/cpu.h>

struct percpu;

// Mark as volatile to force a read of the field to make sure the compiler
// always emits a read when asked and does not cache a copy between, since a
// reschedule could move execution to another CPU.
template <typename T, size_t Offset>
[[gnu::always_inline]] inline T riscv64_read_percpu_field() {
  static_assert((Offset & (alignof(T) - 1)) == 0, "Bad offset alignment");
  if constexpr (sizeof(T) == sizeof(uint32_t)) {
    T value;
    __asm__ volatile("lwu %0, %1(s11)" : "=r"(value) : "I"(Offset));
    return value;
  } else {
    static_assert(sizeof(T) == sizeof(uint64_t));
    T value;
    __asm__ volatile("ld %0, %1(s11)" : "=r"(value) : "I"(Offset));
    return value;
  }
}

// Return a pointer to the high-level percpu struct for the calling CPU.
inline struct percpu* arch_get_curr_percpu() {
  return riscv64_read_percpu_field<percpu*, PERCPU_HIGH_LEVEL_PERCPU_OFFSET>();
}

inline cpu_num_t arch_curr_cpu_num() {
  return riscv64_read_percpu_field<cpu_num_t, PERCPU_CPU_NUM_OFFSET>();
}

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_
