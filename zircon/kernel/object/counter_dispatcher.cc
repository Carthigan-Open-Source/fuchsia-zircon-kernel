// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/counter_dispatcher.h"

#include <ktl/enforce.h>

extern "C" {
void rust_counter_dispatcher_state_init(void* state, void* disp);
void rust_counter_dispatcher_state_destroy(void* state);
}  // extern "C"

CounterDispatcher::CounterDispatcher()
    : dispatcher_storage_(DispatcherKind::kCounter, ZX_COUNTER_NON_POSITIVE) {
  DISPATCHER_VERIFY_OFFSET(CounterDispatcher, kCounterDispatcherStateOffset);
  rust_counter_dispatcher_state_init(&opaque_storage_, this);
}

IMPLEMENT_DISPATCHER_RUST_STATE(CounterDispatcher, rust_counter_dispatcher_state_destroy)

IMPLEMENT_DISPATCHER_DELETE(CounterDispatcher, cpp_counter_dispatcher_delete)
