// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SOCKET_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SOCKET_DISPATCHER_H_

#include <lib/object-constants.h>
#include <stdint.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class SocketDispatcher;

extern "C" {
void cpp_socket_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_socket_dispatcher_create(
    void* holder, uint32_t flags, ffi::Uninitialized<KernelHandle<SocketDispatcher>>* handle_out);
}  // extern "C"

class SocketDispatcher final : private fbl::Recyclable<SocketDispatcher> {
  DECLARE_DISPATCHER(SocketDispatcher)

 public:
  SocketDispatcher(void* holder, uint32_t flags);
  ~SocketDispatcher();

 private:
  OpaqueStorage<kSocketDispatcherStateSize, kSocketDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SOCKET_DISPATCHER_H_
