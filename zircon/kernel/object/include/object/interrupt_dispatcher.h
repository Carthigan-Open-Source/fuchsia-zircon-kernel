// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_INTERRUPT_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_INTERRUPT_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>

class InterruptDispatcher;

extern "C" {

InterruptDispatcher* cpp_interrupt_dispatcher_create(uint32_t flags, uint32_t options);

void rust_interrupt_dispatcher_state_init(void* state, const InterruptDispatcher* disp,
                                          uint32_t flags, uint32_t options);
void rust_interrupt_dispatcher_teardown(const InterruptDispatcher* disp);
void rust_interrupt_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_interrupt_dispatcher_state_get_lock(const void* state);

}  // extern "C"

class InterruptDispatcher final : public Dispatcher, public fbl::Recyclable<InterruptDispatcher> {
 public:
  ~InterruptDispatcher() final;
  InterruptDispatcher& operator=(const InterruptDispatcher&) = delete;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<InterruptDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend InterruptDispatcher* cpp_interrupt_dispatcher_create(uint32_t flags, uint32_t options);

  InterruptDispatcher(uint32_t flags, uint32_t options);

  OpaqueStorage<kInterruptDispatcherStateSize, kInterruptDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_INTERRUPT_DISPATCHER_H_
