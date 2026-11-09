// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_TASK_RUNTIME_TIMERS_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_TASK_RUNTIME_TIMERS_H_

#include <platform.h>

#include <kernel/thread.h>

class ContentionTimer;
class PageFaultTimer;

extern "C" {
void rust_contention_timer_destroy(ContentionTimer* timer);
void rust_page_fault_timer_destroy(PageFaultTimer* timer);
}

class ContentionTimer {
 public:
  ContentionTimer(Thread* current_thread, zx_instant_mono_ticks_t start_ticks)
      : current_thread_(current_thread), start_ticks_(start_ticks) {}

  ContentionTimer(const ContentionTimer&) = delete;
  ContentionTimer(ContentionTimer&&) = delete;
  ContentionTimer& operator=(const ContentionTimer&) = delete;
  ContentionTimer& operator=(ContentionTimer&&) = delete;

  ~ContentionTimer() { rust_contention_timer_destroy(this); }

 private:
  // Rust reads these members in place through `rust_contention_timer_destroy`, so their order and
  // types must match the `#[repr(C)]` `ContentionTimer` in
  // `zircon/kernel/kernel/task_runtime_timers.rs`.
  [[maybe_unused]] Thread* const current_thread_;
  [[maybe_unused]] const zx_instant_mono_ticks_t start_ticks_;
};
static_assert(sizeof(ContentionTimer) == 16 && alignof(ContentionTimer) == 8);

class PageFaultTimer {
 public:
  PageFaultTimer(Thread* current_thread, zx_instant_mono_ticks_t start_ticks)
      : current_thread_(current_thread), start_ticks_(start_ticks) {}

  PageFaultTimer(const PageFaultTimer&) = delete;
  PageFaultTimer(PageFaultTimer&&) = delete;
  PageFaultTimer& operator=(const PageFaultTimer&) = delete;
  PageFaultTimer& operator=(PageFaultTimer&&) = delete;

  ~PageFaultTimer() { rust_page_fault_timer_destroy(this); }

 private:
  // Rust reads these members in place through `rust_page_fault_timer_destroy`, so their order and
  // types must match the `#[repr(C)]` `PageFaultTimer` in
  // `zircon/kernel/kernel/task_runtime_timers.rs`.
  [[maybe_unused]] Thread* const current_thread_;
  [[maybe_unused]] const zx_instant_mono_ticks_t start_ticks_;
};
static_assert(sizeof(PageFaultTimer) == 16 && alignof(PageFaultTimer) == 8);

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_TASK_RUNTIME_TIMERS_H_
