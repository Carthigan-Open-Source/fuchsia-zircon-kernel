// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/concurrent/chainlock_transaction_common.h>
#include <lib/fxt/interned_string.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/kconcurrent/chainlock_transaction.h>

#include <cstddef>
#include <cstdint>

#include <ktl/type_traits.h>

static_assert(sizeof(fxt::InternedString) == sizeof(const char*));
static_assert(alignof(fxt::InternedString) == alignof(const char*));

// Layout contract shared with Rust `kconcurrent::ChainLockTransaction` while C++ and Rust both
// access live transactions through `PerCpu::active_cl_transaction`.
// LINT.IfChange(ChainLockTransactionLayout)
static_assert(sizeof(ChainLockTransaction) ==
              32 + (kCltDebugChecksEnabled ? 8 : 0) + (kCltTracingEnabled ? 24 : 0));
static_assert(alignof(ChainLockTransaction) == 8);
static_assert(sizeof(ChainLockTransaction::CallsiteInfo) == 16);
static_assert(alignof(ChainLockTransaction::CallsiteInfo) == 8);
static_assert(offsetof(ChainLockTransaction::CallsiteInfo, label) == 0);
static_assert(offsetof(ChainLockTransaction::CallsiteInfo, line_number) == 8);
static_assert(ktl::is_standard_layout_v<concurrent::ChainLockTransactionCommon>);
// LINT.ThenChange(//zircon/kernel/lib/kconcurrent/src/chainlock.rs:ChainLockTransactionLayout)

extern "C" {
void rust_chainlock_on_finalized(zx_instant_mono_ticks_t contention_start_ticks,
                                 const fxt::InternedString* label, uint32_t line_number,
                                 uint64_t backoff_count);
}

void ChainLockTransaction::OnFinalized(zx_instant_mono_ticks_t contention_start_ticks,
                                       CallsiteInfo callsite_info) {
  rust_chainlock_on_finalized(contention_start_ticks, callsite_info.label,
                              callsite_info.line_number, Active()->backoff_count());
}
