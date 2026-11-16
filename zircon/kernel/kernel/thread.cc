// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/**
 * @file
 * @brief  Kernel threading
 *
 * This file is the core kernel threading interface.
 */
#include "kernel/thread.h"

#include <assert.h>

#include <lockdep/lockdep.h>
#include <object/thread_dispatcher.h>

#include <ktl/enforce.h>

WaitQueueCollection::ThreadState::~ThreadState() { DEBUG_ASSERT(blocking_wait_queue_ == nullptr); }

// Default constructor/destructor.
Thread::Thread() { rust_thread_callbacks_init(&migrate_fn_, &context_switch_fn_); }

Thread::~Thread() {
  // At this point, the thread must not be on the global thread list or migrate
  // list.
  DEBUG_ASSERT(!thread_list_node_.InContainer());
  DEBUG_ASSERT(!migrate_list_node_.InContainer());

  rust_thread_callbacks_drop(&migrate_fn_, &context_switch_fn_);

  // owned_wait_queues_ is a fbl:: list of unmanaged pointers.  It will debug
  // assert if it is not empty when it destructs; we do not need to do so
  // here.
}

Thread::Thread(ktl::string_view name) {
  rust_thread_callbacks_init(&migrate_fn_, &context_switch_fn_);
  set_name(name);

#if WITH_LOCK_DEP
  lockdep::SystemInitThreadLockState(&lock_state());
#endif
}
