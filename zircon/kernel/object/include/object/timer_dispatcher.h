// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_TIMER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_TIMER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class TimerDispatcher;

extern "C" {

zx_status_t cpp_timer_dispatcher_create(
    uint32_t options, zx_clock_t clock_id,
    ffi::Uninitialized<KernelHandle<TimerDispatcher>>* handle_out);

void rust_timer_dispatcher_state_init(void* state, void* disp, uint32_t options,
                                      zx_clock_t clock_id);
void rust_timer_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_timer_dispatcher_state_get_lock(const void* state);

}  // extern "C"

class TimerDispatcher final : public Dispatcher, public fbl::Recyclable<TimerDispatcher> {
 public:
  ~TimerDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<TimerDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_timer_dispatcher_create(
      uint32_t options, zx_clock_t clock_id,
      ffi::Uninitialized<KernelHandle<TimerDispatcher>>* handle_out);
  TimerDispatcher(uint32_t options, zx_clock_t clock_id);

  OpaqueStorage<kTimerDispatcherStateSize, kTimerDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_TIMER_DISPATCHER_H_
