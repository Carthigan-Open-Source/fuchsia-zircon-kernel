// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class IommuDispatcher;

extern "C" {
void cpp_iommu_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_iommu_dispatcher_create(
    const void* iommu, ffi::Uninitialized<KernelHandle<IommuDispatcher>>* handle_out);

void rust_iommu_dispatcher_state_init(void* state, const IommuDispatcher* disp, const void* iommu);
void rust_iommu_dispatcher_state_destroy(void* state);
}

class IommuDispatcher final : private fbl::Recyclable<IommuDispatcher> {
  DECLARE_DISPATCHER(IommuDispatcher)

 public:
  ~IommuDispatcher();

 private:
  friend zx_status_t cpp_iommu_dispatcher_create(
      const void* iommu, ffi::Uninitialized<KernelHandle<IommuDispatcher>>* handle_out);

  explicit IommuDispatcher(const void* iommu);
  DISALLOW_COPY_ASSIGN_AND_MOVE(IommuDispatcher);

  OpaqueStorage<kIommuDispatcherStateSize, kIommuDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_
