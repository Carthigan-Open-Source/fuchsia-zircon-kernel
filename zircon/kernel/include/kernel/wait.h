// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_

#include <assert.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <fbl/canary.h>
#include <fbl/intrusive_wavl_tree.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>

struct Thread;
class WaitQueueBase;

// Whether a block or a sleep can be interrupted.
enum class Interruptible : bool { No, Yes };

extern "C" {
void rust_wait_queue_base_destroy(WaitQueueBase* wait_queue);
}  // extern "C"

// The collection of threads currently blocked in a wait queue.
class WaitQueueCollection {
 private:
  // fwd decls
  struct BlockedThreadTreeTraits;

 public:
  using PrimaryKey = zx_instant_mono_t;

  using Key = ktl::pair<PrimaryKey, uintptr_t>;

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
    friend struct WaitQueueCollection::BlockedThreadTreeTraits;

    // If blocked, a pointer to the WaitQueue the Thread is on.
    [[maybe_unused]] WaitQueueBase* blocking_wait_queue_;

    // Node state for existing in WaitQueueCollection::threads_
    fbl::WAVLTreeNodeState<Thread*> blocked_threads_tree_node_;

    // Primary key used for determining our position in the collection of
    // blocked threads. Pre-computed during insert in order to save a time
    // during insert, rebalance, and search operations.
    PrimaryKey blocked_threads_tree_sort_key_;

    // The minimum relative deadline of this node's subtree, if any.
    [[maybe_unused]] zx_duration_mono_t subtree_min_deadline_;

    // Return code if woken up abnormally from suspend, sleep, or block.
    [[maybe_unused]] zx_status_t blocked_status_;

    // Are we allowed to be interrupted on the current thing we're blocked/sleeping on?
    [[maybe_unused]] Interruptible interruptible_;

    // Storage used by an OwnedWaitQueue, but held within a thread
    // instance, while that thread is blocked in the wait queue.
    // Rust-owned `WaitQueueInheritedSchedulerState`, initialized and accessed in Rust.
    [[maybe_unused]] OpaqueStorage<64, 8> inherited_scheduler_state_storage_;
  };

  constexpr WaitQueueCollection() {}
  ~WaitQueueCollection() { DEBUG_ASSERT(threads_.is_empty()); }

  // Passthru for the underlying container's size method.
  uint32_t Count() const { return static_cast<uint32_t>(threads_.size()); }

  // Peek at the first Thread in the collection.
  Thread* PeekFront() { return threads_.is_empty() ? nullptr : &threads_.front(); }
  const Thread* PeekFront() const { return const_cast<WaitQueueCollection*>(this)->PeekFront(); }

  // Accessor for the underlying thread collection.
  const auto& threads() const { return threads_; }

  // Disallow copying and moving.
  WaitQueueCollection(const WaitQueueCollection&) = delete;
  WaitQueueCollection& operator=(const WaitQueueCollection&) = delete;

  WaitQueueCollection(WaitQueueCollection&&) = delete;
  WaitQueueCollection& operator=(WaitQueueCollection&&) = delete;

 private:
  struct BlockedThreadTreeTraits {
    static Key GetKey(const Thread& thread);
    static bool LessThan(Key a, Key b) { return a < b; }
    static bool EqualTo(Key a, Key b) { return a == b; }
    static fbl::WAVLTreeNodeState<Thread*>& node_state(Thread& thread);
  };

  // The C++ view of the tree of blocked threads. All mutation (`insert`, `remove`) happens in
  // Rust, which maintains the node links and the `subtree_min_deadline_` invariant, so no observer
  // runs on this side; C++ only reads the tree through this type.
  using BlockedThreadTree =
      fbl::WAVLTree<Key, Thread*, BlockedThreadTreeTraits, fbl::DefaultObjectTag,
                    fbl::SizeOrder::Constant, BlockedThreadTreeTraits>;
  BlockedThreadTree threads_;
};

// Base class for wait queue types, providing common functionality.
class WaitQueueBase : public ChainLockable {
 protected:
  explicit constexpr WaitQueueBase(uint32_t magic) : magic_(magic) {}
  ~WaitQueueBase();

  uint32_t magic_;
  WaitQueueCollection collection_ TA_GUARDED(get_lock());
};

// A basic wait queue for blocking and unblocking threads without resource
// ownership semantics.
class WaitQueue : public WaitQueueBase {
 public:
  static constexpr uint32_t kMagic = fbl::magic("wait");

  constexpr WaitQueue() : WaitQueueBase(kMagic) {}

  WaitQueue(WaitQueue&) = delete;
  WaitQueue(WaitQueue&&) = delete;
  WaitQueue& operator=(WaitQueue&) = delete;
  WaitQueue& operator=(WaitQueue&&) = delete;
};

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_WAIT_H_
