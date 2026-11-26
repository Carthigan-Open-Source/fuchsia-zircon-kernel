// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/power-management/pdev-power-level-controller.h>
#include <lib/power-management/power-state.h>
#include <stddef.h>

#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>

namespace power_management {

static_assert(sizeof(ControlInterface) == 8);
static_assert(alignof(ControlInterface) == 8);
static_assert(static_cast<uint64_t>(ControlInterface::kCpuDriver) == 0);
static_assert(static_cast<uint64_t>(ControlInterface::kArmPsci) == 1);
static_assert(static_cast<uint64_t>(ControlInterface::kArmWfi) == 2);
static_assert(static_cast<uint64_t>(ControlInterface::kRiscvSbi) == 3);
static_assert(static_cast<uint64_t>(ControlInterface::kRiscvWfi) == 4);

static_assert(sizeof(PowerLevelUpdateRequest) == 32);
static_assert(alignof(PowerLevelUpdateRequest) == 8);
static_assert(offsetof(PowerLevelUpdateRequest, domain_id) == 0);
static_assert(offsetof(PowerLevelUpdateRequest, target_id) == 4);
static_assert(offsetof(PowerLevelUpdateRequest, control) == 8);
static_assert(offsetof(PowerLevelUpdateRequest, control_argument) == 16);
static_assert(offsetof(PowerLevelUpdateRequest, options) == 24);

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE zx_status_t
cpp_pdev_power_level_controller_get(uint32_t domain_id, PowerLevelController** out_controller) {
  auto result = PDevPowerLevelController::Get(domain_id);
  if (result.is_ok()) {
    fbl::RefPtr<PowerLevelController> base = ktl::move(result.value());
    *out_controller = fbl::ExportToRawPtr(&base);
    return ZX_OK;
  }
  return result.status_value();
}

}  // extern "C"

}  // namespace power_management
