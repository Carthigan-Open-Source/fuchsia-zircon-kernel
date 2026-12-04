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

DECLARE_PEERED_DISPATCHER_RUST_PROTOS(SocketDispatcher, rust_socket_dispatcher)

extern "C" {
zx_status_t cpp_socket_dispatcher_create(
    void* holder, uint32_t flags, ffi::Uninitialized<KernelHandle<SocketDispatcher>>* handle_out);
}  // extern "C"

class SocketDispatcher final : public Dispatcher, public fbl::Recyclable<SocketDispatcher> {
 public:
  SocketDispatcher(void* holder, uint32_t flags);
  ~SocketDispatcher() final;

  DECLARE_PEERED_DISPATCHER_RUST_METHODS(rust_socket_dispatcher, true)

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<SocketDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  OpaqueStorage<kSocketDispatcherStateSize, kSocketDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SOCKET_DISPATCHER_H_
