// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_CLOCK_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_CLOCK_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class ClockDispatcher;
class VmObjectPaged;

extern "C" {
zx_status_t cpp_clock_dispatcher_create(
    uint64_t options, zx_time_t backstop_time, VmObjectPaged* vmo,
    ffi::Uninitialized<KernelHandle<ClockDispatcher>>* handle_out);

void rust_clock_dispatcher_state_init(void* state, const ClockDispatcher& disp, uint64_t options,
                                      zx_time_t backstop_time, VmObjectPaged* vmo);
void rust_clock_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_clock_dispatcher_state_get_lock(const void* state);
}  // extern "C"

class ClockDispatcher final : public Dispatcher, public fbl::Recyclable<ClockDispatcher> {
 public:
  // Ownership of the caller's reference to `vmo` transfers to the dispatcher only on success. If
  // the allocation fails, the caller still owns it and releases it.
  static zx_status_t Create(uint64_t options, zx_time_t backstop_time, VmObjectPaged* vmo,
                            ffi::Uninitialized<KernelHandle<ClockDispatcher>>* handle_out);

  ~ClockDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<ClockDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  ClockDispatcher(uint64_t options, zx_time_t backstop_time, VmObjectPaged* vmo);

  OpaqueStorage<kClockDispatcherStateSize, kClockDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_CLOCK_DISPATCHER_H_
