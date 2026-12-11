// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_LOG_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_LOG_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class LogDispatcher;

extern "C" {
// Allocates the C++ LogDispatcher instance. Implemented in C++ (log_dispatcher_ffi.cc)
// and called by Rust during LogDispatcher::create.
zx_status_t cpp_log_dispatcher_create(uint32_t flags,
                                      ffi::Uninitialized<KernelHandle<LogDispatcher>>* handle_out);
}

class LogDispatcher final : public Dispatcher, public fbl::Recyclable<LogDispatcher> {
 public:
  ~LogDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<LogDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_log_dispatcher_create(uint32_t,
                                               ffi::Uninitialized<KernelHandle<LogDispatcher>>*);
  explicit LogDispatcher(uint32_t flags);

  OpaqueStorage<kLogDispatcherStateSize, kLogDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_LOG_DISPATCHER_H_
