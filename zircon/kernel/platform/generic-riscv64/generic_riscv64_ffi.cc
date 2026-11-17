// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "generic_riscv64_ffi.h"

#include <lib/system-topology.h>

#include <dev/init.h>
#include <kernel/cpu_distance_map.h>
#include <kernel/topology.h>
#include <ktl/optional.h>
#include <phys/handoff/handoff.h>

#include <ktl/enforce.h>

// <dev/init.h>

void PlatformDriverHandoffEarly(const ArchPhysHandoff& arch_handoff) {
  ktl::optional plic = arch_handoff.plic_driver.to_std();
  ktl::optional timer = arch_handoff.generic_timer_driver.to_std();
  rust_platform_driver_handoff_early(plic ? &*plic : nullptr, timer ? &*timer : nullptr);
}

void PlatformDriverHandoffPostVm(const ArchPhysHandoff& arch_handoff) {
  ktl::optional plic = arch_handoff.plic_driver.to_std();
  rust_platform_driver_handoff_post_vm(plic ? &*plic : nullptr);
}

void PlatformDriverHandoffLate(const ArchPhysHandoff& arch_handoff) {
  ktl::optional plic = arch_handoff.plic_driver.to_std();
  rust_platform_driver_handoff_late(plic ? &*plic : nullptr);
}

// Entry points that stay in C++: their signatures or callees have no Rust
// counterpart yet.

void topology_init() {
  // Setup the CPU distance map with the already initialized topology.
  const auto processor_count =
      static_cast<uint>(system_topology::GetSystemTopology().processor_count());
  CpuDistanceMap::Initialize(processor_count, [](cpu_num_t from_id, cpu_num_t to_id) { return 0; });

  const CpuDistanceMap::Distance kDistanceThreshold = 2u;
  CpuDistanceMap::Get().set_distance_threshold(kDistanceThreshold);

  CpuDistanceMap::Get().Dump();
}
