// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>
#include <vm/vm_object.h>

class IoBufferDispatcher;

enum class IobEndpointId : size_t {
  Ep0 = 0,
  Ep1 = 1,
};

extern "C" {
zx_status_t cpp_io_buffer_dispatcher_create(
    void* holder, size_t endpoint_id, void* shared_state,
    ffi::Uninitialized<KernelHandle<IoBufferDispatcher>>* handle_out);
// Performs the C++ multiple-inheritance upcast from IoBufferDispatcher* to VmObjectChildObserver*.
VmObjectChildObserver* cpp_io_buffer_dispatcher_as_child_observer(IoBufferDispatcher* disp);

void rust_io_buffer_dispatcher_on_zero_child(IoBufferDispatcher* disp);
}  // extern "C"

class IoBufferDispatcher final : public Dispatcher,
                                 public VmObjectChildObserver,
                                 public fbl::Recyclable<IoBufferDispatcher> {
 public:
  explicit IoBufferDispatcher(void* holder, IobEndpointId endpoint_id, void* shared_state);
  ~IoBufferDispatcher() final;

  void OnZeroChild() final { rust_io_buffer_dispatcher_on_zero_child(this); }

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<IoBufferDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  OpaqueStorage<kIoBufferDispatcherStateSize, kIoBufferDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_
