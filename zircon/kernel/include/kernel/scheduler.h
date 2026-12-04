// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_SCHEDULER_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_SCHEDULER_H_

#include <lib/relaxed_atomic.h>
#include <lib/zircon-internal/macros.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

#include <ffl/fixed.h>
#include <kernel/ffi.h>
#include <kernel/scheduler_state.h>
#include <kernel/spinlock.h>
#include <kernel/thread.h>
#include <ktl/array.h>
#include <ktl/atomic.h>
#include <ktl/type_traits.h>

extern "C" {
void rust_kernel_run_queue_init(void* rq);
void rust_kernel_run_queue_destroy(void* rq);
}

// The processing rate of a CPU relative to the fastest CPU in the system.
using SchedProcessingRate = ffl::Fixed<int64_t, 31>;

class Scheduler;

extern "C" {

void cpp_scheduler_init(ffi::Uninitialized<Scheduler>* out);
__attribute__((returns_nonnull, assume_aligned(alignof(MonitoredSpinLock)))) const void*
cpp_scheduler_get_queue_lock(const Scheduler* scheduler);
void cpp_scheduler_lock_queue(const Scheduler* sched);
void cpp_scheduler_unlock_queue(const Scheduler* sched);
uint64_t cpp_scheduler_lock_queue_irq_save(const Scheduler* sched);
void cpp_scheduler_unlock_queue_irq_restore(const Scheduler* sched, uint64_t state);

cpu_mask_t rust_scheduler_peek_active_mask();

void rust_kernel_scheduler_initialize_thread(Thread* thread,
                                             const SchedulerState::BaseProfile* profile);
}
// Implements fair and deadline scheduling algorithms and manages the associated
// per-CPU state.
class Scheduler {
 public:
  class RunQueue;

  // Minimum fair time slice. Set to avoid excessive reschedule overhead.
  // TODO(eieio): This needs to be revised and/or scaled for lower OPPs.
  static constexpr SchedDuration kMinimumFairCapacity = SchedMs(1);

  // The default period for fair tasks when period expansion is not in effect.
  static constexpr SchedDuration kDefaultFairPeriod = SchedDefaultFairPeriod;

  // Reciprocal of the default fair period to minimize runtime divisions in fair
  // utilization calculations.
  static constexpr SchedUtilization kReciprocalDefaultFairPeriod = 1 / kDefaultFairPeriod;

  // Ensure that the min fair utilization is in the range (0, 1].
  static_assert(0 < kMinimumFairCapacity && kMinimumFairCapacity <= kDefaultFairPeriod);

  // `Scheduler` instances live in immortal `PerCpu` storage and are never
  // destroyed; deleting the destructor prevents C++ from skipping Rust's
  // `rust_tail_.power_state` drop.
  ~Scheduler() = delete;

  Scheduler(const Scheduler&) = delete;
  Scheduler& operator=(const Scheduler&) = delete;

  // Public entry points.

  // See the comment in create_etc (kernel/thread/lifecycle.rs) for why InitializeThread
  // does not take a stance on whether or not we should be in an active
  // chain-lock transaction. On the surface, demanding that we hold a threads
  // lock without also demanding that we also be involved in an active
  // chain-lock transaction is an apparent contradiction of some fundamental
  // invariants (how can a chain lock be held without being in a transaction?),
  // but when used while constructing a thread that has not been published yet
  // (as create_etc does), it should be OK.
  static void InitializeThread(Thread* thread, const SchedulerState::BaseProfile& profile)
      TA_REQ(thread->get_lock()) {
    rust_kernel_scheduler_initialize_thread(thread, &profile);
  }

  // Peek at the current active mask for all schedulers.
  //
  // Note that this is just a lockless atomic load.  Baring special
  // circumstances, the set of active schedulers can change at any time.
  static cpu_mask_t PeekActiveMask() { return rust_scheduler_peek_active_mask(); }

  // Const accessor for static analysis.
  const auto& queue_lock_cap() const TA_RET_CAP(queue_lock_) { return queue_lock_; }

