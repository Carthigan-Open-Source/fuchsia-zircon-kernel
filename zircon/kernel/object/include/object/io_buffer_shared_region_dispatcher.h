// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_SHARED_REGION_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_SHARED_REGION_DISPATCHER_H_

#include <lib/object-constants.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class VmMapping;
class VmObjectPaged;
class IoBufferSharedRegionDispatcher;

extern "C" {
void cpp_io_buffer_shared_region_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_io_buffer_shared_region_dispatcher_create(
    const fbl::RefPtr<VmObjectPaged>& vmo, const fbl::RefPtr<VmMapping>& mapping, vaddr_t base,
    ffi::Uninitialized<KernelHandle<IoBufferSharedRegionDispatcher>>* handle_out);
}

class IoBufferSharedRegionDispatcher final
    : private fbl::Recyclable<IoBufferSharedRegionDispatcher> {
  DECLARE_DISPATCHER(IoBufferSharedRegionDispatcher)

 public:
  explicit IoBufferSharedRegionDispatcher(const fbl::RefPtr<VmObjectPaged>& vmo,
                                          const fbl::RefPtr<VmMapping>& mapping, vaddr_t base);
  ~IoBufferSharedRegionDispatcher();

 private:
  OpaqueStorage<kIoBufferSharedRegionDispatcherStateSize, kIoBufferSharedRegionDispatcherStateAlign>
      opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_SHARED_REGION_DISPATCHER_H_
