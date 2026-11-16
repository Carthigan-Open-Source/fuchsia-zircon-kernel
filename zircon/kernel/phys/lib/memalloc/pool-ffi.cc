// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "pool-ffi.h"

#include <new>
#include <span>
#include <type_traits>

namespace memalloc {

static_assert(std::is_trivially_destructible_v<PoolIteratorState>);

extern "C" {

void cpp_new_pool(Pool* pool) { new (pool) Pool(); }

void cpp_destroy_pool(Pool* pool) { pool->~Pool(); }

void cpp_new_range_iteration_context(Range* ranges, size_t size,
                                     internal::RangeIterationContext* out) {
  new (out) internal::RangeIterationContext(std::span<Range>(ranges, size));
}

bool cpp_pool_init(Pool* pool, internal::RangeIterationContext* state, size_t state_count,
                   uint64_t default_min_addr, uint64_t default_max_addr) {
  return pool
      ->InitInternal(std::span<internal::RangeIterationContext>(state, state_count),
                     default_min_addr, default_max_addr)
      .is_ok();
}

bool cpp_pool_empty(const Pool* pool) { return pool->empty(); }

size_t cpp_pool_size(const Pool* pool) { return pool->size(); }

void cpp_pool_begin(const Pool* pool, PoolIteratorState* out) {
  new (out) PoolIteratorState{pool->begin()};
}

const Range* cpp_pool_iter_next(const Pool* pool, PoolIteratorState* state) {
  return state->it == pool->end() ? nullptr : &*state->it++;
}

}  // extern "C"

}  // namespace memalloc