 private:
  static void AssertLayout() TA_NO_THREAD_SAFETY_ANALYSIS {
    static_assert(kMinimumFairCapacity.raw_value() == 1'000'000);
    static_assert(kDefaultFairPeriod.raw_value() == 10'000'000);
    static_assert(kReciprocalDefaultFairPeriod.raw_value() == 214);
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
    static_assert(sizeof(PowerLevelControlState) == 112);
    static_assert(alignof(PowerLevelControlState) == 8);
    static_assert(offsetof(PowerLevelControlState, processing_rate) == 0);
    static_assert(offsetof(PowerLevelControlState, processing_rate_reciprocal) == 8);
    static_assert(offsetof(PowerLevelControlState, updated_processing_rate) == 16);
    static_assert(offsetof(PowerLevelControlState, default_processing_rate) == 24);
    static_assert(offsetof(PowerLevelControlState, max_processing_rate) == 32);
    static_assert(offsetof(PowerLevelControlState, processing_rate_limit_min) == 40);
    static_assert(offsetof(PowerLevelControlState, processing_rate_limit_max) == 48);
    static_assert(offsetof(PowerLevelControlState, active_power_coefficient_nw) == 56);
    static_assert(offsetof(PowerLevelControlState, idle_power_nw) == 64);
    static_assert(offsetof(PowerLevelControlState, pending_update_request) == 72);
    static_assert(offsetof(PowerLevelControlState, has_pending_update_request) == 104);
    static_assert(offsetof(PowerLevelControlState, has_pending_power_coefficient_update) == 105);

    // The overall size of Scheduler depends on build configuration (e.g. lockdep
    // changes sizeof(MonitoredSpinLock)); the Rust side derives it from the
    // bindgen-generated percpu bindings instead of a fixed constant.
    static_assert(sizeof(RustSchedulerState) == 800);
    static_assert(alignof(RustSchedulerState) == 8);
    static_assert(offsetof(RustSchedulerState, fair_run_queue) == 0);
    static_assert(offsetof(RustSchedulerState, deadline_run_queue) == 32);
    static_assert(offsetof(RustSchedulerState, critical_deadline_run_queue) == 64);
    static_assert(offsetof(RustSchedulerState, runnable_task_count) == 96);
    static_assert(offsetof(RustSchedulerState, weight_total) == 104);
    static_assert(offsetof(RustSchedulerState, scheduled_weight_total) == 112);
    static_assert(offsetof(RustSchedulerState, active_thread) == 120);
    static_assert(offsetof(RustSchedulerState, fair_period) == 128);
    static_assert(offsetof(RustSchedulerState, reciprocal_fair_period) == 136);
    static_assert(offsetof(RustSchedulerState, last_update_time_ns) == 144);
    static_assert(offsetof(RustSchedulerState, start_of_current_time_slice_ns) == 152);
    static_assert(offsetof(RustSchedulerState, target_preemption_time_ns) == 160);
    static_assert(offsetof(RustSchedulerState, total_expected_runtime_ns) == 168);
    static_assert(offsetof(RustSchedulerState, this_cpu) == 176);
    static_assert(offsetof(RustSchedulerState, cluster) == 184);
    static_assert(offsetof(RustSchedulerState, cpu_deactivating) == 192);
    static_assert(offsetof(RustSchedulerState, exported_fair_weight_total) == 200);
    static_assert(offsetof(RustSchedulerState, exported_deadline_utilization) == 208);
    static_assert(offsetof(RustSchedulerState, exported_clamped_deadline_utilization) == 216);
    static_assert(offsetof(RustSchedulerState, exported_fair_utilization) == 224);
    static_assert(offsetof(RustSchedulerState, exported_clamped_fair_utilization) == 232);
    static_assert(offsetof(RustSchedulerState, exported_clamped_total_utilization) == 240);
    static_assert(offsetof(RustSchedulerState, exported_processing_rate) == 248);
    static_assert(offsetof(RustSchedulerState, exported_max_processing_rate) == 256);
    static_assert(offsetof(RustSchedulerState, previous_thread) == 264);
    static_assert(offsetof(RustSchedulerState, critical_deadline_utilization) == 272);
    static_assert(offsetof(RustSchedulerState, active_thread_weight) == 280);
    static_assert(offsetof(RustSchedulerState, fair_affine_transform) == 288);
    static_assert(offsetof(RustSchedulerState, processor_idle_time_ns) == 312);
    static_assert(offsetof(RustSchedulerState, bandwidth_reservation_cache) == 320);
    static_assert(offsetof(RustSchedulerState, power_level_control) == 520);
    static_assert(offsetof(RustSchedulerState, variable_reservation_cache) == 632);
    static_assert(offsetof(RustSchedulerState, exported_reservation_tids) == 736);

    static_assert(sizeof(Thread::SaveStateList) == 8);
    static_assert(sizeof(RustSchedulerTail) == 64);
    static_assert(alignof(RustSchedulerTail) == 8);
    static_assert(offsetof(RustSchedulerTail, save_state_list) == 0);
    static_assert(offsetof(RustSchedulerTail, power_state) == 8);
  }

  // `Scheduler` must only be constructed via Rust `Scheduler::init()`, which
  // calls `cpp_scheduler_init` and then writes `Affine::default()` into
  // `rust_state_.fair_affine_transform` and `PowerState::new()` into
  // `rust_tail_.power_state` before forming any `&Scheduler` reference.
  Scheduler() = default;
  friend void cpp_scheduler_init(ffi::Uninitialized<Scheduler>* out);
  friend void cpp_scheduler_lock_queue(const Scheduler* sched);
  friend void cpp_scheduler_unlock_queue(const Scheduler* sched);
  friend uint64_t cpp_scheduler_lock_queue_irq_save(const Scheduler* sched);
  friend void cpp_scheduler_unlock_queue_irq_restore(const Scheduler* sched, uint64_t state);

