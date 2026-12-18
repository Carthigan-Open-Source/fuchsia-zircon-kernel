// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_CURRENT_THREAD_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_CURRENT_THREAD_H_

#include <stddef.h>

#include <arch/arch_thread.h>
#include <ktl/byte.h>

// Routines to directly access the current thread pointer out of the current
// CPU structure pointed the tp register.

// NOTE: must be included after the definition of Thread due to the offsetof
// applied in the following routines.

// LINT.IfChange(riscv64_current_thread)
// Use the cpu local thread context pointer to store current_thread.
static inline Thread* arch_get_current_thread() {
  ktl::byte* tp = static_cast<ktl::byte*>(__builtin_thread_pointer());

  // The Thread structure isn't standard layout, but it's "POD enough"
  // for us to rely on computing this member offset via offsetof.
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  tp -= offsetof(Thread, arch_) + ARCH_THREAD_TP_OFFSET;
#pragma GCC diagnostic pop

  return reinterpret_cast<Thread*>(tp);
}
// LINT.ThenChange(//zircon/kernel/arch/riscv64/src/thread.rs:riscv64_current_thread)

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_CURRENT_THREAD_H_
