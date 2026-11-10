// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "kernel/owned_wait_queue.h"

#include <ktl/enforce.h>

SchedulerState::EffectiveProfile OwnedWaitQueue::GetEffectiveProfile() const
    TA_NO_THREAD_SAFETY_ANALYSIS {
  SchedulerState::EffectiveProfile ep{};
  rust_owned_wait_queue_get_effective_profile(this, &ep);
  return ep;
}

OwnedWaitQueue::~OwnedWaitQueue() { rust_owned_wait_queue_destroy(this); }

void OwnedWaitQueue::DisownAllQueues(Thread* t) TA_NO_THREAD_SAFETY_ANALYSIS {
  rust_owned_wait_queue_disown_all_queues(t);
}

void OwnedWaitQueue::SetThreadBaseProfileAndPropagate(
    Thread& thread, const SchedulerState::BaseProfile& profile) TA_NO_THREAD_SAFETY_ANALYSIS {
  rust_owned_wait_queue_set_thread_base_profile_and_propagate(&thread, &profile);
}
