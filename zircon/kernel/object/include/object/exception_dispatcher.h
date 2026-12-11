// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_EXCEPTION_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_EXCEPTION_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/syscalls/exception.h>
#include <zircon/types.h>

#include <arch/exception.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/thread_dispatcher.h>

class ExceptionDispatcher;

extern "C" {
ExceptionDispatcher* cpp_exception_dispatcher_create(ThreadDispatcher* thread,
                                                     zx_excp_type_t exception_type,
                                                     const zx_exception_report_t* report,
                                                     const arch_exception_context_t* arch_context);

void rust_exception_dispatcher_state_init(void* state, void* disp, ThreadDispatcher* thread,
                                          zx_excp_type_t exception_type,
                                          const zx_exception_report_t* report,
                                          const arch_exception_context_t* arch_context);
void rust_exception_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_exception_dispatcher_state_get_lock(const void* state);
}

// Zircon channel-based exception handling uses two primary classes,
// ExceptionDispatcher (this file) and Exceptionate (object/exceptionate.rs).
//
// An ExceptionDispatcher represents a single currently-active exception. This
// will be transmitted to registered exception handlers in userspace and
// provides them with exception state and control functionality.
//
// An Exceptionate wraps a channel endpoint to help with sending exceptions to
// userspace. It is a kernel-internal helper class and not exposed to userspace.

class ExceptionDispatcher final : public Dispatcher, public fbl::Recyclable<ExceptionDispatcher> {
 public:
  ~ExceptionDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<ExceptionDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend ExceptionDispatcher* cpp_exception_dispatcher_create(
      ThreadDispatcher* thread, zx_excp_type_t exception_type, const zx_exception_report_t* report,
      const arch_exception_context_t* arch_context);

  ExceptionDispatcher(fbl::RefPtr<ThreadDispatcher> thread, zx_excp_type_t exception_type,
                      const zx_exception_report_t* report,
                      const arch_exception_context_t* arch_context);

  OpaqueStorage<kExceptionDispatcherStateSize, kExceptionDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_EXCEPTION_DISPATCHER_H_
