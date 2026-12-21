// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_CURRENT_THREAD_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_CURRENT_THREAD_H_

#include <arch/x86.h>
#include <arch/x86/mp.h>

// Routines to directly access the current thread pointer out of the current
// cpu structure pointed to by gs.

// LINT.IfChange(x86_current_thread)
static inline Thread* arch_get_current_thread() {
  // Read directly from gs, rather than loading a percpu pointer and dereferencing it,
  // so that this is atomic.  Otherwise, we could context switch between the
  // read of percpu from gs and the read of the current_thread pointer, and
  // discover the current thread on a different CPU.
  static_assert((PERCPU_CURRENT_THREAD_OFFSET % alignof(Thread*)) == 0, "Bad offset alignment");
  return reinterpret_cast<Thread*>(  // NOLINT(performance-no-int-to-ptr)
      x86_read_gs_offset64(PERCPU_CURRENT_THREAD_OFFSET));
}
// LINT.ThenChange(//zircon/kernel/arch/x86/src/thread.rs:x86_current_thread)

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_CURRENT_THREAD_H_
