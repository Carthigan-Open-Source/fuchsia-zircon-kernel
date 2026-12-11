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

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class BusTransactionInitiatorDispatcher;

extern "C" {
zx_status_t cpp_bus_transaction_initiator_dispatcher_create(
    const void* bti,
    ffi::Uninitialized<KernelHandle<BusTransactionInitiatorDispatcher>>* handle_out);

void rust_bus_transaction_initiator_dispatcher_state_init(
    void* state, const BusTransactionInitiatorDispatcher* disp, const void* bti);
void rust_bus_transaction_initiator_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_bus_transaction_initiator_dispatcher_state_get_lock(const void* state);
}

class BusTransactionInitiatorDispatcher final
    : public Dispatcher,
      public fbl::Recyclable<BusTransactionInitiatorDispatcher> {
 public:
  ~BusTransactionInitiatorDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<BusTransactionInitiatorDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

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
