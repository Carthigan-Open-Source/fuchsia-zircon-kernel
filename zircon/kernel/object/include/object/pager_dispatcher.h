// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PAGER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PAGER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class PagerDispatcher;

extern "C" {
zx_status_t cpp_pager_dispatcher_create(
    ffi::Uninitialized<KernelHandle<PagerDispatcher>>* handle_out);

void rust_pager_dispatcher_state_init(void* state, const PagerDispatcher* disp);
void rust_pager_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_pager_dispatcher_state_get_lock(const void* state);
}

class PagerDispatcher final : public Dispatcher, public fbl::Recyclable<PagerDispatcher> {
 public:
  ~PagerDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<PagerDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_pager_dispatcher_create(
      ffi::Uninitialized<KernelHandle<PagerDispatcher>>* handle_out);

  explicit PagerDispatcher();
  DISALLOW_COPY_ASSIGN_AND_MOVE(PagerDispatcher);

  OpaqueStorage<kPagerDispatcherStateSize, kPagerDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PAGER_DISPATCHER_H_
