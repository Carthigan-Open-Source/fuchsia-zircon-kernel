// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifdef UNITTESTS_ENABLED
#include <stddef.h>
#include <stdint.h>

#include <kernel/thread.h>
#include <kernel/wait.h>

extern "C" {

// TODO: Remove these test-only shims once C++ `WaitQueueCollection`'s `fbl::WAVLTree` read view is
// retired.
uint32_t cpp_wait_queue_test_tree_size(const WaitQueueCollection* collection);
const Thread* cpp_wait_queue_test_tree_front(const WaitQueueCollection* collection);
const Thread* cpp_wait_queue_test_tree_nth(const WaitQueueCollection* collection, size_t n);

uint32_t cpp_wait_queue_test_tree_size(const WaitQueueCollection* collection) {
  return collection->Count();
}

const Thread* cpp_wait_queue_test_tree_front(const WaitQueueCollection* collection) {
  return collection->PeekFront();
}

// Walks the C++ view of the tree in order and returns the |n|th thread, or nullptr past the end.
const Thread* cpp_wait_queue_test_tree_nth(const WaitQueueCollection* collection, size_t n) {
  auto it = collection->threads().begin();
  const auto end = collection->threads().end();
  for (; it != end && n > 0; ++it, --n) {
  }
  return it == end ? nullptr : &*it;
}

}  // extern "C"
#endif
