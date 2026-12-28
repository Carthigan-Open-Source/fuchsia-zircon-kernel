// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_LIB_MEMALLOC_POOL_FFI_H_
#define ZIRCON_KERNEL_PHYS_LIB_MEMALLOC_POOL_FFI_H_

#include <lib/memalloc/pool.h>
#include <lib/memalloc/range.h>

#include <cstddef>
#include <cstdint>

namespace memalloc {

struct PoolIteratorState {
  Pool::iterator front;
  Pool::iterator back;
};

extern "C" {

void cpp_new_pool(Pool* pool);

void cpp_destroy_pool(Pool* pool);

void cpp_list_cursor_front(Pool::List* list, Pool::List::iterator* out);

Pool::Node* cpp_list_cursor_get(const Pool::List::iterator* cursor);

void cpp_list_cursor_move_next(Pool::List::iterator* cursor);

void cpp_list_cursor_move_prev(Pool::List::iterator* cursor);

void cpp_list_cursor_insert_before(Pool::List* list, const Pool::List::iterator* cursor,
                                   Pool::Node* node);

void cpp_list_cursor_insert_after(Pool::List* list, const Pool::List::iterator* cursor,
                                  Pool::Node* node);

Pool::Node* cpp_list_cursor_erase(Pool::List* list, const Pool::List::iterator* cursor);

Pool::Node* cpp_list_pop_back(Pool::List* list);

void cpp_list_push_back(Pool::List* list, Pool::Node* node);

void cpp_pool_access_callback(Pool* pool, uint64_t addr, uint64_t size);

uint8_t* cpp_pool_bookkeeping_pointer(Pool* pool, uint64_t addr, uint64_t size);

bool cpp_pool_empty(const Pool* pool);

void cpp_pool_begin(const Pool* pool, PoolIteratorState* out);

const Range* cpp_pool_iter_next(PoolIteratorState* state);

const Range* cpp_pool_iter_next_back(PoolIteratorState* state);

void cpp_set_access_callback(Pool* pool, void (*cb)(uint64_t, uint64_t));

bool cpp_pool_allocate(Pool* pool, Type type, uint64_t size, uint64_t alignment,
                       const uint64_t* min_addr, const uint64_t* max_addr, uint64_t* out_addr);

bool cpp_pool_free(Pool* pool, uint64_t addr, uint64_t size);

bool cpp_pool_resize(Pool* pool, const Range* original, uint64_t new_size, uint64_t min_alignment,
                     uint64_t* out_addr);

bool cpp_pool_update_ram_subranges(Pool* pool, Type type, uint64_t addr, uint64_t size);

bool cpp_pool_truncate_total_ram(Pool* pool, uint64_t new_capacity_bytes);

bool cpp_pool_mark_as_peripheral(Pool* pool, const Range* range);

bool cpp_pool_coalesce_peripherals(Pool* pool, const size_t* alignments, size_t count);

}  // extern "C"

}  // namespace memalloc

#endif  // ZIRCON_KERNEL_PHYS_LIB_MEMALLOC_POOL_FFI_H_
