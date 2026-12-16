// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_

#define PERCPU_IN_RESTRICTED_MODE 24

#ifndef __ASSEMBLER__

#include <align.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#include <arch/defines.h>
#include <kernel/cpu.h>
#include <ktl/atomic.h>

struct percpu;

// Per cpu structure, pointed to by a fixed register while in kernel mode.
// Aligned on the maximum architectural cache line to avoid cache
// line sharing between CPUs.
struct alignas(MAX_CACHE_LINE) riscv64_percpu {
  // CPU number.
  cpu_num_t cpu_num;

  // The hart id is used by other components (SBI/PLIC etc...)
  uint32_t hart_id;

  // Whether blocking is disallowed.  See arch_blocking_disallowed().
  uint32_t blocking_disallowed;

  // Number of spinlocks currently held.
  uint32_t num_spinlocks;

  // A pointer providing fast access to the high-level arch-agnostic per-CPU
  // struct.
  percpu* high_level_percpu;

  // Flag to track that we're in restricted mode.
  uint32_t in_restricted_mode;

  // A bitmask of queued ipis for this cpu on its own cache line to avoid
  // aliasing with the rest of the percpu data since this is frequently accessed
  // from external cpus.
  __CPU_ALIGN ktl::atomic<uint32_t> ipi_data;
};
static_assert(offsetof(struct riscv64_percpu, in_restricted_mode) == PERCPU_IN_RESTRICTED_MODE,
              "in_restricted mode is at the wrong offset");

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
#define READ_PERCPU_FIELD(field) \
  (riscv64_read_percpu_field<decltype(riscv64_percpu::field), offsetof(riscv64_percpu, field)>())

template <typename T, size_t Offset>
[[gnu::always_inline]] inline void riscv64_write_percpu_field(T value) {
  static_assert((Offset & (alignof(T) - 1)) == 0, "Bad offset alignment");
  if constexpr (sizeof(T) == sizeof(uint32_t)) {
    __asm__ volatile("sw %0, %1(s11)" : : "r"(value), "I"(Offset));
  } else {
    static_assert(sizeof(T) == sizeof(uint64_t));
    __asm__ volatile("sd %0, %1(s11)" : : "r"(value), "I"(Offset));
  }
}
#define WRITE_PERCPU_FIELD(field, value)                                                         \
  (riscv64_write_percpu_field<decltype(riscv64_percpu::field), offsetof(riscv64_percpu, field)>( \
      value))

// Return a pointer to the high-level percpu struct for the calling CPU.
inline struct percpu* arch_get_curr_percpu() { return READ_PERCPU_FIELD(high_level_percpu); }

inline cpu_num_t arch_curr_cpu_num() { return READ_PERCPU_FIELD(cpu_num); }

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_MP_H_
