// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/power-management/power-level-controller.h>

#ifdef UNITTESTS_ENABLED
#include <lib/power-management/power-state.h>
#include <lib/zx/result.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/alloc_checker.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>

namespace power_management {
struct RustFakePowerLevelController;
}  // namespace power_management

extern "C" {

// TODO(alexlegg): Remove these test-only FFI shims once `PowerDomain` and `PowerLevelController`
// migrate to Rust.
void rust_fake_power_level_controller_release(
    const power_management::RustFakePowerLevelController* controller);
zx_status_t rust_fake_power_level_controller_post(
    const power_management::RustFakePowerLevelController* controller,
    const power_management::PowerLevelUpdateRequest* request, uint32_t* out_cpu_mask);
uint64_t rust_fake_power_level_controller_id(
    const power_management::RustFakePowerLevelController* controller);
power_management::PowerLevelController* cpp_power_level_controller_create_fake_for_test(
    const power_management::RustFakePowerLevelController* inner);

}  // extern "C"

namespace {

using power_management::ControlInterface;
using power_management::PowerLevelController;
using power_management::PowerLevelUpdateRequest;
using power_management::RustFakePowerLevelController;

class FakePowerLevelControllerBridge final : public PowerLevelController {
 public:
  static fbl::RefPtr<PowerLevelController> Create(const RustFakePowerLevelController* inner) {
    fbl::AllocChecker ac;
    fbl::RefPtr<PowerLevelController> bridge =
        fbl::MakeRefCountedChecked<FakePowerLevelControllerBridge>(&ac, inner);
    if (!ac.check()) {
      rust_fake_power_level_controller_release(inner);
      return nullptr;
    }
    return bridge;
  }

  explicit FakePowerLevelControllerBridge(const RustFakePowerLevelController* inner)
      : PowerLevelController(ControlInterface::kCpuDriver), inner_{inner} {}

  ~FakePowerLevelControllerBridge() final { rust_fake_power_level_controller_release(inner_); }

  zx::result<uint32_t> Post(const PowerLevelUpdateRequest& request) final {
    uint32_t cpu_mask = 0;
    const zx_status_t status = rust_fake_power_level_controller_post(inner_, &request, &cpu_mask);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(cpu_mask);
  }

  uint64_t id() const final { return rust_fake_power_level_controller_id(inner_); }

 private:
  const RustFakePowerLevelController* const inner_;
};

}  // namespace

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE power_management::PowerLevelController*
cpp_power_level_controller_create_fake_for_test(
    const power_management::RustFakePowerLevelController* inner) {
  fbl::RefPtr<PowerLevelController> bridge = FakePowerLevelControllerBridge::Create(inner);
  return fbl::ExportToRawPtr(&bridge);
}

}  // extern "C"
#endif  // UNITTESTS_ENABLED
