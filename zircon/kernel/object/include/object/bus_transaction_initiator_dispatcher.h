// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_BUS_TRANSACTION_INITIATOR_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_BUS_TRANSACTION_INITIATOR_DISPATCHER_H_

#include <lib/object-constants.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class BusTransactionInitiatorDispatcher;

extern "C" {
void cpp_bus_transaction_initiator_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_bus_transaction_initiator_dispatcher_create(
    const void* bti,
    ffi::Uninitialized<KernelHandle<BusTransactionInitiatorDispatcher>>* handle_out);

void rust_bus_transaction_initiator_dispatcher_state_init(
    void* state, const BusTransactionInitiatorDispatcher* disp, const void* bti);
void rust_bus_transaction_initiator_dispatcher_state_destroy(void* state);
}

class BusTransactionInitiatorDispatcher final
    : private fbl::Recyclable<BusTransactionInitiatorDispatcher> {
  DECLARE_DISPATCHER(BusTransactionInitiatorDispatcher)

 public:
  ~BusTransactionInitiatorDispatcher();

 private:
  friend zx_status_t cpp_bus_transaction_initiator_dispatcher_create(
      const void* bti,
      ffi::Uninitialized<KernelHandle<BusTransactionInitiatorDispatcher>>* handle_out);

  explicit BusTransactionInitiatorDispatcher(const void* bti);
  DISALLOW_COPY_ASSIGN_AND_MOVE(BusTransactionInitiatorDispatcher);

  OpaqueStorage<kBusTransactionInitiatorDispatcherStateSize,
                kBusTransactionInitiatorDispatcherStateAlign>
      opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_BUS_TRANSACTION_INITIATOR_DISPATCHER_H_
