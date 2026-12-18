// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_

// Offsets of fields of `Arm64Percpu` (pointed to by `x20`).
// Validated at compile time in `//zircon/kernel/arch/arm64/src/mp.rs`.
// NOLINTBEGIN(modernize-macro-to-enum)
#define PERCPU_CPU_NUM_OFFSET 0
#define PERCPU_HIGH_LEVEL_PERCPU_OFFSET 24
// NOLINTEND(modernize-macro-to-enum)
#define PERCPU_IN_RESTRICTED_MODE 32

#ifndef __ASSEMBLER__

#include <stddef.h>
#include <stdint.h>

#include <kernel/cpu.h>

struct percpu;

// Use the x20 register to always point at the local cpu structure for fast access.
// Mark as volatile so the compiler always emits a read rather than caching across a reschedule.
template <typename T, size_t Offset>
[[gnu::always_inline]] inline T arm64_read_percpu_field() {
  static_assert((Offset & (alignof(T) - 1)) == 0, "Bad offset alignment");
  if constexpr (sizeof(T) == sizeof(uint32_t)) {
    T value;
    __asm__ volatile("ldr %w[val], [x20, %[offset]]" : [val] "=r"(value) : [offset] "Ir"(Offset));
    return value;
  } else {
    static_assert(sizeof(T) == sizeof(uint64_t));
    T value;
    __asm__ volatile("ldr %[val], [x20, %[offset]]" : [val] "=r"(value) : [offset] "Ir"(Offset));
    return value;
  }
}

// Return a pointer to the high-level percpu struct for the calling CPU.
inline struct percpu* arch_get_curr_percpu() {
  return arm64_read_percpu_field<percpu*, PERCPU_HIGH_LEVEL_PERCPU_OFFSET>();
}

inline cpu_num_t arch_curr_cpu_num() {
  return arm64_read_percpu_field<cpu_num_t, PERCPU_CPU_NUM_OFFSET>();
}

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_
