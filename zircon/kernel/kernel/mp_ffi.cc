// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <assert.h>
#include <zircon/types.h>

#include <kernel/cpu.h>
#include <kernel/mp.h>

#include <ktl/enforce.h>

static_assert(sizeof(mp_ipi_target) == 1, "mp_ipi_target size mismatch");
static_assert(static_cast<uint8_t>(mp_ipi_target::MASK) == 0);
static_assert(static_cast<uint8_t>(mp_ipi_target::ALL) == 1);
static_assert(static_cast<uint8_t>(mp_ipi_target::ALL_BUT_LOCAL) == 2);

extern "C" {

void rust_mp_interrupt(uint8_t target, cpu_mask_t mask);
void rust_mp_sync_exec(uint8_t target, cpu_mask_t mask, mp_sync_task_t task, void* context);
zx_status_t rust_mp_hotplug_cpu_mask(cpu_mask_t mask);
zx_status_t rust_mp_unplug_cpu_mask(cpu_mask_t mask, zx_instant_mono_t deadline);
cpu_mask_t rust_mp_get_online_mask();

}  // extern "C"

void mp_interrupt(mp_ipi_target target, cpu_mask_t mask) {
  rust_mp_interrupt(static_cast<uint8_t>(target), mask);
}

void mp_sync_exec(mp_ipi_target target, cpu_mask_t mask, mp_sync_task_t task, void* context) {
  DEBUG_ASSERT(task != nullptr);
  rust_mp_sync_exec(static_cast<uint8_t>(target), mask, task, context);
}

zx_status_t mp_hotplug_cpu_mask(cpu_mask_t mask) { return rust_mp_hotplug_cpu_mask(mask); }

zx_status_t mp_unplug_cpu_mask(cpu_mask_t mask, zx_instant_mono_t deadline) {
  return rust_mp_unplug_cpu_mask(mask, deadline);
}

cpu_mask_t mp_get_online_mask() { return rust_mp_get_online_mask(); }
