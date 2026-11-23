// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fxt/interned_string.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/kconcurrent/chainlock_transaction.h>

#include <cstdint>

static_assert(sizeof(fxt::InternedString) == sizeof(const char*));
static_assert(alignof(fxt::InternedString) == alignof(const char*));

extern "C" {
void rust_chainlock_on_backoff(uint64_t backoff_count);
void rust_chainlock_on_finalized(zx_instant_mono_ticks_t contention_start_ticks,
                                 const fxt::InternedString* label, uint32_t line_number,
                                 uint64_t backoff_count);
}

void ChainLockTransaction::OnBackoff() { rust_chainlock_on_backoff(backoff_count()); }

void ChainLockTransaction::OnFinalized(zx_instant_mono_ticks_t contention_start_ticks,
                                       CallsiteInfo callsite_info) {
  rust_chainlock_on_finalized(contention_start_ticks, callsite_info.label,
                              callsite_info.line_number, Active()->backoff_count());
}
