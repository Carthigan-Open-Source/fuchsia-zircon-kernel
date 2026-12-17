// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_COUNTER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_COUNTER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class CounterDispatcher;

extern "C" {
void cpp_counter_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_counter_dispatcher_create(
    ffi::Uninitialized<KernelHandle<CounterDispatcher>>* handle_out);
}

class CounterDispatcher final : private fbl::Recyclable<CounterDispatcher> {
  DECLARE_DISPATCHER(CounterDispatcher)

 public:
  ~CounterDispatcher();

 private:
  friend zx_status_t cpp_counter_dispatcher_create(
      ffi::Uninitialized<KernelHandle<CounterDispatcher>>*);
  CounterDispatcher();

  OpaqueStorage<kCounterDispatcherStateSize, kCounterDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_COUNTER_DISPATCHER_H_
