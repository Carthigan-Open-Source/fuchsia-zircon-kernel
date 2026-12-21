// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_

#include <lib/kconcurrent/chainlock.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <kernel/ffi.h>

class WaitQueueBase;

// Layout-only mirror of Rust `WaitQueueCollection` (embedded by `WaitQueueBase` and `Thread`
// while `kernel/thread.h` still mirrors `Thread`'s layout).
class WaitQueueCollection {
 public:
  // Encapsulation of all the per-thread state for the WaitQueueCollection data structure.
  class ThreadState {
   public:
    // `ThreadState` is constructed and destroyed exclusively in Rust (`ThreadState::init` /
    // `PinnedDrop`).
    ThreadState() = delete;
    ~ThreadState() = delete;

    // Disallow copying.
    ThreadState(const ThreadState&) = delete;
    ThreadState& operator=(const ThreadState&) = delete;

   private:
    // If blocked, a pointer to the WaitQueue the Thread is on.
    [[maybe_unused]] WaitQueueBase* blocking_wait_queue_;

    // Rust-owned `fbl::WavlTreeNode<Thread>` for existing in `WaitQueueCollection::threads`.
    [[maybe_unused]] OpaqueStorage<32, 8> blocked_threads_tree_node_;

    // Primary key used for determining our position in the collection of
    // blocked threads. Pre-computed during insert in order to save time
    // during insert, rebalance, and search operations.
    [[maybe_unused]] zx_instant_mono_t blocked_threads_tree_sort_key_;

    // The minimum relative deadline of this node's subtree, if any.
    [[maybe_unused]] zx_duration_mono_t subtree_min_deadline_;

    // Return code if woken up abnormally from suspend, sleep, or block.
    [[maybe_unused]] zx_status_t blocked_status_;

    // Are we allowed to be interrupted on the current thing we're blocked/sleeping on?
    [[maybe_unused]] bool interruptible_;

    // Storage used by an OwnedWaitQueue, but held within a thread
    // instance, while that thread is blocked in the wait queue.
    // Rust-owned `WaitQueueInheritedSchedulerState`, initialized and accessed in Rust.
    [[maybe_unused]] OpaqueStorage<64, 8> inherited_scheduler_state_storage_;
  };

  // `WaitQueueCollection` is constructed and destroyed exclusively in Rust.
  WaitQueueCollection() = delete;
  ~WaitQueueCollection() = delete;

  // Disallow copying and moving.
  WaitQueueCollection(const WaitQueueCollection&) = delete;
  WaitQueueCollection& operator=(const WaitQueueCollection&) = delete;

  WaitQueueCollection(WaitQueueCollection&&) = delete;
  WaitQueueCollection& operator=(WaitQueueCollection&&) = delete;

 private:
  // Rust-owned `BlockedThreadTree` (`fbl::WavlTree`), initialized and accessed in Rust.
  [[maybe_unused]] OpaqueStorage<32, 8> threads_;
};

// Base class for wait queue types, providing common functionality.
class WaitQueueBase : public ChainLockable {
 protected:
  // `WaitQueueBase` is constructed and destroyed exclusively in Rust.
  WaitQueueBase() = delete;
  ~WaitQueueBase() = delete;

 private:
  [[maybe_unused]] uint32_t magic_;
  [[maybe_unused]] WaitQueueCollection collection_ TA_GUARDED(get_lock());
};

// A basic wait queue for blocking and unblocking threads without resource
// ownership semantics.
class WaitQueue : public WaitQueueBase {
 public:
  // `WaitQueue` is constructed and destroyed exclusively in Rust.
  WaitQueue() = delete;
  ~WaitQueue() = delete;

  WaitQueue(WaitQueue&) = delete;
  WaitQueue(WaitQueue&&) = delete;
  WaitQueue& operator=(WaitQueue&) = delete;
  WaitQueue& operator=(WaitQueue&&) = delete;
};

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_
