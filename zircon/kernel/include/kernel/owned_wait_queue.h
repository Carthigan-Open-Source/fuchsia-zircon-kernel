// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_OWNED_WAIT_QUEUE_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_OWNED_WAIT_QUEUE_H_

#include <lib/kconcurrent/chainlock.h>

#include <fbl/canary.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <kernel/scheduler_state.h>
#include <kernel/thread.h>
#include <kernel/wait.h>

class OwnedWaitQueue;

// The `ChainLock::Result` values returned by the Rust implementation cross the FFI boundary as
// `int32_t`s, so make sure that the enumerator values match those of the Rust `ChainLockResult`.
static_assert(static_cast<int32_t>(ChainLock::Result::Ok) == 0);
static_assert(static_cast<int32_t>(ChainLock::Result::Retry) == 1);
static_assert(static_cast<int32_t>(ChainLock::Result::Backoff) == 2);
static_assert(static_cast<int32_t>(ChainLock::Result::Cycle) == 3);

extern "C" {
int32_t rust_owned_wait_queue_lock_pi_chain_thread(Thread* start);
int32_t rust_owned_wait_queue_lock_pi_chain_wait_queue(WaitQueueBase* start);
void rust_owned_wait_queue_assert_not_owned(const OwnedWaitQueue* wait_queue);
void rust_owned_wait_queue_assert_safe_for_pooling(const OwnedWaitQueue* wait_queue);
}  // extern "C"

// Owned wait queues are an extension of wait queues which adds the concept of
// ownership for use when profile inheritance semantics are needed.
//
// An owned wait queue maintains an unmanaged pointer to a Thread in order to
// track who owns it at any point in time.  In addition, it contains node state
// which can be used by the owning thread in order to track the wait queues that
// the thread is currently an owner of.  This also makes use of unmanaged
// pointer.
//
// It should be an error for any thread to destruct while it owns an
// OwnedWaitQueue.  Likewise, it should be an error for any wait queue to
// destruct while it has an owner.  These invariants are enforced in the
// destructor for OwnedWaitQueue and Thread.  This enforcement is considered
// to be the reasoning why holding unmanaged pointers is considered to be safe.
//
class OwnedWaitQueue : public WaitQueueBase, public fbl::DoublyLinkedListable<OwnedWaitQueue*> {
 public:
  static constexpr uint32_t kOwnedMagic = fbl::magic("ownq");
  constexpr OwnedWaitQueue() : WaitQueueBase(kOwnedMagic) {}
  ~OwnedWaitQueue();

  // No copy or move is permitted.
  DISALLOW_COPY_ASSIGN_AND_MOVE(OwnedWaitQueue);

  // Release ownership of all wait queues currently owned by |t| and update
  // bookkeeping as appropriate.  This is meant to be called from the thread
  // itself and therefore it is assumed that the thread in question is not
  // blocked on any other wait queues.
  static void DisownAllQueues(Thread* t) TA_EXCL(chainlock_transaction_token, t->get_lock());

  // Get the effective profile of an OwnedWaitQueue. The effective profile of an
  // OwnedWaitQueue is the composition of the effective profiles of all the
  // threads currently waiting in that queue. As such, the effective profile may
  // change as threads are added to or removed from the queue or when the
  // effective profile of any thread in the queue changes, either due to base
  // profile changes or transitive propagation of upstream profile changes from
  // owned wait queues that they own.
  SchedulerState::EffectiveProfile GetEffectiveProfile() const TA_REQ(get_lock());

  // Change a thread's base profile and deal with profile propagation side effects.
  static void SetThreadBaseProfileAndPropagate(Thread& thread,
                                               const SchedulerState::BaseProfile& profile)
      TA_EXCL(chainlock_transaction_token, thread.get_lock());

  // Attempt to lock the rest of a PI chain, starting from the (already locked)
  // node given by |start|.
  static ChainLock::Result LockPiChain(Thread& start)
      TA_REQ(chainlock_transaction_token, start.get_lock()) TA_NO_THREAD_SAFETY_ANALYSIS {
    return static_cast<ChainLock::Result>(rust_owned_wait_queue_lock_pi_chain_thread(&start));
  }

