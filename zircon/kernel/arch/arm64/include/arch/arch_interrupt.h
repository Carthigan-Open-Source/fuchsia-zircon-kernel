// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_INTERRUPT_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_INTERRUPT_H_

#include <stdint.h>
#include <zircon/compiler.h>

#include <ktl/atomic.h>

// Implementation of arm64 specific routines to disable and reenable
// local interrupts on the current cpu.

using interrupt_saved_state_t = bool;

__WARN_UNUSED_RESULT
static inline interrupt_saved_state_t arch_interrupt_save() {
  uint64_t state;
  __asm__ volatile("mrs %0, daif" : "=r"(state));
  // Check DAIF.I (bit 7): 0 means IRQs are currently enabled.
  if ((state & (uint64_t{1} << 7u)) == 0) {
    // Set both I and A bits to prevent arbitrary nesting of IRQ and SError.
    __asm__ volatile("msr daifset, #6" ::: "memory");
    ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
    return true;
  }
  return false;
}

static inline void arch_interrupt_restore(interrupt_saved_state_t old_state) {
  if (old_state) {
    ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
    // Clear both I and A bits to unmask IRQ and SError, matching arch_interrupt_save.
    __asm__ volatile("msr daifclr, #6" ::: "memory");
  }
}

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_INTERRUPT_H_
