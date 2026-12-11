// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_GUEST_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_GUEST_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class Guest;
class GuestDispatcher;

extern "C" {
zx_status_t cpp_guest_dispatcher_create(
    Guest* guest_raw, ffi::Uninitialized<KernelHandle<GuestDispatcher>>* guest_handle_out);

void rust_guest_dispatcher_state_init(void* state, void* disp, Guest* guest);
void rust_guest_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_guest_dispatcher_state_get_lock(const void* state);
}

class GuestDispatcher final : public Dispatcher, public fbl::Recyclable<GuestDispatcher> {
 public:
  ~GuestDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<GuestDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_guest_dispatcher_create(
      Guest* guest_raw, ffi::Uninitialized<KernelHandle<GuestDispatcher>>* guest_handle_out);
  // Passes ownership of `guest` to the Rust `GuestDispatcherState`.
  explicit GuestDispatcher(Guest* guest);

  OpaqueStorage<kGuestDispatcherStateSize, kGuestDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_GUEST_DISPATCHER_H_
