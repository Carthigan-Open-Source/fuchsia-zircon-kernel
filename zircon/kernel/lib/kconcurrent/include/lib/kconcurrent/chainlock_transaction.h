// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_TRANSACTION_H_
#define ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_TRANSACTION_H_

#include <assert.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/zircon-internal/thread_annotations.h>

#include <arch/ops.h>
#include <kernel/cpu.h>
#include <kernel/percpu.h>
#include <ktl/atomic.h>
#include <ktl/functional.h>
#include <platform/timer.h>

// Implementations of the methods and member types of ChainLockTransaction declared in
// lib/kconcurrent/chainlock.h. This separation avoids circular dependencies with kernel/percpu.h
// (which includes kernel/thread.h, a user of the types declared in chainlock.h).

// While not strictly necessary, the constructor and destructor are defined inline here to make it
// easy to add trace instrumentation as needed.
inline ChainLockTransaction::ChainLockTransaction(CallsiteInfo callsite_info)
    : Base{callsite_info} {}

inline ChainLockTransaction::~ChainLockTransaction() {}

static_assert(ktl::atomic_ref<void*>::is_always_lock_free);

inline ChainLockTransaction* ChainLockTransaction::Active() {
  DEBUG_ASSERT(arch_ints_disabled());
  // `ktl::memory_order_relaxed` suffices because `active_cl_transaction` is only accessed on the
  // local CPU while interrupts are disabled.
  return static_cast<ChainLockTransaction*>(
      ktl::atomic_ref<void*>(arch_get_curr_percpu()->active_cl_transaction)
          .load(ktl::memory_order_relaxed));
}

inline void ChainLockTransaction::SetActive(ChainLockTransaction* transaction) {
  DEBUG_ASSERT(arch_ints_disabled());
  // `ktl::memory_order_relaxed` suffices because `active_cl_transaction` is only accessed on the
  // local CPU while interrupts are disabled.
  ktl::atomic_ref<void*>(arch_get_curr_percpu()->active_cl_transaction)
      .store(transaction, ktl::memory_order_relaxed);
}

inline zx_instant_mono_ticks_t ChainLockTransaction::GetCurrentTicks() {
  return current_mono_ticks();
}

template <typename Callable>
inline void ChainLockTransaction::ReleaseAndNotify(ContentionState& contention_state,
                                                   Callable&& do_release) {
  // Sample the contention state before releasing the chainlock. The caller will ensure that
  // contention state will not be modified until after do_release is called.
  cpu_mask_t wake_mask = contention_state.exchange(0, ktl::memory_order_acq_rel);

  // Perform the actual chainlock release operation, allowing contenders to attempt to acquire the
  // lock. The contention state MUST NOT be accessed after the release to avoid use-after-free
  // hazards!!
  ktl::invoke(do_release);

  // Use the sampled contention state to poke any backed-off contenders.
  for (cpu_num_t cpu = 0; wake_mask; ++cpu, wake_mask >>= 1) {
    if (wake_mask & 1) {
      percpu::Get(cpu).chain_lock_conflict_id.fetch_add(1, ktl::memory_order_release);
    }
  }
}

template <>
struct ChainLockTransaction::StateSaver<ChainLockTransaction::StateOptions::NoIrqSave> {};

template <ChainLockTransaction::StateOptions option>
class TA_SCOPED_CAP SingleChainLockGuard {
 public:
  SingleChainLockGuard(ChainLockTransaction::Option<option>, ChainLock& lock,
                       ChainLockTransaction::CallsiteInfo callsite_info)
      TA_ACQ(chainlock_transaction_token, lock)
      : transaction_{callsite_info}, guard_(lock) {
    ChainLockTransaction::Finalize();
  }
  ~SingleChainLockGuard() TA_REL() {}

 private:
  // The order of construction/destruction of these members is important. State must be saved before
  // starting the transaction and the transaction must be started before acquiring the lock with the
  // guard, matching the order that constructors are executed in. Likewise, the guard needs to be
  // released before completing the transaction and the transaction needs to be completed before
  // restoring state, matching the order that the destructors are executed in.
  [[maybe_unused]] ChainLockTransaction::StateSaver<option> state_saver_;
  ChainLockTransaction transaction_;
  ChainLockGuard guard_;
};

template <ChainLockTransaction::StateOptions option>
SingleChainLockGuard(ChainLockTransaction::Option<option>, ChainLock&,
                     ChainLockTransaction::CallsiteInfo) -> SingleChainLockGuard<option>;

#endif  // ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_TRANSACTION_H_
