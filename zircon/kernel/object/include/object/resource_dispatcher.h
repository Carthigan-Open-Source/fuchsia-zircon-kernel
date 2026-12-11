// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_RESOURCE_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_RESOURCE_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/syscalls/resource.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class ResourceDispatcher;

extern "C" {
zx_status_t cpp_resource_dispatcher_create(
    zx_rsrc_kind_t kind, uint64_t base, size_t size, uint32_t flags, const char* name,
    size_t name_size, void* storage, void* region,
    ffi::Uninitialized<KernelHandle<ResourceDispatcher>>* handle_out);
void rust_resource_dispatcher_state_init(void* state, void* disp, zx_rsrc_kind_t kind,
                                         uint64_t base, size_t size, uint32_t flags,
                                         const char* name, size_t name_size, void* storage,
                                         void* region);
void rust_resource_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_resource_dispatcher_state_get_lock(const void* state);
}  // extern "C"

class ResourceDispatcher final : public Dispatcher, public fbl::Recyclable<ResourceDispatcher> {
 public:
  ~ResourceDispatcher() override;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<ResourceDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_resource_dispatcher_create(
      zx_rsrc_kind_t, uint64_t, size_t, uint32_t, const char*, size_t, void*, void*,
      ffi::Uninitialized<KernelHandle<ResourceDispatcher>>*);
  ResourceDispatcher(zx_rsrc_kind_t kind, uint64_t base, size_t size, uint32_t flags,
                     const char* name, size_t name_size, void* storage, void* region);

  OpaqueStorage<kResourceDispatcherStateSize, kResourceDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_RESOURCE_DISPATCHER_H_
