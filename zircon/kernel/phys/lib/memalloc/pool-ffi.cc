// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "pool-ffi.h"

#include <new>
#include <optional>
#include <span>
#include <type_traits>

namespace memalloc {

static_assert(std::is_trivially_destructible_v<PoolIteratorState>);
static_assert(std::is_trivially_destructible_v<Pool::List::iterator>);

extern "C" {

void cpp_new_pool(Pool* pool) { new (pool) Pool(); }

void cpp_destroy_pool(Pool* pool) { pool->~Pool(); }

void cpp_list_cursor_front(Pool::List* list, Pool::List::iterator* out) {
  new (out) Pool::List::iterator(list->begin());
}

Pool::Node* cpp_list_cursor_get(const Pool::List::iterator* cursor) {
  return static_cast<Pool::Node*>(cursor->CopyPointer());
}

void cpp_list_cursor_move_next(Pool::List::iterator* cursor) { ++(*cursor); }

void cpp_list_cursor_insert_before(Pool::List* list, const Pool::List::iterator* cursor,
                                   Pool::Node* node) {
  list->insert(*cursor, node);
}

void cpp_list_cursor_insert_after(Pool::List* list, const Pool::List::iterator* cursor,
                                  Pool::Node* node) {
  list->insert_after(*cursor, node);
}

Pool::Node* cpp_list_pop_back(Pool::List* list) {
  return static_cast<Pool::Node*>(list->pop_back());
}

void cpp_list_push_back(Pool::List* list, Pool::Node* node) { list->push_back(node); }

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

void cpp_pool_begin(const Pool* pool, PoolIteratorState* out) {
  new (out) PoolIteratorState{.front = pool->begin(), .back = pool->end()};
}

const Range* cpp_pool_iter_next(PoolIteratorState* state) {
  return state->front == state->back ? nullptr : &*state->front++;
}

const Range* cpp_pool_iter_next_back(PoolIteratorState* state) {
  return state->front == state->back ? nullptr : &*--state->back;
}

void cpp_set_access_callback(Pool* pool, void (*cb)(uint64_t, uint64_t)) {
  pool->set_access_callback(cb);
}

bool cpp_pool_allocate(Pool* pool, Type type, uint64_t size, uint64_t alignment,
                       const uint64_t* min_addr, const uint64_t* max_addr, uint64_t* out_addr) {
  std::optional<uint64_t> min = min_addr ? std::optional(*min_addr) : std::nullopt;
  std::optional<uint64_t> max = max_addr ? std::optional(*max_addr) : std::nullopt;
  auto result = pool->Allocate(type, size, alignment, min, max);
  if (result.is_error()) {
    return false;
  }
  *out_addr = result.value();
  return true;
}

bool cpp_pool_free(Pool* pool, uint64_t addr, uint64_t size) {
  return pool->Free(addr, size).is_ok();
}

bool cpp_pool_resize(Pool* pool, const Range* original, uint64_t new_size, uint64_t min_alignment,
                     uint64_t* out_addr) {
  auto result = pool->Resize(*original, new_size, min_alignment);
  if (result.is_error()) {
    return false;
  }
  *out_addr = result.value();
  return true;
}

bool cpp_pool_update_ram_subranges(Pool* pool, Type type, uint64_t addr, uint64_t size) {
  return pool->UpdateRamSubranges(type, addr, size).is_ok();
}

bool cpp_pool_truncate_total_ram(Pool* pool, uint64_t new_capacity_bytes) {
  return pool->TruncateTotalRam(new_capacity_bytes).is_ok();
}

bool cpp_pool_mark_as_peripheral(Pool* pool, const Range* range) {
  return pool->MarkAsPeripheral(*range).is_ok();
}

bool cpp_pool_coalesce_peripherals(Pool* pool, const size_t* alignments, size_t count) {
  return pool->CoalescePeripherals(std::span<const size_t>(alignments, count)).is_ok();
}

}  // extern "C"

}  // namespace memalloc
