// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class IommuDispatcher;

extern "C" {
zx_status_t cpp_iommu_dispatcher_create(
    const void* iommu, ffi::Uninitialized<KernelHandle<IommuDispatcher>>* handle_out);

void rust_iommu_dispatcher_state_init(void* state, const IommuDispatcher* disp, const void* iommu);
void rust_iommu_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_iommu_dispatcher_state_get_lock(const void* state);
}

class IommuDispatcher final : public Dispatcher, public fbl::Recyclable<IommuDispatcher> {
 public:
  ~IommuDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<IommuDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_iommu_dispatcher_create(
      const void* iommu, ffi::Uninitialized<KernelHandle<IommuDispatcher>>* handle_out);

  explicit IommuDispatcher(const void* iommu);
  DISALLOW_COPY_ASSIGN_AND_MOVE(IommuDispatcher);

  OpaqueStorage<kIommuDispatcherStateSize, kIommuDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IOMMU_DISPATCHER_H_
