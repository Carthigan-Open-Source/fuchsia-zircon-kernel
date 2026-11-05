// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "lib/power-management/energy-model.h"

#include <zircon/errors.h>
// TODO(https://fxbug.dev/415033686): Stop using `syscalls-next.h` on host.
#define FUCHSIA_UNSUPPORTED_ALLOW_SYSCALLS_NEXT_ON_HOST
#include <zircon/syscalls-next.h>
#undef FUCHSIA_UNSUPPORTED_ALLOW_SYSCALLS_NEXT_ON_HOST
#include <zircon/types.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <utility>

#include <fbl/alloc_checker.h>
#include <fbl/array.h>
#include <fbl/ref_ptr.h>

#ifdef _KERNEL
#include <debug.h>
#include <lib/boot-options/boot-options.h>
#include <lib/power-management/pdev-power-level-controller.h>

#include <kernel/ffi.h>
#include <kernel/scheduler.h>
#else
#ifndef FFI_ALWAYS_INLINE
#ifdef __clang__
#define FFI_ALWAYS_INLINE [[gnu::always_inline]]
#else
#define FFI_ALWAYS_INLINE
#endif
#endif
#endif

#ifdef _KERNEL
namespace power_management {

zx::result<PowerDomainSet> PowerDomainSet::Create(
    std::span<const power_domain_config_ffi> domain_configs) {
  if (domain_configs.empty()) {
    return zx::ok(PowerDomainSet{});
  }
  if (domain_configs.size() > kMaxPowerDomains) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }

  // Validate configs and find system-wide max processing rate across all domains.
  uint64_t max_system_processing_rate = 0;
  for (const auto& config : domain_configs) {
    if (!config.levels && config.level_count > 0) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    if (config.cpu_mask == 0) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    for (size_t j = 0; j < config.level_count; ++j) {
      max_system_processing_rate =
          std::max(max_system_processing_rate, config.levels[j].processing_rate);
    }
  }
  if (max_system_processing_rate == 0) {
    max_system_processing_rate = 1;
  }

  std::array<fbl::RefPtr<PowerDomain>, kMaxPowerDomains> domain_array;

  for (size_t i = 0; i < domain_configs.size(); ++i) {
    const auto& config = domain_configs[i];

    fbl::AllocChecker ac;
    auto levels = fbl::MakeArray<ProcessorPowerLevel>(&ac, config.level_count);
    if (!ac.check()) {
      dprintf(CRITICAL, "POWER: Failed to allocate power levels array for domain %u\n",
              config.domain_id);
      return zx::error(ZX_ERR_NO_MEMORY);
    }

    for (size_t j = 0; j < config.level_count; ++j) {
      const auto& ffi_level = config.levels[j];
      levels[j] = {
          .options = ffi_level.options,
          .processing_rate = ffi_level.processing_rate,
          .power_coefficient_nw = ffi_level.power_coefficient_nw,
          .control_interface = (ffi_level.control_interface == 0) ? ControlInterface::kArmWfi
                                                                  : ControlInterface::kCpuDriver,
          .control_argument = ffi_level.control_argument,
          .diagnostic_name = ffi_level.diagnostic_name ? ffi_level.diagnostic_name : "",
      };
    }

    auto energy_model_result =
        EnergyModel::Create(ktl::span<const ProcessorPowerLevel>(levels.data(), levels.size()), {},
                            max_system_processing_rate);
    if (energy_model_result.is_error()) {
      dprintf(CRITICAL, "POWER: Failed to create energy model for domain %u: %d\n",
              config.domain_id, energy_model_result.status_value());
      return energy_model_result.take_error();
    }

    auto controller_result = PDevPowerLevelController::Get(config.domain_id);
    if (controller_result.is_error()) {
      dprintf(CRITICAL, "POWER: Failed to get PDevPowerLevelController for domain %u: %d\n",
              config.domain_id, controller_result.status_value());
      return controller_result.take_error();
    }

    auto domain = fbl::MakeRefCountedChecked<PowerDomain>(
        &ac, config.domain_id, static_cast<cpu_mask_t>(config.cpu_mask),
        std::move(energy_model_result).value(), std::move(controller_result).value());
    if (!ac.check()) {
      dprintf(CRITICAL, "POWER: Failed to allocate PowerDomain for domain %u\n", config.domain_id);
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    domain->SetSchedulerControlEnabled(true);

    domain_array[i] = std::move(domain);
  }

  return Create(
      std::span<const fbl::RefPtr<PowerDomain>>{domain_array.data(), domain_configs.size()});
}

}  // namespace power_management

extern "C" zx_status_t cpp_power_management_register_domains(const power_domain_config_ffi* domains,
                                                             size_t domain_count) {
  if (!domains && domain_count > 0) {
    return ZX_ERR_INVALID_ARGS;
  }

  auto domain_set_result = power_management::PowerDomainSet::Create(
      ktl::span<const power_domain_config_ffi>{domains, domain_count});
  if (domain_set_result.is_error()) {
    dprintf(CRITICAL, "POWER: Failed to create PowerDomainSet: %d\n",
            domain_set_result.status_value());
    return domain_set_result.status_value();
  }

  Scheduler::SetPowerDomainSet(std::move(domain_set_result).value());
  dprintf(INFO, "POWER: Registered power domains in scheduler\n");
  return ZX_OK;
}

