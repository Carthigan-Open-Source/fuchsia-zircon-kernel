// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_WAIT_SIGNAL_OBSERVER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_WAIT_SIGNAL_OBSERVER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/signal_observer.h>

class OwnedWaitQueue;

// Helper class for Waiting on the wait_one and wait_many syscalls.
// Delegates business logic to its Rust state stored in opaque_storage_.
class WaitSignalObserver final : public SignalObserver {
 public:
  WaitSignalObserver();
  ~WaitSignalObserver();

  // Reached through SignalObserver's static dispatch; forward to the Rust state.
  void OnMatchImpl(zx_signals_t signals, OwnedWaitQueue* queue_to_own);
  void OnCancelImpl(zx_signals_t signals);

 private:
  WaitSignalObserver(const WaitSignalObserver&) = delete;
  WaitSignalObserver& operator=(const WaitSignalObserver&) = delete;

  OpaqueStorage<kWaitSignalObserverStorageSize, kWaitSignalObserverStorageAlign> opaque_storage_;
};

static_assert(sizeof(WaitSignalObserver) == kWaitSignalObserverSize);
static_assert(alignof(WaitSignalObserver) == kWaitSignalObserverAlign);

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_WAIT_SIGNAL_OBSERVER_H_
