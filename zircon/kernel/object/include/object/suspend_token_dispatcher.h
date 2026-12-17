// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SUSPEND_TOKEN_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SUSPEND_TOKEN_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class SuspendTokenDispatcher;
extern "C" {
void cpp_suspend_token_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_suspend_token_dispatcher_create(
    ffi::Uninitialized<KernelHandle<SuspendTokenDispatcher>>* handle_out);
void rust_suspend_token_dispatcher_state_init(void* state, void* disp);
void rust_suspend_token_dispatcher_state_destroy(void* state);
}

class SuspendTokenDispatcher final : private fbl::Recyclable<SuspendTokenDispatcher> {
  DECLARE_DISPATCHER(SuspendTokenDispatcher)

 public:
  ~SuspendTokenDispatcher();

 private:
  friend zx_status_t cpp_suspend_token_dispatcher_create(
      ffi::Uninitialized<KernelHandle<SuspendTokenDispatcher>>*);
  SuspendTokenDispatcher();

  OpaqueStorage<kSuspendTokenDispatcherStateSize, kSuspendTokenDispatcherStateAlign>
      opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SUSPEND_TOKEN_DISPATCHER_H_