  struct PowerLevelControlState {
    SchedProcessingRate processing_rate{1};
    SchedProcessingRate processing_rate_reciprocal{1};
    SchedProcessingRate updated_processing_rate{1};
    SchedProcessingRate default_processing_rate{1};
    SchedProcessingRate max_processing_rate{1};
    SchedProcessingRate processing_rate_limit_min{0};
    SchedProcessingRate processing_rate_limit_max{1};
    uint64_t active_power_coefficient_nw{0};
    uint64_t idle_power_nw{0};
    OpaqueStorage<32, 8> pending_update_request{};
    bool has_pending_update_request{false};
    bool has_pending_power_coefficient_update{false};
  };

 public:
  class RunQueue {
   public:
    RunQueue() { rust_kernel_run_queue_init(opaque_state_); }
    ~RunQueue() { rust_kernel_run_queue_destroy(opaque_state_); }

    RunQueue(const RunQueue&) = delete;
    RunQueue& operator=(const RunQueue&) = delete;
    RunQueue(RunQueue&&) = delete;
    RunQueue& operator=(RunQueue&&) = delete;

   private:
    alignas(8) uint8_t opaque_state_[32];
  };

  // Track bandwidth reservations for up to 8 recently blocked threads.
  static constexpr size_t kMaxBandwidthReservations = 8;

  struct RustSchedulerState {
    Scheduler::RunQueue fair_run_queue;
    Scheduler::RunQueue deadline_run_queue;
    Scheduler::RunQueue critical_deadline_run_queue;
    int32_t runnable_task_count{0};
    SchedWeight weight_total{0};
    SchedWeight scheduled_weight_total{0};
    Thread* active_thread{nullptr};
    SchedDuration fair_period{kDefaultFairPeriod};
    SchedUtilization reciprocal_fair_period{kReciprocalDefaultFairPeriod};
    SchedTime last_update_time_ns{0};
    SchedTime start_of_current_time_slice_ns{0};
    SchedTime target_preemption_time_ns{ZX_TIME_INFINITE};
    SchedDuration total_expected_runtime_ns{0};
    cpu_num_t this_cpu{INVALID_CPU};
    size_t cluster{0};
    ktl::atomic<bool> cpu_deactivating{false};
    // Total weight of the fair threads runnable on this CPU. Owned and
    // documented by the Rust scheduler; mirrored here only to keep the layout
    // in sync.
    RelaxedAtomic<SchedWeight> exported_fair_weight_total{SchedWeight{0}};
    RelaxedAtomic<SchedUtilization> exported_deadline_utilization{SchedUtilization{0}};
    RelaxedAtomic<SchedUtilization> exported_clamped_deadline_utilization{SchedUtilization{0}};
    RelaxedAtomic<SchedUtilization> exported_fair_utilization{SchedUtilization{0}};
    RelaxedAtomic<SchedUtilization> exported_clamped_fair_utilization{SchedUtilization{0}};
    RelaxedAtomic<SchedUtilization> exported_clamped_total_utilization{SchedUtilization{0}};
    RelaxedAtomic<SchedProcessingRate> exported_processing_rate{SchedProcessingRate{1}};
    RelaxedAtomic<SchedProcessingRate> exported_max_processing_rate{SchedProcessingRate{1}};
    ktl::atomic<Thread*> previous_thread{nullptr};
    SchedUtilization critical_deadline_utilization{0};
    SchedWeight active_thread_weight{SchedWeight::Max()};
    // Opaque storage for Rust `Affine`. Zero-initialized by
    // `cpp_scheduler_init`; Rust `Scheduler::init()` writes `Affine::default()`
    // before any `Scheduler` reference is formed.
    OpaqueStorage<24, 8> fair_affine_transform{};
    ktl::atomic<zx_duration_mono_t> processor_idle_time_ns{0};
    OpaqueStorage<200, 8> bandwidth_reservation_cache{};
    PowerLevelControlState power_level_control{};
    // Variable (fair) demand reservations. Owned and documented by the Rust
    // scheduler (RustSchedulerState::variable_reservation_cache); mirrored
    // here only to keep the layout in sync.
    OpaqueStorage<104, 8> variable_reservation_cache{};
    // The tid held by each slot of bandwidth_reservation_cache, exported for
    // cross-CPU readers. Owned and documented by the Rust scheduler
    // (RustSchedulerState::exported_reservation_tids); mirrored here only to
    // keep the layout in sync.
    ktl::array<RelaxedAtomic<zx_koid_t>, kMaxBandwidthReservations> exported_reservation_tids{};
  };

 private:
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

  TA_GUARDED(queue_lock_) RustSchedulerState rust_state_;

  static_assert(sizeof(RunQueue) == 32);
  static_assert(alignof(RunQueue) == 8);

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