  static ChainLock::Result LockPiChain(WaitQueueBase& start)
      TA_REQ(chainlock_transaction_token, start.get_lock()) TA_NO_THREAD_SAFETY_ANALYSIS {
    return static_cast<ChainLock::Result>(rust_owned_wait_queue_lock_pi_chain_wait_queue(&start));
  }

  // const accessor for the owner member.
  Thread* owner() const TA_REQ(get_lock()) { return owner_; }

  // Debug Assert wrapper which skips the thread analysis checks just to
  // assert that a specific queue is unowned.  Used by FutexContext
  void AssertNotOwned() const TA_NO_THREAD_SAFETY_ANALYSIS {
    rust_owned_wait_queue_assert_not_owned(this);
  }

  // Check invariants before returning to the pool.
  void AssertSafeForPooling() const TA_NO_THREAD_SAFETY_ANALYSIS {
    rust_owned_wait_queue_assert_safe_for_pooling(this);
  }

  // Accessor used only by the scheduler's PiNodeAdapter to handle bookkeeping
  // during profile inheritance situations.
  SchedulerState::WaitQueueInheritedSchedulerState* inherited_scheduler_state_storage()
      TA_REQ(get_lock()) {
    return inherited_scheduler_state_storage_;
  }

  const SchedulerState::WaitQueueInheritedSchedulerState* inherited_scheduler_state_storage() const
      TA_REQ(get_lock()) {
    return inherited_scheduler_state_storage_;
  }

  const SchedulerState::WaitQueueInheritedSchedulerState* const_inherited_scheduler_state_storage()
      const TA_REQ(get_lock()) {
    return inherited_scheduler_state_storage_;
  }

 private:
  TA_GUARDED(get_lock()) Thread* owner_ = nullptr;

  // A pointer to a thread (which _must_ be a current member of this owned wait queue's)
  // collection which holds the current inherited scheduler state storage for
  // this wait queue.
  //
  // Anytime that a thread is added to this queue, if the collection was
  // empty, then the thread added becomes the new location for the storage.
  //
  // Anytime that a thread is removed from this queue, if the thread being
  // removed was the active location of the storage, then a new thread needs to
  // be selected and the values moved into the new storage location.
  //
  // The primary purpose of this indirection is to keep the OwnedWaitQueue object
  // relatively-lightweight.  The only time that a wait queue has defined
  // inherited scheduler state is when there are one or more threads blocked in
  // the queue, so storing this bookkeeping in a blocked thread object seems
  // reasonable.
  //
  // TODO(johngro): An alternative approach would be to copy the token-ante
  // system used by Theads and FutexContext.
  //
  // Pros: Easier to reason about code and reduced risk of accidental
  //       use-after-free.  Also, no need to copy bookkeeping from one thread to
  //       another when the currently active thread leaves the OwnedWaitQueue.
  // Cons: Storage of the free tokens would require some central pool system
  //       which would act as a central choke point, which might become a
  //       scalability issue on systems where the processor count is high.
  //
  SchedulerState::WaitQueueInheritedSchedulerState* inherited_scheduler_state_storage_{nullptr};
};

// These also instantiate Thread::UnblockList, which bindgen needs in order to lay out the opaque
// Rust ThreadUnblockList passed to the functions below.
static_assert(sizeof(ffi::Uninitialized<Thread::UnblockList>) == sizeof(Thread::UnblockList));
static_assert(alignof(ffi::Uninitialized<Thread::UnblockList>) == alignof(Thread::UnblockList));

extern "C" {
void cpp_thread_unblock_list_init(ffi::Uninitialized<Thread::UnblockList>* list);
void cpp_thread_unblock_list_destroy(Thread::UnblockList* list);

void rust_owned_wait_queue_destroy(OwnedWaitQueue* wait_queue);
void rust_owned_wait_queue_disown_all_queues(Thread* t);
void rust_owned_wait_queue_get_effective_profile(const OwnedWaitQueue* wait_queue,
                                                 SchedulerState::EffectiveProfile* out_profile);
void rust_owned_wait_queue_set_thread_base_profile_and_propagate(
    Thread* thread, const SchedulerState::BaseProfile* profile);
}  // extern "C"

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_OWNED_WAIT_QUEUE_H_