extern "C" zx_status_t cpp_power_management_set_rate_limits(uint64_t cpu_mask_in, uint64_t min_rate,
                                                            uint64_t max_rate) {
  cpu_mask_t cpu_mask = static_cast<cpu_mask_t>(cpu_mask_in);
  const size_t cpu_count = std::popcount(cpu_mask);
  if (cpu_count == 0) {
    return ZX_OK;
  }

  fbl::AllocChecker checker;
  fbl::Array<zx_cpu_perf_limit_t> limits = fbl::MakeArray<zx_cpu_perf_limit_t>(&checker, cpu_count);
  if (!checker.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  for (size_t i = 0; i < cpu_count; i++) {
    const cpu_num_t cpu = remove_cpu_from_mask(cpu_mask);
    DEBUG_ASSERT(cpu != INVALID_CPU);
    limits[i] = {
        .logical_cpu_number = cpu,
        .limit_type = ZX_CPU_PERF_LIMIT_TYPE_RATE,
        .min = min_rate,
        .max = max_rate,
    };
  }
  DEBUG_ASSERT(cpu_mask == 0);

  Scheduler::UpdateProcessingLimits(ktl::span{limits.data(), limits.size()});
  return ZX_OK;
}

extern "C" bool cpp_power_management_boot_boost_enabled() {
  const BootOptions* boot_options = BootOptions::Get();
  return boot_options ? boot_options->power_boot_boost : true;
}
#else
namespace power_management {
zx::result<PowerDomainSet> PowerDomainSet::Create(
    std::span<const power_domain_config_ffi> domain_configs) {
  return zx::error(ZX_ERR_NOT_SUPPORTED);
}
}  // namespace power_management

extern "C" zx_status_t cpp_power_management_register_domains(const power_domain_config_ffi* domains,
                                                             size_t domain_count) {
  return ZX_ERR_NOT_SUPPORTED;
}

extern "C" zx_status_t cpp_power_management_set_rate_limits(uint64_t cpu_mask, uint64_t min_rate,
                                                            uint64_t max_rate) {
  return ZX_ERR_NOT_SUPPORTED;
}

extern "C" bool cpp_power_management_boot_boost_enabled() { return true; }
#endif

static_assert(sizeof(fbl::RefPtr<power_management::PowerDomain>) == 8);
static_assert(alignof(fbl::RefPtr<power_management::PowerDomain>) == 8);
static_assert(sizeof(power_management::PowerDomainSet) == 32);
static_assert(alignof(power_management::PowerDomainSet) == 8);

static_assert(sizeof(std::atomic<int64_t>) == sizeof(int64_t));
static_assert(alignof(std::atomic<int64_t>) == alignof(int64_t));
static_assert(std::atomic<int64_t>::is_always_lock_free);

static_assert(!std::is_polymorphic_v<power_management::PowerDomain>);

__BEGIN_CDECLS

void cpp_power_domain_recycle(power_management::PowerDomain* ptr) {
  ZX_DEBUG_ASSERT(static_cast<const void*>(
                      static_cast<const fbl::RefCounted<power_management::PowerDomain>*>(ptr)) ==
                  static_cast<const void*>(ptr));
  delete ptr;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE uint32_t cpp_power_domain_id(const power_management::PowerDomain* domain) {
  return domain->id();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE uint64_t cpp_power_domain_cpus(const power_management::PowerDomain* domain) {
  return domain->cpus();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const power_management::EnergyModel* cpp_power_domain_model(
    const power_management::PowerDomain* domain) {
  return &domain->model();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const power_management::PowerLevelController* cpp_power_domain_controller(
    const power_management::PowerDomain* domain) {
  return domain->controller().get();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_power_domain_scheduler_control_enabled(
    const power_management::PowerDomain* domain) {
  return domain->scheduler_control_enabled();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const std::atomic<int64_t>* cpp_power_domain_total_normalized_utilization_ptr(
    const power_management::PowerDomain* domain) {
  return &domain->total_normalized_utilization_;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_power_level_controller_is_serving(
    const power_management::PowerLevelController* controller) {
  return controller->is_serving();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE power_management::ControlInterface cpp_power_level_controller_control_interface(
    const power_management::PowerLevelController* controller) {
  return controller->control_interface();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE zx_status_t cpp_power_level_controller_get_current_power_level(
    const power_management::PowerLevelController* controller, uint32_t domain_id,
    uint64_t* out_level) {
  const zx::result<uint64_t> result = controller->GetCurrentPowerLevel(domain_id);
  if (result.is_ok()) {
    *out_level = result.value();
  }
  return result.status_value();
}

__END_CDECLS
