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
void cpp_vcpu_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_vcpu_dispatcher_create(
    GuestDispatcher* guest_dispatcher_raw, Vcpu* vcpu_raw,
    ffi::Uninitialized<KernelHandle<VcpuDispatcher>>* handle_out);

void rust_vcpu_dispatcher_state_init(void* state, void* disp, GuestDispatcher* guest_dispatcher,
                                     Vcpu* vcpu);
void rust_vcpu_dispatcher_state_destroy(void* state);
}

class VcpuDispatcher final : private fbl::Recyclable<VcpuDispatcher> {
  DECLARE_DISPATCHER(VcpuDispatcher)

 public:
  ~VcpuDispatcher();

 private:
  friend zx_status_t cpp_vcpu_dispatcher_create(
      GuestDispatcher* guest_dispatcher_raw, Vcpu* vcpu_raw,
      ffi::Uninitialized<KernelHandle<VcpuDispatcher>>* handle_out);
  // Takes ownership of `vcpu` and of a reference to `guest_dispatcher`, which are owned by the
  // Rust `VcpuDispatcherState`.
  VcpuDispatcher(GuestDispatcher* guest_dispatcher, Vcpu* vcpu);

  OpaqueStorage<kVcpuDispatcherStateSize, kVcpuDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VCPU_DISPATCHER_H_
