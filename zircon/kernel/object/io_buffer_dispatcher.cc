// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/io_buffer_dispatcher.h"

#include <ktl/byte.h>
#include <object/handle.h>

extern "C" {
void rust_io_buffer_dispatcher_state_init(void* state, void* holder, size_t endpoint_id,
                                          void* shared_state);
void rust_io_buffer_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_io_buffer_dispatcher_state_get_lock(const void* state);
}  // extern "C"

IoBufferDispatcher::IoBufferDispatcher(void* holder, IobEndpointId endpoint_id, void* shared_state)
    : Dispatcher(DispatcherKind::kIoBuffer, 0) {
  DISPATCHER_VERIFY_OFFSET(IoBufferDispatcher, kIoBufferDispatcherStateOffset);
  rust_io_buffer_dispatcher_state_init(&opaque_storage_, holder, static_cast<size_t>(endpoint_id),
                                       shared_state);
}

// A region VmObject invokes this on the |child_observer_| member of an IoBufferDispatcher, so step
// back from that member to the dispatcher that holds it. IoBufferDispatcher is not standard-layout,
// so offsetof needs -Winvalid-offsetof suppressed.
void IoBufferDispatcher::ChildObserver::OnZeroChild() {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  constexpr size_t kOffset = __builtin_offsetof(IoBufferDispatcher, child_observer_);
#pragma GCC diagnostic pop
  auto* disp = reinterpret_cast<IoBufferDispatcher*>(reinterpret_cast<ktl::byte*>(this) - kOffset);
  rust_io_buffer_dispatcher_on_zero_child(disp);
}

IMPLEMENT_DISPATCHER_RUST_STATE(IoBufferDispatcher, rust_io_buffer_dispatcher_state_get_lock,
                                rust_io_buffer_dispatcher_state_destroy)
