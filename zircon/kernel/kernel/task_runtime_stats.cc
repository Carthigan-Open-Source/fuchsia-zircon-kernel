// Copyright 2021 The Fuchsia Authors
// Copyright (c) 2008-2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "kernel/task_runtime_stats.h"

#include <lib/affine/ratio.h>
#include <stddef.h>

#include <platform/timer.h>

// Keep in sync with `TaskRuntimeStats`, `ThreadStats`, and `ReadResult` in task_runtime_stats.rs.
static_assert(sizeof(TaskRuntimeStats) == 32);
static_assert(alignof(TaskRuntimeStats) == 8);
static_assert(offsetof(TaskRuntimeStats, cpu_ticks) == 0);
static_assert(offsetof(TaskRuntimeStats, queue_ticks) == 8);
static_assert(offsetof(TaskRuntimeStats, page_fault_ticks) == 16);
static_assert(offsetof(TaskRuntimeStats, lock_contention_ticks) == 24);

static_assert(sizeof(ThreadRuntimeStats::ThreadStats) == 32);
static_assert(alignof(ThreadRuntimeStats::ThreadStats) == 8);
static_assert(offsetof(ThreadRuntimeStats::ThreadStats, total_running_ticks) == 0);
static_assert(offsetof(ThreadRuntimeStats::ThreadStats, total_ready_ticks) == 8);
static_assert(offsetof(ThreadRuntimeStats::ThreadStats, state_change_ticks) == 16);
static_assert(offsetof(ThreadRuntimeStats::ThreadStats, current_state) == 24);

static_assert(sizeof(ThreadRuntimeStats::ReadResult) == 40);
static_assert(alignof(ThreadRuntimeStats::ReadResult) == 8);
static_assert(offsetof(ThreadRuntimeStats::ReadResult, stats) == 0);
static_assert(offsetof(ThreadRuntimeStats::ReadResult, now) == 32);

TaskRuntimeStats::operator zx_info_task_runtime_t() const {
  const affine::Ratio ticks_to_time = timer_get_ticks_to_time_ratio();
  return {.cpu_time = ticks_to_time.Scale(cpu_ticks),
          .queue_time = ticks_to_time.Scale(queue_ticks),
          .page_fault_time = ticks_to_time.Scale(page_fault_ticks),
          .lock_contention_time = ticks_to_time.Scale(lock_contention_ticks)};
}
