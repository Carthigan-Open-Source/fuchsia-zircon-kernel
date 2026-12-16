// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/dispatcher.h"

#include <lib/counters.h>

#include <kernel/deferred_deleter.h>
#include <kernel/koid.h>

#include <ktl/enforce.h>

// Counts the number of times a dispatcher has been created and destroyed.
KCOUNTER(dispatcher_create_count, "dispatcher.create")
KCOUNTER(dispatcher_destroy_count, "dispatcher.destroy")

Dispatcher::Dispatcher(DispatcherKind kind, zx_signals_t signals)
    : kind_canary_(kind), koid_(KernelObjectId::Generate()), handle_count_(0u), signals_(signals) {
  static_assert(sizeof(Dispatcher) == kDispatcherSize, "Dispatcher size mismatch");
  static_assert(alignof(Dispatcher) == kDispatcherAlign, "Dispatcher align mismatch");
  static_assert(kDispatcherRefCountOffset == sizeof(void*),
                "Dispatcher ref_count offset must follow vptr");
  static_assert(sizeof(fbl::RefCountedUpgradeable<Dispatcher>) ==
                    kDispatcherKindCanaryOffset - kDispatcherRefCountOffset,
                "Dispatcher ref_count size mismatch");
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, kind_canary_, kDispatcherKindCanaryOffset);
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, koid_, kDispatcherKoidOffset);
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, handle_count_, kDispatcherHandleCountOffset);
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, signals_, kDispatcherSignalsOffset);
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, observers_, kDispatcherObserversOffset);
  DISPATCHER_VERIFY_MEMBER_OFFSET(Dispatcher, delete_node_, kDispatcherDeleteNodeOffset);
  ZX_DEBUG_ASSERT(reinterpret_cast<uintptr_t>(
                      static_cast<const fbl::RefCountedUpgradeable<Dispatcher>*>(this)) -
                      reinterpret_cast<uintptr_t>(this) ==
                  kDispatcherRefCountOffset);

  rust_dispatcher_observers_init(&observers_);
  rust_dispatcher_expose_provenance(this);
  kcounter_add(dispatcher_create_count, 1);
}

Dispatcher::~Dispatcher() {
  rust_dispatcher_observers_destroy(&observers_);
  kcounter_add(dispatcher_destroy_count, 1);
}

// The refcount of this object has reached zero: enqueue self onto the current
// thread's deferred deletion queue to avoid deep destructor recursion on the
// small kernel stack.
void Dispatcher::fbl_recycle() {
  kind_canary_.Assert();

  DeferredDeleter::EnqueueDispatcher(this, &delete_node_);
}
