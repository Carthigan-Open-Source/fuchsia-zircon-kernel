// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <fbl/macros.h>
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
// Returns the VmObjectChildObserver embedded in |disp|, which forwards OnZeroChild() to |disp|.
VmObjectChildObserver* cpp_io_buffer_dispatcher_as_child_observer(IoBufferDispatcher* disp);

void rust_io_buffer_dispatcher_on_zero_child(IoBufferDispatcher* disp);
}  // extern "C"

class IoBufferDispatcher final : public Dispatcher, public fbl::Recyclable<IoBufferDispatcher> {
 public:
  explicit IoBufferDispatcher(void* holder, IobEndpointId endpoint_id, void* shared_state);
  ~IoBufferDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<IoBufferDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend VmObjectChildObserver* cpp_io_buffer_dispatcher_as_child_observer(
      IoBufferDispatcher* disp);

  // Receives the zero-children notifications of the region VmObjects for the IoBufferDispatcher
  // that holds it. This is a member rather than a second base class so that the Dispatcher base is
  // at offset 0 of every IoBufferDispatcher whether or not Dispatcher itself has virtual functions.
  class ChildObserver final : public VmObjectChildObserver {
   public:
    ChildObserver() = default;
    DISALLOW_COPY_ASSIGN_AND_MOVE(ChildObserver);

    void OnZeroChild() final;
  };

  OpaqueStorage<kIoBufferDispatcherStateSize, kIoBufferDispatcherStateAlign> opaque_storage_;
  // Follows |opaque_storage_| so that the Rust state directly follows the Dispatcher base, as it
  // does in the dispatchers that have no observer.
  ChildObserver child_observer_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_IO_BUFFER_DISPATCHER_H_
