// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VCPU_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VCPU_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class GuestDispatcher;
class Vcpu;
class VcpuDispatcher;

extern "C" {
zx_status_t cpp_vcpu_dispatcher_create(
    GuestDispatcher* guest_dispatcher_raw, Vcpu* vcpu_raw,
    ffi::Uninitialized<KernelHandle<VcpuDispatcher>>* handle_out);

void rust_vcpu_dispatcher_state_init(void* state, void* disp, GuestDispatcher* guest_dispatcher,
                                     Vcpu* vcpu);
void rust_vcpu_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_vcpu_dispatcher_state_get_lock(const void* state);
}

class VcpuDispatcher final : public Dispatcher, public fbl::Recyclable<VcpuDispatcher> {
 public:
  ~VcpuDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<VcpuDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_vcpu_dispatcher_create(
      GuestDispatcher* guest_dispatcher_raw, Vcpu* vcpu_raw,
      ffi::Uninitialized<KernelHandle<VcpuDispatcher>>* handle_out);
  // Takes ownership of `vcpu` and of a reference to `guest_dispatcher`, which are owned by the
  // Rust `VcpuDispatcherState`.
  VcpuDispatcher(GuestDispatcher* guest_dispatcher, Vcpu* vcpu);

  OpaqueStorage<kVcpuDispatcherStateSize, kVcpuDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VCPU_DISPATCHER_H_
