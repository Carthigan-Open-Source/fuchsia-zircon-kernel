// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <assert.h>
#include <lib/zircon-internal/macros.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>

#include <new>

#include <arch/interrupt.h>
#include <kernel/ffi.h>
#include <kernel/scheduler.h>

#include <ktl/enforce.h>

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_scheduler_init(ffi::Uninitialized<Scheduler>* out) {
  static_assert(alignof(ffi::Uninitialized<Scheduler>) >= alignof(Scheduler));
  DEBUG_ASSERT(out != nullptr);
  new (out->GetAddressUnchecked()) Scheduler();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE __attribute__((returns_nonnull, assume_aligned(alignof(MonitoredSpinLock))))
const void*
cpp_scheduler_get_queue_lock(const Scheduler* scheduler) TA_NO_THREAD_SAFETY_ANALYSIS {
  static_assert(alignof(decltype(scheduler->queue_lock_cap())) >= alignof(MonitoredSpinLock));
  DEBUG_ASSERT(scheduler != nullptr);
  return &scheduler->queue_lock_cap();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_scheduler_lock_queue(const Scheduler* sched)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  DEBUG_ASSERT(sched != nullptr);
  sched->queue_lock_.lock().Acquire(SOURCE_TAG);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_scheduler_unlock_queue(const Scheduler* sched)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  DEBUG_ASSERT(sched != nullptr);
  sched->queue_lock_.lock().Release();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE uint64_t cpp_scheduler_lock_queue_irq_save(const Scheduler* sched)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  DEBUG_ASSERT(sched != nullptr);
  interrupt_saved_state_t state;
  sched->queue_lock_.lock().AcquireIrqSave(state, SOURCE_TAG);
  return static_cast<uint64_t>(state);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_scheduler_unlock_queue_irq_restore(
    const Scheduler* sched, uint64_t state) TA_NO_THREAD_SAFETY_ANALYSIS {
  DEBUG_ASSERT(sched != nullptr);
  sched->queue_lock_.lock().ReleaseIrqRestore(static_cast<interrupt_saved_state_t>(state));
}

}  // extern "C"
