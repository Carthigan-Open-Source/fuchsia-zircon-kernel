// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VM_OBJECT_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VM_OBJECT_DISPATCHER_H_

#include <lib/object-constants.h>
#include <sys/types.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>
#include <vm/stream_size_manager.h>
#include <vm/vm_object.h>

class VmObjectDispatcher;

extern "C" {
zx_status_t cpp_vm_object_dispatcher_create(
    VmObject* raw_vmo, StreamSizeManager* raw_ssm, uint32_t initial_mutability,
    ffi::Uninitialized<KernelHandle<VmObjectDispatcher>>* out_handle);
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE VmObjectChildObserver* cpp_vm_object_dispatcher_as_child_observer(
    VmObjectDispatcher* disp);

void rust_vm_object_dispatcher_state_init(void* state, const VmObjectDispatcher* disp,
                                          VmObject* vmo, StreamSizeManager* ssm,
                                          uint32_t initial_mutability);
void rust_vm_object_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_vm_object_dispatcher_state_get_lock(const void* state);

const fbl::RefPtr<VmObject>* rust_vm_object_dispatcher_get_vmo(const VmObjectDispatcher* disp);
void rust_vm_object_dispatcher_on_zero_child(VmObjectDispatcher* disp);
}

class VmObjectDispatcher final : public Dispatcher,
                                 public VmObjectChildObserver,
                                 public fbl::Recyclable<VmObjectDispatcher> {
 public:
  // LINT.IfChange(InitialMutability)
  enum class InitialMutability : uint32_t {  // NOLINT(performance-enum-size)
    kMutable,
    kImmutable,
  };
  // LINT.ThenChange(//zircon/kernel/object/vm_object_dispatcher.rs:InitialMutability)

  ~VmObjectDispatcher() final;

  // VmObjectChildObserver implementation.
  void OnZeroChild() final { rust_vm_object_dispatcher_on_zero_child(this); }

  const fbl::RefPtr<VmObject>& vmo() const { return *rust_vm_object_dispatcher_get_vmo(this); }

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<VmObjectDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_vm_object_dispatcher_create(
      VmObject* raw_vmo, StreamSizeManager* raw_ssm, uint32_t initial_mutability,
      ffi::Uninitialized<KernelHandle<VmObjectDispatcher>>* out_handle);

  explicit VmObjectDispatcher(fbl::RefPtr<VmObject> vmo,
                              fbl::RefPtr<StreamSizeManager> stream_size_manager,
                              InitialMutability initial_mutability);

  OpaqueStorage<kVmObjectDispatcherStateSize, kVmObjectDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_VM_OBJECT_DISPATCHER_H_
