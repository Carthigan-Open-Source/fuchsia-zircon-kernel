// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_MSI_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_MSI_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

struct MsiAllocation;
class MsiDispatcher;

extern "C" {

zx_status_t cpp_msi_dispatcher_create(MsiAllocation* msi_alloc_raw,
                                      ffi::Uninitialized<KernelHandle<MsiDispatcher>>* handle_out);
void rust_msi_dispatcher_state_init(void* storage, void* dispatcher, MsiAllocation* msi_alloc);
void rust_msi_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_msi_dispatcher_state_get_lock(const void* state);

}  // extern "C"

class MsiDispatcher final : public Dispatcher, public fbl::Recyclable<MsiDispatcher> {
 public:
  ~MsiDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<MsiDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_msi_dispatcher_create(
      MsiAllocation* msi_alloc_raw, ffi::Uninitialized<KernelHandle<MsiDispatcher>>* handle_out);
  explicit MsiDispatcher(MsiAllocation* msi_alloc);

  OpaqueStorage<kMsiDispatcherStateSize, kMsiDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_MSI_DISPATCHER_H_
