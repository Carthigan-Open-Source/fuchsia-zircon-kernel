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
zx_status_t cpp_suspend_token_dispatcher_create(
    ffi::Uninitialized<KernelHandle<SuspendTokenDispatcher>>* handle_out);
void rust_suspend_token_dispatcher_state_init(void* state, void* disp);
void rust_suspend_token_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_suspend_token_dispatcher_state_get_lock(const void* state);
}

class SuspendTokenDispatcher final : public Dispatcher,
                                     public fbl::Recyclable<SuspendTokenDispatcher> {
 public:
  ~SuspendTokenDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<SuspendTokenDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_suspend_token_dispatcher_create(
      ffi::Uninitialized<KernelHandle<SuspendTokenDispatcher>>*);
  SuspendTokenDispatcher();

  OpaqueStorage<kSuspendTokenDispatcherStateSize, kSuspendTokenDispatcherStateAlign>
      opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SUSPEND_TOKEN_DISPATCHER_H_
