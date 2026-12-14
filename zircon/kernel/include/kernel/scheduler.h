// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_SCHEDULER_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_SCHEDULER_H_

#include <lib/zircon-internal/thread_annotations.h>
#include <stddef.h>
#include <stdint.h>

#include <kernel/ffi.h>
#include <kernel/spinlock.h>
#include <kernel/thread.h>
#include <ktl/type_traits.h>

class Scheduler;

extern "C" {

void cpp_scheduler_init(ffi::Uninitialized<Scheduler>* out);
__attribute__((returns_nonnull, assume_aligned(alignof(MonitoredSpinLock)))) const void*
cpp_scheduler_get_queue_lock(const Scheduler* scheduler);
void cpp_scheduler_lock_queue(const Scheduler* sched);
void cpp_scheduler_unlock_queue(const Scheduler* sched);
uint64_t cpp_scheduler_lock_queue_irq_save(const Scheduler* sched);
void cpp_scheduler_unlock_queue_irq_restore(const Scheduler* sched, uint64_t state);

}  // extern "C"

// Implements fair and deadline scheduling algorithms and manages the associated
// per-CPU state.
class Scheduler {
 public:
  // Opaque storage for Rust `RustSchedulerState`, pin-initialized in place by
  // Rust `Scheduler::init()`.
  using RustSchedulerState = OpaqueStorage<800, 8>;

  // `Scheduler` instances live in immortal `PerCpu` storage and are never
  // destroyed; deleting the destructor prevents C++ from skipping Rust drops
  // on `rust_state_` or `rust_tail_.power_state`.
  ~Scheduler() = delete;

  Scheduler(const Scheduler&) = delete;
  Scheduler& operator=(const Scheduler&) = delete;

  // Const accessor for static analysis.
  const auto& queue_lock_cap() const TA_RET_CAP(queue_lock_) { return queue_lock_; }

 private:
  static void AssertLayout() TA_NO_THREAD_SAFETY_ANALYSIS {
    static_assert(ktl::is_standard_layout_v<RustSchedulerState>);
    static_assert(ktl::is_standard_layout_v<RustSchedulerTail>);
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Winvalid-offsetof"
    static_assert(offsetof(Scheduler, rust_state_) == 0);
    // Rust's Scheduler::QUEUE_LOCK_OFFSET (scheduler/mod.rs) and percpu::AssertLayout
    // rely on queue_lock_ being the first field after rust_state_.
    static_assert(offsetof(Scheduler, queue_lock_) == sizeof(RustSchedulerState));
    static_assert(offsetof(Scheduler, rust_tail_) == sizeof(Scheduler) - sizeof(RustSchedulerTail));
#pragma clang diagnostic pop

    // The overall size of Scheduler depends on build configuration (e.g. lockdep
    // changes sizeof(MonitoredSpinLock)); the Rust side derives it from the
    // bindgen-generated percpu bindings instead of a fixed constant.
    static_assert(sizeof(RustSchedulerState) == 800);
    static_assert(alignof(RustSchedulerState) == 8);

    static_assert(sizeof(Thread::SaveStateList) == 8);
    static_assert(sizeof(RustSchedulerTail) == 64);
    static_assert(alignof(RustSchedulerTail) == 8);
    static_assert(offsetof(RustSchedulerTail, save_state_list) == 0);
    static_assert(offsetof(RustSchedulerTail, power_state) == 8);
  }

  // `Scheduler` must only be constructed via Rust `Scheduler::init()`, which
  // calls `cpp_scheduler_init` (initializing `queue_lock_` and
  // `rust_tail_.save_state_list`), then pin-initializes `rust_state_` via
  // `RustSchedulerState::init()` and writes `PowerState::new()` into
  // `rust_tail_.power_state` before forming any `&Scheduler` reference.
  Scheduler() = default;
  friend void cpp_scheduler_init(ffi::Uninitialized<Scheduler>* out);
  friend void cpp_scheduler_lock_queue(const Scheduler* sched);
  friend void cpp_scheduler_unlock_queue(const Scheduler* sched);
  friend uint64_t cpp_scheduler_lock_queue_irq_save(const Scheduler* sched);
  friend void cpp_scheduler_unlock_queue_irq_restore(const Scheduler* sched, uint64_t state);

  struct RustSchedulerTail {
    RustSchedulerTail() = default;
    RustSchedulerTail(const RustSchedulerTail&) = delete;
    RustSchedulerTail& operator=(const RustSchedulerTail&) = delete;
    RustSchedulerTail(RustSchedulerTail&&) = delete;
    RustSchedulerTail& operator=(RustSchedulerTail&&) = delete;

    // The list of threads that need to run the Save stage of their migrate functions.
    //
    // There are several invariants that must be maintained when interacting with this
    // list:
    // 1. Other CPUs can put threads into this save_state_list, but only this Scheduler (and thus
    //    this CPU) can remove threads from it. Removal is currently handled in
    //    Scheduler::process_save_state_list.
    // 2. Interrupts must be disabled while removing threads from this list, effectively ensuring
    //    that only one call to Scheduler::process_save_state_list can be made at a time on a given
    //    CPU.
    // 3. Threads cannot be destroyed until they are removed from this list. This is guaranteed
    //    today by the fact that dead threads clean themselves up when they are scheduled, which is
    //    not possible if the thread is in this list.
    Thread::SaveStateList save_state_list;
    // Opaque storage for Rust `power_management::PowerState`. Zero-initialized
    // by `cpp_scheduler_init`; Rust `Scheduler::init()` writes `PowerState::new()`
    // before any `Scheduler` reference is formed, and `~Scheduler()` does not
    // drop this field.
    OpaqueStorage<56, 8> power_state{};
  };

  [[maybe_unused]] TA_GUARDED(queue_lock_) RustSchedulerState rust_state_;

  // Protects run queues and associated metadata for this Scheduler instance.
  // The queue lock is the bottom most lock in the system for the CPU it is
  // associated with: no other locks may be nested within a queue lock. A queue
  // lock may be acquired across CPUs, however, the no nesting rule still
  // applies.
  //
  // Note: while the queue_lock_ is the bottom-most lock in the system from the
  // scheduler's perspective, it is not (formally) a leaf-lock right now.
  // Currently, there is one place in the system (DumpThreadLocked) where the
  // queue_lock_ needs to be held, while fprintf is called.
  //
  // This happens when the lockup-detector is unhappy, and asking the Scheduler
  // to print information about its run queue state.  Most of the printf targets
  // which could be passed to the scheduler also involve holding locks.  If the
  // queue_lock_ is flagged as a leaf lock, and lockdep is enabled, and the
  // lockup-detector attempt to report a hang, it will cause lock-dep to
  // complain about obtaining a lock while holding a leaf-lock, which will cause
  // more printing, which causes more complaints, etc...
  //
  // See https://fxbug.dev/42070437 for more details.
  mutable DECLARE_SPINLOCK_WITH_TYPE(Scheduler, MonitoredSpinLock) queue_lock_
      TA_ACQ_AFTER(Thread::get_list_lock());

  // RustSchedulerTail stays after queue_lock_ rather than in RustSchedulerState: folding it into
  // RustSchedulerState would move queue_lock_ 64 bytes later in percpu, toward
  // percpu::active_cl_transaction and chain_lock_conflict_id, which this CPU writes on every
  // chain-lock transaction while other CPUs take queue_lock_ (see percpu::AssertLayout).
  TA_GUARDED(queue_lock_) RustSchedulerTail rust_tail_;
};

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_SCHEDULER_H_
