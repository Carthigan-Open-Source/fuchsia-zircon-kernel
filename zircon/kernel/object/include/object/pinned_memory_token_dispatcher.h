// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PINNED_MEMORY_TOKEN_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PINNED_MEMORY_TOKEN_DISPATCHER_H_

#include <lib/object-constants.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class BusTransactionInitiatorDispatcher;
class PinnedMemoryTokenDispatcher;

extern "C" {
void cpp_pinned_memory_token_dispatcher_delete(Dispatcher* disp);
zx_status_t cpp_pinned_memory_token_dispatcher_create(
    const void* bti, ffi::Uninitialized<KernelHandle<PinnedMemoryTokenDispatcher>>* handle_out);

void rust_pinned_memory_token_dispatcher_state_init(void* state,
                                                    const PinnedMemoryTokenDispatcher* disp,
                                                    const void* bti);
void rust_pinned_memory_token_dispatcher_state_destroy(void* state);
}

class PinnedMemoryTokenDispatcher final : private fbl::Recyclable<PinnedMemoryTokenDispatcher> {
  DECLARE_DISPATCHER(PinnedMemoryTokenDispatcher)

 public:
  ~PinnedMemoryTokenDispatcher();

 private:
  friend zx_status_t cpp_pinned_memory_token_dispatcher_create(
      const void* bti, ffi::Uninitialized<KernelHandle<PinnedMemoryTokenDispatcher>>* handle_out);

  explicit PinnedMemoryTokenDispatcher(const void* bti);
  DISALLOW_COPY_ASSIGN_AND_MOVE(PinnedMemoryTokenDispatcher);

  OpaqueStorage<kPinnedMemoryTokenDispatcherStateSize, kPinnedMemoryTokenDispatcherStateAlign>
      opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PINNED_MEMORY_TOKEN_DISPATCHER_H_
