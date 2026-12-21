// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_H_
#define ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_H_

#include <lib/concurrent/chainlock.h>
#include <lib/concurrent/chainlock_transaction_common.h>
#include <lib/concurrent/chainlockable.h>

#include <kernel/cpu.h>
#include <ktl/atomic.h>

using ::concurrent::chainlock_transaction_token;

// Minimal traits tag for `concurrent::ChainLock` and `concurrent::ChainLockable`.
// C++ no longer starts or manipulates chain lock transactions (all transaction
// logic lives in Rust `kconcurrent`); C++ only embeds `ChainLockable` in
// `Thread` and `WaitQueueBase` for layout parity and thread-safety annotations.
struct ChainLockTransaction {
  // State used by concurrent::ChainLock to store contended lock state for
  // backoff mitigation.
  using ContentionState = ktl::atomic<cpu_mask_t>;
};

using ChainLock = ::concurrent::ChainLock<ChainLockTransaction>;
using ChainLockable = ::concurrent::ChainLockable<ChainLockTransaction>;

#endif  // ZIRCON_KERNEL_LIB_KCONCURRENT_INCLUDE_LIB_KCONCURRENT_CHAINLOCK_H_
