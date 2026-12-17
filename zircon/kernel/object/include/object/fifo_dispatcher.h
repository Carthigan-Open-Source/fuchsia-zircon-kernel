// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_FIFO_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_FIFO_DISPATCHER_H_

#include <lib/object-constants.h>
#include <stdint.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class FifoDispatcher;

extern "C" {
void cpp_fifo_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_fifo_dispatcher_create(
    void* holder, uint32_t count, uint32_t elem_size, void* data,
    ffi::Uninitialized<KernelHandle<FifoDispatcher>>* handle_out);
}  // extern "C"

class FifoDispatcher final : private fbl::Recyclable<FifoDispatcher> {
  DECLARE_DISPATCHER(FifoDispatcher)

 public:
  FifoDispatcher(void* holder, uint32_t count, uint32_t elem_size, void* data);
  ~FifoDispatcher();

 private:
  OpaqueStorage<kFifoDispatcherStateSize, kFifoDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_FIFO_DISPATCHER_H_
