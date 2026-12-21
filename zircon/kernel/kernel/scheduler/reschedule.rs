// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::power::DownscaleHysteresisMode;
use super::profile::{QueueDisposition, SchedulerQueueState, SchedulerState};
use super::run_queue::{DequeueResult, EvaluateResult, EvaluateStatus};
use super::{
    K_DEFAULT_FAIR_PERIOD, K_EXPECTED_RUNTIME_ALPHA, K_EXPECTED_RUNTIME_BETA,
    K_RECIPROCAL_DEFAULT_FAIR_PERIOD, LOCAL_KTRACE_LEVEL, Placement,
    SCHEDULER_QUEUE_TRACING_ENABLED, SchedDuration, SchedProcessingRate, SchedTime,
    SchedUtilization, SchedWeight, Scheduler, cpu_stats_get, fair_demand_weighted_decay_enabled,
    sample_mono_time, sample_mono_time_and_boot_ticks, sched_ns, sched_trace_context_switch,
    scheduler_get, thread_get_lock,
};
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    AllowFinalized, ChainLockTransaction, RecordBackoff, SavedState, clt_tag,
};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler_state::ThreadStateKind as ThreadState;
use crate::kernel::thread::{MigrateStage, Thread, ThreadPtr};
use crate::kernel::types::{INVALID_CPU, cpu_num_to_mask};
use crate::kernel::{mp, stats, thread};
use crate::ktrace;
use crate::platform_rs::timer::InstantMono;
use ffl::FastFixed;

// Counts the number of times we set the preemption timer to fire at a point
// that's prior to the time at which the CPU last entered the scheduler.  See
// also the comment where this counter is used.
define_kcounter!(COUNTER_PREEMPT_PAST, "scheduler.preempt_past", Sum);

/// Minimum weight applied to the decay of a fair thread's expected runtime estimate when
/// weighted decay is enabled, as a right shift of the full rate (1/16). Ensures that a thread
/// which has become mostly idle still sheds a stale estimate within a few dozen samples.
const K_EXPECTED_RUNTIME_MIN_DECAY_WEIGHT_SHIFT: u32 = 4;

/// Indicates whether the CPU stats being updated is for a busy or idle time
/// segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuStatsSegmentType {
    Busy,
    Idle,
}

/// Whether `Scheduler::reschedule_common` should expire the current thread's remaining time slice
/// once `queue_lock_` is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RescheduleTimeslice {
    /// Leave the thread's accumulated `time_slice_used_ns` unchanged before accounting elapsed
    /// runtime.
    Keep,
    /// Expire the remaining time slice (`time_slice_used_ns = time_slice_ns`) under `queue_lock_`
    /// before accounting elapsed runtime, as requested by [`super::yield_thread`].
    Expire,
}

/// Values computed by `reschedule_common_helper` and consumed by the remainder
/// of `reschedule_common`.
///
/// The idle flags are latched once so that the reschedule path does not repeat
/// loads of `Thread::flags_` (which cannot be CSE'd across the intervening
/// calls) for values that are invariant for the duration of the operation.
#[derive(Debug, Clone, Copy)]
struct RustRescheduleResult {
    need_context_switch: bool,
    timeslice_expired: bool,
    current_is_migrating: bool,
    next_thread: *mut Thread,
    /// Whether `current_thread` is the idle thread.
    curr_is_idle: bool,
    /// Whether `next_thread` is the idle thread.
    next_is_idle: bool,
}

impl Scheduler {
    /// Acquires this scheduler's `queue_lock` untracked.
    ///
    /// # Safety
    ///
    /// - Interrupts must already be disabled on the calling CPU, `queue_lock` must not already be
    ///   held by the calling CPU, and lock ordering invariants must be respected.
    /// - This acquisition must be paired with a matching [`Self::unlock_queue`] on the same CPU
    ///   before interrupts are re-enabled or the thread blocks or migrates.
    #[inline]
    pub(super) unsafe fn lock_queue(&self) {
        // SAFETY: Interrupts are disabled, `queue_lock` is not already held, and the caller
        // upholds the matching same-CPU `unlock_queue` obligation per this method's `# Safety`
        // contract.
        unsafe { self.queue_lock.raw_mutex().acquire(ksync::source_tag!()) }
    }

    /// Releases this scheduler's `queue_lock` untracked.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled on the calling CPU, and `queue_lock` must currently be held
    ///   untracked by the calling CPU (acquired via [`Self::lock_queue`]).
    /// - No references guarded by `queue_lock` may remain live.
    #[inline]
    pub(super) unsafe fn unlock_queue(&self) {
        // SAFETY: Interrupts are disabled, `queue_lock` is held untracked by the calling CPU with
        // no live guarded borrows per caller contract, and `&self` keeps `self.queue_lock` live
        // until `release` returns.
        unsafe { self.queue_lock.raw_mutex().release() }
    }

    /// Updates a segment of the CPU stats idle or busy timelines.
    ///
    /// # Critical: Maintain Coherency of Idle and Busy States
    ///
    /// Accurate CPU statistics depend on the atomic coherency of the following:
    /// 1. Time Samples: Current time and interval since last update.
    /// 2. Idle State: CPU flags (`set_idle`, `peek_is_idle`, `peek_idle_mask`).
    /// 3. Stats Members: `cpu_stats` (`last_updated_instant`, `idle_time`,
    ///    `normalized_busy_time`).
    /// 4. Rate: The current rate of the CPU (`processing_rate`).
    ///
    /// ATOMICITY REQUIREMENT:
    /// All reads and writes of these variables must occur within a SINGLE
    /// acquisition of the queue lock. This ensures that external queries (e.g.,
    /// `ZX_INFO_CPU_STATS`) do not see inconsistent values or "negative progress"
    /// during projection.
    ///
    /// STATE TRANSITIONS, WORK STEALING, AND PROCESSING RATE:
    /// If the CPU transitions between idle and busy, or changes rate, stats must be
    /// updated carefully:
    /// 1. Initial Update: Always performed under the first lock acquisition to
    ///    account for time elapsed since the last reschedule.
    /// 2. Transition Update: If the CPU's idle state changes, upon re-acquiring the
    ///    lock, stats MUST be updated again using FRESH time samples.
    /// 3. Processing Rate Update: If the CPU's processing rate changes, upon
    ///    re-acquiring the lock, stats MUST be updated again using FRESH time
    ///    samples.
    ///
    /// Failure to re-sample time after re-acquiring the lock will result in
    /// "negative progress," as other CPUs may have already projected these values
    /// forward while the lock was released.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `this_cpu` must be initialized.
    unsafe fn update_cpu_stats_segment(
        &self,
        now: SchedTime,
        stats_segment_type: CpuStatsSegmentType,
        segment_processing_rate: SchedProcessingRate,
    ) {
        // SAFETY: `this_cpu` is initialized and `queue_lock_` is held, synchronizing
        // writes to `last_updated_instant`, `idle_time`, and `normalized_busy_time`.
        let (last_updated_atomic, idle_time_atomic, busy_time_atomic) = unsafe {
            let stats_ptr = cpu_stats_get(self.this_cpu());
            let last_updated_atomic = &*core::ptr::addr_of!((*stats_ptr).last_updated_instant)
                .cast::<core::sync::atomic::AtomicI64>();
            let idle_time_atomic = &*core::ptr::addr_of!((*stats_ptr).idle_time)
                .cast::<core::sync::atomic::AtomicI64>();
            let busy_time_atomic = &*core::ptr::addr_of!((*stats_ptr).normalized_busy_time)
                .cast::<core::sync::atomic::AtomicI64>();
            (last_updated_atomic, idle_time_atomic, busy_time_atomic)
        };

        let last_updated_raw = last_updated_atomic.load(core::sync::atomic::Ordering::Relaxed);
        let segment_runtime = now - SchedTime::from_raw(last_updated_raw);
        debug_assert!(
            segment_runtime >= SchedDuration::from_raw(0),
            "now={} last_updated_instant={} segment_runtime={}",
            now.raw_value(),
            last_updated_raw,
            segment_runtime.raw_value()
        );

        last_updated_atomic.store(now.raw_value(), core::sync::atomic::Ordering::Relaxed);

        if stats_segment_type == CpuStatsSegmentType::Idle {
            idle_time_atomic
                .fetch_add(segment_runtime.raw_value(), core::sync::atomic::Ordering::Relaxed);
        } else {
            let scaled = SchedDuration::from(segment_runtime * segment_processing_rate);
            busy_time_atomic.fetch_add(scaled.raw_value(), core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Updates the timeslice of the thread based on the current run queue state.
    /// Returns the absolute deadline for the next time slice, which may be earlier
    /// than the completion of the time slice if other threads could preempt the
    /// given thread before the time slice is exhausted.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    unsafe fn next_thread_timeslice(&self, thread: *mut Thread, now: SchedTime) -> SchedTime {
        let trace = local_ktrace_begin_scope!(DETAILED, "next_timeslice");
        // SAFETY: `thread` is valid.
        let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };
        // SAFETY: `thread`'s lock is held exclusively, so its `profile` is stable.
        let is_fair =
            unsafe { SchedulerState::profile_ref(state_ptr).effective_profile().is_fair() };

        if is_fair {
            // Calculate the time slice before writing it back, as `calculate_timeslice`
            // borrows the thread's state itself.
            // SAFETY: Forwarded from the caller.
            let time_slice_ns = unsafe { self.calculate_timeslice(thread) };
            // SAFETY: `thread`'s lock and `queue_lock_` are held exclusively and no
            // reference to its `SchedulerState` is live.
            unsafe { (*state_ptr).time_slice_ns = time_slice_ns };
        }

        // SAFETY: As above, no other reference to the `SchedulerState` is live and the
        // locks held prevent concurrent writes for the remainder of this function.
        let state = unsafe { &*state_ptr };

        // Calculate the deadline when the remaining time slice is completed. The
        // time slice is maintained by the deadline queuing logic, no need to update
        // it here. The target preemption time is based on the time slice scaled by
        // the performance of the CPU and clamped to the deadline. This increases
        // capacity on slower processors, however, bandwidth isolation is preserved
        // because CPU selection attempts to keep scaled total capacity below one.
        let remaining = state.remaining_time_slice_ns();
        let scaled_time_slice_ns = if state.effective_profile().is_deadline() {
            // SAFETY: `queue_lock_` is held.
            unsafe { self.scale_up(remaining) }
        } else {
            remaining
        };

        let target_preemption_time_ns =
            core::cmp::min(now + scaled_time_slice_ns, state.finish_time);

        ktrace::end_scope!(
            trace,
            "scaled time slice" => scaled_time_slice_ns,
            "target preemption time" => target_preemption_time_ns,
        );

        target_preemption_time_ns
    }

    /// Returns the segment type inferred from whether the thread is an idle
    /// thread or not.
    #[inline]
    fn to_cpu_stats_segment_type(is_idle: bool) -> CpuStatsSegmentType {
        if is_idle { CpuStatsSegmentType::Idle } else { CpuStatsSegmentType::Busy }
    }

    /// Returns true if the thread owning `state` has a time slice that is
    /// adjustable under changes to the fair scheduler demand on the CPU.
    ///
    /// # Safety
    /// The caller must ensure `state` is the `SchedulerState` of a valid,
    /// initialized `Thread` whose lock is held at least shared
    /// (`TA_REQ_SHARED(thread->get_lock())`), and `is_idle` reflects that thread.
    #[inline]
    unsafe fn is_thread_adjustable(state: *const SchedulerState, is_idle: bool) -> bool {
        // Checking the thread state avoids unnecessary adjustments on a thread that
        // is no longer competing.
        // SAFETY: `state` belongs to a thread locked by the caller.
        let state = unsafe { &*state };
        !is_idle && state.effective_profile().is_fair() && state.state == ThreadState::Ready
    }

    /// Returns a delta value to additively update a predictor. Compares the given
    /// sample to the current value of the predictor and returns a delta such that
    /// the predictor either exponentially peaks or decays toward the sample. The
    /// rate of decay depends on the alpha parameter, while the rate of peaking
    /// depends on the beta parameter. The predictor is not permitted to become
    /// negative.
    ///
    /// A single-rate exponential moving average is updated as follows:
    ///
    ///   Sn = Sn-1 + a * (Yn - Sn-1)
    ///
    /// This function updates the exponential moving average using potentially
    /// different rates for peak and decay:
    ///
    ///   D  = Yn - Sn-1
    ///        [ Sn-1 + a * w * D  if D < 0
    ///   Sn = [
    ///        [ Sn-1 + b * D      if D >= 0
    ///
    /// When `weighted_decay` is set, the decay rate is additionally scaled by `w`, the fraction
    /// of the default fair period the sample spans (floored at 1/16 and capped at 1). A sample
    /// is closed whenever the thread blocks, so without this a thread alternating brief runs
    /// and blocks (e.g. one leg of an IPC round trip per sample) decays its estimate at the full
    /// rate many times per period and loses it almost entirely before its next long run,
    /// even though it may be busy for most of that period. Weighting by sample length makes a
    /// brief sample count for what it is: a small amount of evidence.
    pub(super) fn peak_decay_delta(
        value: SchedDuration,
        sample: SchedDuration,
        weighted_decay: bool,
    ) -> SchedDuration {
        let delta = sample - value;
        let scaled_delta = if delta >= 0 {
            SchedDuration::from(K_EXPECTED_RUNTIME_BETA * delta)
        } else if weighted_decay {
            let min_sample = SchedDuration::from_raw(
                K_DEFAULT_FAIR_PERIOD.raw_value() >> K_EXPECTED_RUNTIME_MIN_DECAY_WEIGHT_SHIFT,
            );
            let clamped_sample =
                core::cmp::min(core::cmp::max(sample, min_sample), K_DEFAULT_FAIR_PERIOD);
            // `weight` is in [1/16, 1] as a fixed point fraction. Fold alpha into the weight
            // in fixed point so the product is rounded to nanoseconds only once.
            let weight = SchedUtilization::from(K_RECIPROCAL_DEFAULT_FAIR_PERIOD * clamped_sample);
            let weighted_alpha = FastFixed::<i64, 33>::from(K_EXPECTED_RUNTIME_ALPHA * weight);
            SchedDuration::from(weighted_alpha * delta)
        } else {
            SchedDuration::from(K_EXPECTED_RUNTIME_ALPHA * delta)
        };
        core::cmp::max(scaled_delta, -value)
    }

    /// Banks `runtime_ns` of the thread owning `state`, scaled by the relative performance of
    /// this CPU so that runtime at different performance levels is comparable in the estimate.
    /// The relative performance scale is in the range (0.0, 1.0], so the banked runtime is at
    /// most the monotonic runtime.
    ///
    /// # Safety
    /// `state` must belong to a thread whose lock is held exclusively, and `queue_lock_` must
    /// be held.
    pub(super) unsafe fn bank_runtime(
        &self,
        state: *mut SchedulerState,
        runtime_ns: SchedDuration,
    ) {
        // SAFETY: `queue_lock_` is held, as `scale_down` requires, and `state` is locked.
        unsafe {
            let adjusted_runtime_ns = self.scale_down(runtime_ns);
            (*state).banked_runtime_ns += adjusted_runtime_ns;
        }
    }

    /// Folds the banked runtime of the thread owning `state` into its expected runtime estimate
    /// and adjusts this CPU's total by the same amount if the thread is still active here.
    /// `closed_by_block` records why the sample closed, for tracing.
    ///
    /// # Safety
    /// `state` and `queue_state` must belong to a thread whose lock is held exclusively, and
    /// `queue_lock_` must be held.
    unsafe fn fold_expected_runtime(
        &self,
        state: *mut SchedulerState,
        queue_state: *const SchedulerQueueState,
        closed_by_block: bool,
    ) {
        let _trace = local_ktrace_begin_scope!(DETAILED, "update_expected_runtime");
        // SAFETY: `state` and `queue_state` are locked per the caller's contract.
        unsafe {
            let sample_ns = (*state).banked_runtime_ns;
            let delta_ns = Self::peak_decay_delta(
                (*state).expected_runtime_ns,
                sample_ns,
                fair_demand_weighted_decay_enabled(),
            );
            (*state).expected_runtime_ns += delta_ns;
            (*state).banked_runtime_ns = SchedDuration::from_raw(0);

            // Record the per-thread estimate alongside the per-CPU demand counters so the
            // estimator's behavior for an individual thread can be inspected in a trace. Only
            // fair threads contribute to variable demand; deadline threads carry their declared
            // demand instead.
            let is_fair = SchedulerState::profile_ref(state).effective_profile().is_fair();
            if is_fair {
                let expected_runtime_ns = (*state).expected_runtime_ns;
                ktrace::instant!(
                    "kernel:sched-demand",
                    "Thread:Variable",
                    "expected_runtime_ns" => expected_runtime_ns,
                    "sample_ns" => sample_ns,
                    "closed_by_block" => closed_by_block,
                    "utilization" => Self::round_1000(SchedUtilization::from(
                        K_RECIPROCAL_DEFAULT_FAIR_PERIOD * expected_runtime_ns
                    )),
                );
            }

            // Adjust the aggregate value by the same amount. The adjustment is only necessary
            // when the thread is active on this CPU, and only fair threads contribute to the
            // variable demand total.
            if (*queue_state).active && is_fair {
                self.update_total_expected_runtime(delta_ns);
            }
        }
    }

    /// Common logic for the reschedule API.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `self` is the current CPU's `Scheduler` with interrupts disabled and
    ///   `queue_lock_` held (`TA_REQ(queue_lock_)`).
    /// - `current_thread` is the current CPU's active thread with its lock held
    ///   exclusively by the active `ChainLockTransaction` using the reserved
    ///   scheduler token (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`).
    unsafe fn reschedule_common_helper(
        &self,
        current_thread: *mut Thread,
        now: SchedTime,
        boot_ticks: zx_types::zx_instant_boot_ticks_t,
    ) -> RustRescheduleResult {
        // No spinlocks should be held as we come into a reschedule operation. Only
        // the current thread's lock and `queue_lock_` should be held.
        // We keep `current_state` as a raw pointer `*mut SchedulerState` so no `&mut`
        // reference spans helper calls that also access `current_thread`'s state.
        // SAFETY: `current_thread` is valid and locked by the caller, and `self`'s
        // `queue_lock_` is held.
        let (current_state, current_queue_state, curr_is_idle, current_cpu) = unsafe {
            (
                Thread::scheduler_state_raw(current_thread),
                Thread::scheduler_queue_state_raw(current_thread),
                Thread::is_idle_ptr(current_thread),
                self.this_cpu(),
            )
        };

        // When calling into reschedule, the current thread is only allowed to be in a
        // limited number of states, depending on where it came from.
        //
        // RUNNING   : Thread is the currently active thread on this CPU.
        // BLOCKED*  : Thread has been inserted into a wait queue and is in the
        //             process of de-activating.
        // SUSPENDED : Thread is in the process of suspending (but is not in any queue).
        // DEAD      : Thread is in the process of dying, this is its final reschedule.
        // SAFETY: `current_thread`'s lock and `self`'s `queue_lock_` are held.
        unsafe {
            self.assert_in_scheduler(current_thread);
            debug_assert_ne!((*current_state).state, ThreadState::Ready);
            if (*current_state).state == ThreadState::Running {
                debug_assert_eq!(
                    (*current_queue_state).disposition(),
                    QueueDisposition::Associated
                );
                (*current_state).state = ThreadState::Ready;
            }
        }

        // TODO(https://fxbug.dev/381899402): Find the root cause of small negative
        // values in the actual runtime calculation.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let (actual_runtime_ns, total_runtime_ns) = unsafe {
            let actual = core::cmp::max(
                now - (*current_state).last_started_running,
                SchedDuration::from_raw(0),
            );
            (*current_state).last_started_running = now;
            let total = now - self.start_of_current_time_slice_ns();
            (*current_state).runtime_ns += actual;
            (actual, total)
        };

        // CRITICAL: Maintain Coherency of Idle and Busy States
        //
        // Apply the following rule:
        //
        //   1. Initial Update: Always performed under the first lock acquisition to
        //      account for time elapsed since the last reschedule.
        //
        // See update_cpu_stats_segment for the full set of coherency rules.
        //
        // It is not yet known whether the CPU is transitioning to/from idle or the
        // processing rate is changing. Simply advance the CPU stats to reflect the
        // elapsed idle time or normalized busy time at the last known processing rate
        // since the last update.
        // SAFETY: `queue_lock_` is held.
        unsafe {
            self.update_cpu_stats_segment(
                now,
                Self::to_cpu_stats_segment_type(curr_is_idle),
                self.processing_rate(),
            )
        };

        // Update the energy consumption accumulators for the current task and
        // processor.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        unsafe {
            self.update_estimated_energy_consumption(
                current_thread,
                now,
                boot_ticks,
                actual_runtime_ns,
            )
        };

        // Update the used time slice before evaluating the next task. Scale the
        // actual runtime of a deadline task by the relative performance of the CPU,
        // effectively increasing the capacity of the task in proportion to the
        // performance ratio. The remaining time slice may become negative due to
        // scheduler overhead.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let is_deadline =
            unsafe { SchedulerState::profile_ref(current_state).effective_profile().is_deadline() };
        // SAFETY: `queue_lock_` is held and `current_thread` is the thread running on this CPU.
        unsafe {
            self.account_fair_starvation(
                now,
                current_thread,
                curr_is_idle,
                is_deadline,
                actual_runtime_ns,
            )
        };
        let scaled_runtime = if is_deadline {
            // SAFETY: `queue_lock_` is held.
            unsafe { self.scale_down(actual_runtime_ns) }
        } else {
            actual_runtime_ns
        };
        // SAFETY: `current_thread`'s lock is held exclusively.
        unsafe {
            (*current_state).time_slice_used_ns += scaled_runtime;
        }

        // Adjust the rate of the current thread when fair bandwidth demand changes.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        if unsafe {
            Self::is_thread_adjustable(current_state, curr_is_idle)
                && self.weight_total() != self.scheduled_weight_total()
                && (*current_state).remaining_time_slice_ns().raw_value() > 0
                && (*current_state).finish_time.raw_value() > now.raw_value()
        } {
            let _trace_adjust_rate = local_ktrace_begin_scope!(
                DETAILED,
                "adjust_rate",
                "total runtime" => total_runtime_ns
            );
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe {
                self.set_scheduled_weight_total(self.weight_total());
                self.adjust_fair_bandwidth(current_thread, now);
                let target_preemption = (*current_state).remaining_time_slice_ns() + now;
                let target_preemption = core::cmp::max(target_preemption, now);
                let target_preemption =
                    core::cmp::min(target_preemption, (*current_state).finish_time);
                self.set_target_preemption_time_ns(target_preemption);
            }
        }

        // Use a small epsilon to avoid tripping the consistency check due to
        // rounding when scaling the time slice.
        let time_slice_epsilon = sched_ns(100);
        // SAFETY: `current_thread`'s lock is held exclusively.
        let timeslice_expired = unsafe {
            now.raw_value() >= (*current_state).finish_time.raw_value()
                || (*current_state).remaining_time_slice_ns().raw_value()
                    <= time_slice_epsilon.raw_value()
        };

        // Check the consistency of the target preemption time and the current time
        // slice.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        unsafe {
            debug_assert!(
                now < self.target_preemption_time_ns() || timeslice_expired,
                "cpu={} capacity_ns={} deadline_ns={}\n\
                 finish_time                   ={:16}\n\
                 now                           ={:16}\n\
                 target_preemption_time_ns     ={:16}\n\
                 start_of_current_time_slice_ns={:16}\n\
                 total_runtime_ns              ={:16}\n\
                 actual_runtime_ns             ={:16}\n\
                 time_slice_ns                 ={:16}\n\
                 time_slice_used_ns            ={:16}\n\
                 remaining_time_slice_ns       ={:16}",
                current_cpu,
                if is_deadline {
                    SchedulerState::profile_ref(current_state)
                        .effective_profile()
                        .deadline()
                        .capacity_ns
                        .raw_value()
                } else {
                    0
                },
                if is_deadline {
                    SchedulerState::profile_ref(current_state)
                        .effective_profile()
                        .deadline()
                        .deadline_ns
                        .raw_value()
                } else {
                    0
                },
                (*current_state).finish_time.raw_value(),
                now.raw_value(),
                self.target_preemption_time_ns().raw_value(),
                self.start_of_current_time_slice_ns().raw_value(),
                total_runtime_ns.raw_value(),
                actual_runtime_ns.raw_value(),
                (*current_state).time_slice_ns.raw_value(),
                (*current_state).time_slice_used_ns.raw_value(),
                (*current_state).remaining_time_slice_ns().raw_value()
            );
        }

        // Bank the runtime of the current thread since the last reschedule (or PI update, which
        // also resets `last_started_running`) toward its expected runtime estimate, and fold the
        // banked runtime into the estimate when the thread's time slice has expired or it is
        // blocking. The time since the start of the slice is not used: it is not reset when the
        // current thread continues mid-slice and would be banked again at the next reschedule.
        // This happens before the migration and removal decisions below so that they, and
        // anything that reserves the thread's demand on its way out, see the estimate including
        // the slice that just ended.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let current_is_blocking =
            unsafe { !curr_is_idle && (*current_state).state != ThreadState::Ready };
        let mut folded = false;
        if !curr_is_idle {
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe {
                self.bank_runtime(current_state, actual_runtime_ns);
                if timeslice_expired || current_is_blocking {
                    self.fold_expected_runtime(
                        current_state,
                        current_queue_state,
                        current_is_blocking,
                    );
                    folded = true;
                }
            }
        }

        // If the current thread needs to be migrated, remove it for migration. A thread is
        // migrated when its affinity no longer permits this CPU, or when it is CPU-bound and this
        // CPU's capacity is saturated while a larger CPU could accommodate it.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let current_is_migrating = unsafe {
            self.needs_migration_local(current_state)
                || (!curr_is_idle
                    && self.should_migrate_for_demand(current_state, now, timeslice_expired))
        };
        if current_is_migrating {
            // A thread leaving for another CPU closes its sample as well.
            if !folded {
                // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                unsafe { self.fold_expected_runtime(current_state, current_queue_state, false) };
            }
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe { self.remove(now, current_thread, INVALID_CPU) };
        }

        // Select the next thread to run.
        //
        // WARNING: This method temporarily drops the queue lock during work stealing,
        // when there are no threads in the run queue and the current thread is no
        // longer in the running state. Do not split updates to different values
        // across this call that need to be coherently read from another CPU and
        // synchronized using the queue lock. Doing so creates an incomplete critical
        // section that can result in incoherent reads of the values updated in
        // different acquisitions of the queue lock.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let mut next_thread_result =
            unsafe { self.evaluate_next_thread(now, current_thread, current_is_migrating) };

        // Update the outgoing thread's runtime stats only when switching away from
        // it (before dropping `queue_lock_` for work stealing or lock juggling).
        // When `current_thread` continues running (either continuing its current
        // slice or starting a new slice without leaving the CPU), it never enters
        // the run queue and its runtime stats remain in `THREAD_RUNNING`.
        if !curr_is_idle && next_thread_result.thread != current_thread {
            // SAFETY: `current_thread` is valid and both `current_thread`'s lock and
            // `queue_lock_` are held.
            unsafe {
                Thread::update_runtime_stats_ptr(current_thread, (*current_state).state);
            }
        }

        if next_thread_result.status == EvaluateStatus::StealWork {
            // Release the queue lock while attempting to steal work, leaving IRQs
            // disabled. Latch our scale up factor to use while determining whether or
            // not we can steal a given thread before we drop our lock.
            // SAFETY: `queue_lock_` is held on entry; we latch `processing_rate` before
            // unlocking `queue_lock_`, assert the `ChainLockTransaction` is active while
            // stealing work, and re-acquire `queue_lock_` afterward.
            let stolen = unsafe {
                let rate = self.processing_rate();
                self.unlock_queue();
                let _ = ChainLockTransaction::assert_active();
                let stolen = self.steal_work(now, rate);
                self.lock_queue();
                stolen
            };

            if !stolen.thread.is_null() {
                next_thread_result = EvaluateResult::selected(stolen);
            } else {
                // SAFETY: `self`'s `this_cpu` is initialized by `PerCpu::init` for any active
                // `Scheduler`, so `(self.this_cpu() as usize) < PerCpu::processor_count()`.
                next_thread_result = EvaluateResult::selected(DequeueResult {
                    thread: unsafe { PerCpu::get(self.this_cpu()) }.idle_power_thread.thread_ptr(),
                    mono_start_time_ns: SchedTime::from_raw(0),
                    mono_finish_time_ns: SchedTime::from_raw(0),
                });
            }
        }

        debug_assert!(!next_thread_result.thread.is_null());
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        debug_assert!(!unsafe { (*current_queue_state).in_queue() });

        // Flush pending preemptions.
        // SAFETY: `current_thread` is valid and running on the current CPU with IRQs disabled.
        let ps = unsafe { &*Thread::preemption_state_ptr(current_thread) };
        let preempts_pending = ps.preempts_pending();
        mp::reschedule(preempts_pending, 0);
        ps.preempts_pending_clear();

        // If the `next_thread` is not the same as the current thread, we will need to
        // (briefly) drop the scheduler's queue lock in order to acquire the next
        // thread's lock exclusively. If we have selected the same thread as before,
        // we can skip this step.
        //
        // If we do need to acquire `next_thread`'s lock, we use the same chain lock
        // token that was used to acquire `current_thread`'s lock. We know this is safe
        // because:
        //
        // TODO(johngro): THIS IS NOT SAFE - FIX THIS COMMENT
        //
        // This turned out to not be safe after all. The deadlock potential below is
        // why we need to switch to the special "scheduler" token at the start of the
        // operation.
        //
        // While there cannot be any cycles in this individual operation (trivial to
        // show since there are two different locks here), deadlock is still possible.
        //
        // The flow is:
        // 1) T0 is running on CPU X, and is locked entering a reschedule operation.
        // 2) T1 is selected as the next thread to run, and is being locked
        //    exclusively (after dropping the scheduler's lock). At the same time:
        // 3) T2 is running on CPU Y, and is blocking on an OWQ which currently has T0
        //    as the owner. T1 has been selected as the new owner.
        // 4) T2 and the queue have been locked by the BAAO operation.
        // 5) T1 is the start of the new owner chain and is locked.
        // 6) The next step in the BAAO locking is to lock the old owner chain,
        //    starting from T0.
        //
        // So:
        // X has T0 and wants T1.
        // Y has T1 and wants T0.
        //
        // CPU Y is in a sequence which obeys the backoff protocol, so as long as its
        // token value > X's token value, Y will back off and we will be OK. If not,
        // however, we deadlock. The reschedule operation cannot backoff and drop
        // T0's lock, so it is stuck trying to get T1 from Y.
        //
        // TODO(johngro): END TODO
        //
        // 1) `current_thread` is currently running. Because of this, we know that it
        //    is the target node of its PI graph.
        // 2) `next_thread` is currently READY, which means it is also the target node
        //    of its PI graph.
        // 3) PI graphs always have exactly one target node.
        // 4) Therefore, current and next cannot be members of the same graph, and can
        //    both be acquired unconditionally.
        //
        // WARNING: This block temporarily drops the queue lock to acquire the next
        // thread's lock. Do not split updates to different values across this call
        // that need to be coherently read from another CPU and synchronized using the
        // queue lock. Doing so creates an incomplete critical section that can result
        // in incoherent reads of the values updated in different acquisitions of the
        // queue lock.
        let next_thread = next_thread_result.thread;
        if current_thread != next_thread {
            // The ChainLockTransaction we were in when we entered `reschedule_common` has
            // already been finalized. We need to restart it in order to obtain new
            // locks.
            // SAFETY: The caller entered `reschedule_common` with an active
            // `ChainLockTransaction` holding `current_thread`'s lock.
            let token = unsafe { ChainLockTransaction::assert_active() };
            ChainLockTransaction::active_ref(&token)
                .restart(clt_tag!("Scheduler::RescheduleCommon (restart)"), &token);

            // Release the queue lock, acquire the next thread lock, and re-acquire the
            // queue lock. While the queue lock is unlocked, a PI operation or affinity
            // change can update the next thread's state, since these operations could
            // already hold the next thread's lock while waiting for the queue lock.
            // These operations are obligated to reschedule this CPU if they invalidate
            // the next thread's state, such that a different thread should run or the
            // current CPU is no longer in the affinity mask. However, since the next
            // thread is no longer in the run queue, it cannot be discovered and stolen
            // by another CPU while the queue lock is unlocked.
            // SAFETY: `queue_lock_` is held on entry and `next_thread` is a valid
            // runnable or idle thread selected by `evaluate_next_thread` / `steal_work`.
            unsafe {
                self.unlock_queue();
                let _ = ChainLockTransaction::assert_active();
                // Acquire the lock without backing off using an explicit retry loop
                // because the current thread's lock is held and ChainLock::Acquire
                // asserts that no chain locks are currently held to avoid misuse in
                // the general case.
                let next_lock = thread_get_lock(next_thread);
                while !(*next_lock).try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::No,
                    &token,
                ) {
                    Self::arch_yield();
                }
                self.lock_queue();
            }
            // All of the locks needed to complete the reschedule are held.
            ChainLockTransaction::finalize(&token);
        }

        // Update the state of the current and next thread.
        // SAFETY: `next_thread` is valid and its lock is held (either because
        // `next_thread == current_thread` or because we acquired it above), and
        // `queue_lock_` is held.
        unsafe {
            let token = ChainLockTransaction::assert_active();
            let next_lock = thread_get_lock(next_thread);
            (*next_lock).assert_acquired(&token);
            self.assert_in_scheduler(next_thread);
        }

        // Keep `next_state` as a raw pointer `*mut SchedulerState` to avoid creating
        // aliasing `&mut SchedulerState` references when `current_thread == next_thread`
        // or across helper calls. (The accessor is a constant offset from `next_thread`,
        // so it is computed unconditionally and folds into addressing modes.)
        // SAFETY: `next_thread` is valid.
        let next_state = unsafe { Thread::scheduler_state_raw(next_thread) };
        // Reuse the idle flag latched for `current_thread` when the same thread was
        // selected; otherwise read `next_thread`'s flags once.
        let next_is_idle = if next_thread == current_thread {
            curr_is_idle
        } else {
            // SAFETY: `next_thread` is valid.
            unsafe { Thread::is_idle_ptr(next_thread) }
        };

        // Convert from variable time to monotonic time if necessary.
        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe { next_thread_result.update_thread_timeline() };

        // If the next thread was just stolen from another CPU, finish associating it
        // with this CPU and scheduler.
        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe {
            let next_queue_state = Thread::scheduler_queue_state_raw(next_thread);
            if (*next_queue_state).disposition() == QueueDisposition::Stolen {
                debug_assert_eq!((*next_state).state, ThreadState::Ready);
                debug_assert_ne!((*next_state).curr_cpu, current_cpu);
                debug_assert_eq!((*next_queue_state).stolen_by, current_cpu);
                debug_assert!(!next_thread_result.is_updated_pending());
                self.insert(now, next_thread, Placement::Association);
            }
            debug_assert_eq!((*next_queue_state).disposition(), QueueDisposition::Associated);
        }

        let mut need_context_switch = false;
        if current_thread != next_thread {
            need_context_switch = true;
            // Update stall contributions of the current and next thread.
            // SAFETY: `current_thread` and `next_thread` are valid, live, distinct, and locked
            // (`current_thread` on entry, `next_thread` acquired above); interrupts are disabled
            // on the calling CPU per `reschedule_common_helper`'s precondition (giving exclusive
            // access to both threads' `memory_stall_state_`, as `next_thread` is not running
            // while its lock is held); `next_thread` is being switched to on this CPU; and by
            // `ThreadStallState`'s safety invariant, if `next_thread` is `Stalling` its
            // `last_cpu` is `< PerCpu::processor_count()`.
            unsafe { crate::stall::apply_context_switch(current_thread, next_thread) };

            // If the current thread is not the idle thread and not migrating, return it
            // to the run queue or remove its bookkeeping, depending on whether it is
            // READY.
            if !curr_is_idle && !current_is_migrating {
                // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                if unsafe { (*current_state).state } == ThreadState::Ready {
                    let placement = if timeslice_expired {
                        Placement::Insertion
                    } else {
                        Placement::Preemption
                    };
                    // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                    unsafe { self.queue_thread(current_thread, placement, now) };
                } else {
                    // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                    unsafe { self.remove_thread_locked(now, current_thread) };
                }
            }
        }

        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe {
            (*next_state).state = ThreadState::Running;
            (*next_state).last_cpu = current_cpu;
            debug_assert_eq!((*next_state).curr_cpu, current_cpu);
            self.set_active_thread(next_thread);

            // Keep track of the weight of the active thread, since it is not in the run
            // queue contributing to the min_weight subtree invariant.
            let next_ep = SchedulerState::profile_ref(next_state).effective_profile();
            let active_thread_weight = if !next_is_idle && next_ep.is_fair() {
                next_ep.weight
            } else {
                SchedWeight::max()
            };
            self.set_active_thread_weight(active_thread_weight);

            // Handle any pending migration work.
            Thread::call_migrate_fn_locked_ptr(next_thread, MigrateStage::Restore);
        }

        RustRescheduleResult {
            need_context_switch,
            timeslice_expired,
            current_is_migrating,
            next_thread,
            curr_is_idle,
            next_is_idle,
        }
    }
}

/// Reset this CPU's preemption timer to fire at `deadline`.
///
/// `now` is the time that was latched when the CPU entered the scheduler.
///
/// # Safety
/// Must be called with interrupts disabled.
// Keep out of line so timer/platform programming does not expand `reschedule_common`'s frame.
#[inline(never)]
unsafe fn preempt_reset(now: zx_types::zx_instant_mono_t, deadline: zx_types::zx_instant_mono_t) {
    let _trace = local_ktrace_begin_scope!(
        DETAILED,
        "preempt_reset",
        "now" => now,
        "deadline" => deadline,
    );
    // Setting a preemption time that's prior to the point at which the CPU
    // entered the scheduler indicates at worst a bug, or at best a wasted
    // reschedule.
    //
    // What do we mean by wasted reschedule? When leaving the scheduler, if the
    // preemption timer was set to a point prior to entering the scheduler, it
    // will immediately fire once we've re-enabled interrupts. When it fires,
    // we'll then re-enter the scheduler (provided that preemption is not
    // disabled) without running the current task for any appreciable amount of
    // time. Instead, we should have set the preemption timer to a point that's
    // after the latched entry time and avoided an unnecessary interrupt and trip
    // through the scheduler.
    //
    // TODO(https://fxbug.dev/42182770): For now, simply count the number of times
    // this happens. Once we have eliminated all causes of "preemption time in
    // the past" (whether they are bugs or simply missed optimization
    // opportunities) replace this counter with a `debug_assert!`.
    //
    // Aside from simple bugs, how can we end up with a preemption time that's
    // earlier than the time at which we last entered the scheduler? Consider the
    // case where the current thread, A, is blocking and the run queue contains
    // just one thread, B, that's deadline scheduled and whose finish time has
    // already elapsed. In other words, B's finish time is earlier than the time
    // at which we last entered the scheduler. In this case, we'll end up
    // scheduling B and setting the preemption timer to B's finish time. Longer
    // term, we should consider resetting or reactivating all eligible tasks whose
    // finish times would be earlier than the point at which we entered the
    // scheduler. See also `COUNTER_DEADLINE_PAST`.
    if deadline < now {
        COUNTER_PREEMPT_PAST.add(1);
    }
    // SAFETY: Interrupts are disabled by the caller, and `PerCpu::get_current()` returns the
    // calling CPU's `PerCpu`, so this is the current CPU's timer queue.
    unsafe { PerCpu::get_current().timer_queue.preempt_reset(InstantMono(deadline)) };
}

impl Scheduler {
    /// Updates bandwidth reservation cache and power level control during reschedule.
    ///
    /// Returns the monotonic deadline to clamp this CPU's preemption timer to when a downward OPP
    /// transition was deferred by hysteresis and this CPU owns the hold wakeup.
    ///
    /// # Safety
    ///
    /// - `self` must be the current CPU's `Scheduler` with interrupts disabled and `queue_lock`
    ///   held **untracked** (via `lock_queue` / `QueueLockGuard`, not via lockdep-tracked
    ///   `ksync::lock!`) (`TA_REQ(queue_lock)`).
    /// - No other scheduler `queue_lock` or power-controller lock may be held on the current CPU.
    /// - Caller invariants must tolerate `queue_lock` being temporarily released and re-acquired.
    unsafe fn reschedule_power_control(
        &self,
        now: SchedTime,
        next_is_idle: bool,
    ) -> Option<SchedTime> {
        let mut down_hold_deadline = None;
        // SAFETY: `self`'s `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // After the current thread has been potentially removed from this
            // scheduler, clear or prune the bandwidth demand cache and re-evaluate the
            // current power level.
            // SAFETY:
            // - `self`'s `queue_lock_` is held by the caller, satisfying the `# Safety`
            //   preconditions of `critical_deadline_queue()` and `deadline_queue()`.
            // - `self.state` holds initialized `RunQueue` fields, and `queue_lock_` prevents
            //   concurrent mutation or `&mut RunQueue` aliasing while dereferencing those
            //   pointers to `&RunQueue` for `is_empty()`.
            let clear_cache = unsafe {
                next_is_idle
                    && (*self.critical_deadline_queue()).is_empty()
                    && (*self.deadline_queue()).is_empty()
            };
            // SAFETY: `self`'s `queue_lock_` is held exclusively, synchronizing access
            // to `bandwidth_reservation_cache`.
            let utilization_to_remove = unsafe {
                let cache = &mut (*self.state.get()).bandwidth_reservation_cache;
                let removed = if clear_cache { cache.clear() } else { cache.prune(now) };
                if removed > SchedUtilization::from_raw(0) {
                    self.export_reservation_tids();
                }
                removed
            };
            if utilization_to_remove > SchedUtilization::from_raw(0) {
                local_ktrace_instant!(
                    QUEUE,
                    "clear/prune",
                    "utilization_to_remove" => utilization_to_remove,
                );
                // SAFETY: `self`'s `queue_lock_` is held.
                unsafe {
                    self.update_total_deadline_utilization(SchedUtilization::from_raw(
                        -utilization_to_remove.raw_value(),
                    ));
                }
            }

            // Expire variable demand reservations. These are pruned by time only, never cleared
            // on idle: carrying a periodic thread's demand across the idle gap between its jobs
            // is their purpose. The cache keeps its own total, so only the exported values need
            // refreshing when something expired.
            // SAFETY: `self`'s `queue_lock_` is held exclusively.
            let variable_expired =
                unsafe { (*self.state.get()).variable_reservation_cache.prune(now) };
            if variable_expired > SchedUtilization::from_raw(0) {
                // SAFETY: `self`'s `queue_lock_` is held.
                unsafe { self.trace_fair_demand() };
            }

            // Bypass down-scale hysteresis when entering suspend or CPU offline so the domain can
            // drop immediately without arming a preemption timer on a halting CPU.
            // SAFETY: `self` is an initialized `Scheduler`.
            let hysteresis_mode = if next_is_idle && unsafe { self.has_pending_power_work() } {
                DownscaleHysteresisMode::Bypass
            } else {
                DownscaleHysteresisMode::Allow { now }
            };

            // SAFETY: Caller guarantees `self`'s `queue_lock_` is held untracked with interrupts
            // disabled, no other `queue_lock_` or power-controller lock is held on the current CPU,
            // and caller invariants tolerate `queue_lock_` being temporarily released and
            // re-acquired by `send_pending_power_level_request`.
            unsafe {
                // Evaluate changing the processing rate when the required utilization
                // moves outside the bounds of the current power level. All of the
                // processors in the same domain must be re-evaluated to determine whether
                // an actual rate change should occur.
                down_hold_deadline = self.power_level_control_reevaluate_if_needed(hysteresis_mode);

                // Send a pending power level request before updating the processing rate.
                //
                // WARNING: This call temporarily drops the queue lock when calling the
                // fast-path power level controller. Do not split updates to different
                // values across this call that need to be coherently read from another CPU
                // and synchronized using the queue lock. Doing so creates an incomplete
                // critical section that can result in incoherent reads of the values
                // updated in different acquisitions of the queue lock.
                let reschedule_mask = self.send_pending_power_level_request();
                if reschedule_mask != 0 {
                    // Reschedule the other CPUs affected by the power level change. The
                    // current CPU is filtered out by `mp::reschedule`.
                    mp::reschedule(reschedule_mask, 0);
                }
            }
        }
        down_hold_deadline
    }

    /// Computes the next preemption time for `result.next_thread`.
    ///
    /// # Safety
    /// The caller must ensure `self`'s `queue_lock_` and `next_thread`'s lock are
    /// held (`TA_REQ(queue_lock_, next_thread->get_lock())`), `current_thread` is a
    /// valid `Thread` pointer, and `result` was produced by
    /// `reschedule_common_helper` for this reschedule.
    unsafe fn calculate_preemption_time(
        &self,
        current_thread: *mut Thread,
        result: &RustRescheduleResult,
        now: SchedTime,
        processing_rate_updated: bool,
        down_hold_deadline: Option<SchedTime>,
    ) -> SchedTime {
        let next_thread = result.next_thread;
        // SAFETY: `next_thread` is valid.
        let next_state_ptr = unsafe { Thread::scheduler_state_raw(next_thread) };
        let next_is_idle = result.next_is_idle;
        let timeslice_expired = result.timeslice_expired;

        // SAFETY: `queue_lock_` is held and `next_thread` was selected to run on this CPU.
        unsafe { self.update_fair_starvation_clock(now, next_thread, next_is_idle) };

        // Each path below must set the preemption time.
        // TODO(eieio): Debug assert that the value set is >= now.
        let mut preemption_time_ns;

        if next_is_idle {
            let _trace_stop_preemption = local_ktrace_begin_scope!(DETAILED, "idle");
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe {
                (*next_state_ptr).last_started_running = now;

                // If there are no tasks to run in the future or there is idle/power work to
                // perform, disable the preemption timer. Otherwise, set the preemption
                // time to the earliest eligible time.
                let target = if self.has_pending_power_work() {
                    SchedTime::from_raw(zx_types::ZX_TIME_INFINITE)
                } else {
                    self.get_next_eligible_time()
                };
                self.set_target_preemption_time_ns(target);
                target
            };
            preemption_time_ns = target;
        } else if timeslice_expired || current_thread != next_thread {
            let trace_start_preemption = local_ktrace_begin_scope!(DETAILED, "next_slice");

            // Re-compute the time slice and ideal preemption time for the new thread
            // based on the latest state.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe {
                let target = self.next_thread_timeslice(next_thread, now);
                self.set_target_preemption_time_ns(target);
                // Update the incoming thread's runtime stats to record the amount of time
                // that it spent in the run queue when switching to a different thread.
                if current_thread != next_thread {
                    Thread::update_runtime_stats_ptr(next_thread, (*next_state_ptr).state);
                }
                (*next_state_ptr).last_started_running = now;
                self.set_start_of_current_time_slice_ns(now);
                self.set_scheduled_weight_total(self.weight_total());
                target
            };

            // Adjust the preemption time to account for a deadline thread becoming
            // eligible before the current time slice expires.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            preemption_time_ns = unsafe {
                if SchedulerState::profile_ref(next_state_ptr).effective_profile().is_fair() {
                    self.clamp_fair_to_deadline(target, now)
                } else {
                    self.clamp_deadline_to_relief(
                        self.clamp_to_earlier_deadline(target, next_thread),
                        now,
                    )
                }
            };
            debug_assert!(preemption_time_ns <= target);

            ktrace::end_scope!(
                trace_start_preemption,
                "preemption_time" => preemption_time_ns,
                "target preemption time" => target,
            );

            // Emit a flow end event to match the flow begin event emitted when the
            // thread was enqueued. Emitting in this scope ensures that thread just
            // came from the run queue (and is not the idle thread).
            // SAFETY: `next_thread` is valid and its lock is held.
            let (flow_id, tid) =
                unsafe { ((*next_state_ptr).flow_id, Thread::tid_ptr(next_thread)) };
            local_ktrace_flow_end!(
                FLOW,
                "sched_latency",
                flow_id,
                "tid" => tid,
            );
        } else {
            let trace_continue = local_ktrace_begin_scope!(DETAILED, "continue");
            debug_assert_eq!(current_thread, next_thread);

            // Update the target preemption time for consistency with the updated CPU
            // processing rate.
            // TODO(eieio): Eventually update the effective bandwidth for all threads.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            unsafe {
                if processing_rate_updated
                    && SchedulerState::profile_ref(next_state_ptr).effective_profile().is_deadline()
                {
                    let target = self.next_thread_timeslice(next_thread, now);
                    self.set_target_preemption_time_ns(target);
                }
            }

            // The current thread should continue to run. A throttled deadline thread
            // might become eligible before the current time slice expires. Figure out
            // whether to set the preemption time earlier to switch to the newly
            // eligible thread.
            //
            // The preemption time should be set earlier when either:
            //   * Current is a fair thread and a deadline thread will become eligible
            //     before its time slice expires.
            //   * Current is a deadline thread and a deadline thread with an earlier
            //     deadline will become eligible before its time slice expires.
            //
            // Note that the target preemption time remains set to the ideal
            // preemption time for the current task, even if the preemption timer is set
            // earlier. If a task that becomes eligible is stolen before the early
            // preemption is handled, this logic will reset to the original target
            // preemption time.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe { self.target_preemption_time_ns() };
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            preemption_time_ns = unsafe {
                if SchedulerState::profile_ref(next_state_ptr).effective_profile().is_fair() {
                    self.clamp_fair_to_deadline(target, now)
                } else {
                    self.clamp_deadline_to_relief(
                        self.clamp_to_earlier_deadline(target, next_thread),
                        now,
                    )
                }
            };
            debug_assert!(preemption_time_ns <= target);

            ktrace::end_scope!(
                trace_continue,
                "preemption_time" => preemption_time_ns,
                "target preemption time" => target,
            );
        }

        // Make sure the bandwidth demand cache will get pruned if there are
        // remaining valid entries.
        // SAFETY: `self`'s `queue_lock_` is held.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self`'s `queue_lock_` is held exclusively.
            preemption_time_ns = unsafe {
                let state = self.state.get();
                let clamped = (*state)
                    .bandwidth_reservation_cache
                    .clamp_to_next_finish_time(preemption_time_ns);
                // Variable reservations must expire on time even while this CPU is idle, since an
                // unexpired reservation keeps the domain's processing rate up.
                (*state).variable_reservation_cache.clamp_to_next_finish_time(clamped)
            };
            // Ensure a deferred OPP down-scale re-evaluates on time even while this CPU is idle
            // or running a long fair slice, unless entering suspend/offline. Intentionally not
            // canceled via IPI if a peer later clears the hold before `deadline`: at worst that
            // causes one harmless early wakeup that re-evaluates and returns to idle/running.
            if let Some(deadline) = down_hold_deadline {
                // SAFETY: `self` is an initialized `Scheduler`.
                let pending_power_work = next_is_idle && unsafe { self.has_pending_power_work() };
                if !pending_power_work {
                    preemption_time_ns = core::cmp::min(preemption_time_ns, deadline);
                }
            }
        }

        debug_assert_ne!(preemption_time_ns, SchedTime::min());
        preemption_time_ns
    }

    /// Completes the post-context-switch lock handoff on the current CPU.
    ///
    /// # Safety
    /// - Interrupts must be disabled on the current CPU.
    /// - An active `ChainLockTransaction` on the current CPU must hold both
    ///   `previous_thread`'s lock and `current_thread`'s lock with the reserved
    ///   scheduler token (`TA_REQ(chainlock_transaction_token)`,
    ///   `TA_REL(previous_thread()->get_lock())`).
    /// - `saved_state` must belong to a live, stack-pinned `ChainLockTransaction`
    ///   on `current_thread`'s stack.
    unsafe fn lock_handoff_internal(saved_state: &SavedState, current_thread: *mut Thread) {
        debug_assert!(crate::arch_rs::ints_disabled());
        // SAFETY: Interrupts are disabled, so `curr_cpu_num()` is stable and its
        // `Scheduler` is initialized.
        let scheduler = unsafe { scheduler_get(crate::arch_rs::curr_cpu_num()) };
        // SAFETY: Interrupts are disabled and `scheduler` is the current CPU's
        // initialized `Scheduler`. `previous_thread` is only accessed on the local
        // CPU with interrupts disabled, so a relaxed load + store suffices without
        // an atomic RMW.
        let previous_thread = unsafe {
            let prev = (*(*scheduler).state.get())
                .previous_thread
                .load(core::sync::atomic::Ordering::Relaxed);
            (*(*scheduler).state.get())
                .previous_thread
                .store(core::ptr::null_mut(), core::sync::atomic::Ordering::Relaxed);
            prev
        };
        debug_assert!(!previous_thread.is_null());
        debug_assert!(previous_thread != current_thread);

        // SAFETY: The caller guarantees that an active `ChainLockTransaction` holds
        // both `previous_thread`'s lock and `current_thread`'s lock with the
        // reserved token, and that `saved_state` belongs to a live, stack-pinned
        // `ChainLockTransaction` on `current_thread`'s stack.
        unsafe {
            let token = ChainLockTransaction::assert_active();
            let prev_lock = thread_get_lock(previous_thread);
            let curr_lock = thread_get_lock(current_thread);
            (*prev_lock).assert_acquired(&token);
            (*curr_lock).assert_held(&token);
            ChainLockTransaction::active_ref(&token).assert_num_locks_held(2);
            ChainLockTransaction::restore_state(*saved_state);
            (*curr_lock).sync_token(&token);
            (*prev_lock).sync_token(&token);
            (*prev_lock).release(&token);
        }
    }

    /// Performs the architecture and VMM context switch from `current_thread` to
    /// `next_thread` and completes the lock handoff when `current_thread` resumes.
    ///
    /// # Safety
    /// - `self` must be the current CPU's `Scheduler`, with interrupts disabled,
    ///   `queue_lock_` unlocked, and the calling CPU's kernel architectural and
    ///   per-CPU state initialized.
    /// - `current_thread` and `next_thread` must be distinct (`current_thread !=
    ///   next_thread`) pointers to live, valid `Thread`s whose locks are both held
    ///   exclusively by the active `ChainLockTransaction` on the current CPU using the
    ///   reserved scheduler token (`saved_state`), with no conflicting `ChainLockProof`
    ///   or live references (`&` or `&mut`) to either thread's lock-protected state.
    /// - `current_thread` must be the calling CPU's current thread, and `next_thread`
    ///   must be ready to run (not running on any CPU) with a valid initialized
    ///   `ArchThread` (valid saved context-switch stack frame, extended/FPU/vector
    ///   state, canonical segment bases, and validated debug state) and remain live
    ///   for as long as it is installed as the calling CPU's current thread.
    /// - `saved_state` must refer to a `ChainLockTransaction` pinned on
    ///   `current_thread`'s stack across the context switch.
    unsafe fn context_switch(
        &self,
        current_thread: *mut Thread,
        next_thread: *mut Thread,
        saved_state: &SavedState,
        end_inner_trace: Option<ktrace::KTraceScope<'static, 0>>,
        end_outer_trace: Option<&mut dyn ktrace::ErasedScope>,
    ) {
        // SAFETY: Both `current_thread` and `next_thread` are distinct, valid, live `Thread`s
        // whose locks are held exclusively by the caller with no live `&` or `&mut` references to
        // either thread's `context_switch_fn` (or lock-protected state), interrupts are disabled
        // on `self`'s CPU, and registered `context_switch_fn` callbacks cannot obtain a second
        // `ChainLockProof` for their locked thread without `unsafe` and do not access
        // `context_switch_fn` re-entrantly.
        let (current_aspace, next_aspace) = unsafe {
            // Trace the activation of the next thread before context switching.
            sched_trace_context_switch(current_thread, next_thread, self.this_cpu());

            // We invoke the context switch functions before context switching, so that
            // they have a chance to correctly perform the actions required. Doing so
            // after context switching may lead to an invalid CPU state.
            Thread::call_context_switch_fn_locked_ptr(current_thread);
            Thread::call_context_switch_fn_locked_ptr(next_thread);

            // Notes about Thread aspace rules:
            //
            // Typically, it is only safe for the current thread to access its aspace
            // member directly, as only a running thread can change its own aspace, and
            // if a thread is running, then its process must also be alive and therefore
            // its aspace must also be alive.
            //
            // Context switching is a bit of an edge case. The current thread is
            // becoming the next thread. Both aspaces must still be alive (even if the
            // current thread is in the process of becoming rescheduled for the very
            // last time as it exits), and neither one can change its own aspace right
            // now (they are not really running).
            //
            // Because of this, it should be OK for us to directly access the aspaces
            // during the context switch, without needing to either check the thread's
            // state, or add any references to the VmAspace object.
            (thread::active_aspace(current_thread), thread::active_aspace(next_thread))
        };
        if current_aspace != next_aspace {
            // SAFETY: Interrupts are disabled, and `current_aspace != next_aspace`. A running
            // thread's `Thread::aspace` is the user address space loaded in hardware (kept so by
            // `vmm::set_active_aspace` and by this switch), so `current_aspace` is loaded on this
            // CPU and kept alive across its final switch (see `Thread::aspace` rule #6).
            // `next_thread`'s process (or, for a kernel thread, the caller that attached the
            // aspace) keeps `next_aspace` initialized (`Type::User` or `Type::LowKernel`) and
            // alive while it is loaded, i.e. until the next switch away from `next_thread`. Both
            // references are only used for the duration of the call.
            unsafe {
                crate::vm::vmm::context_switch(current_aspace.as_ref(), next_aspace.as_ref());
            }
        }

        stats::inc_context_switches();

        // Prevent the scheduler durations from spanning the context switch.
        // Some context switches do not resume within this method on the other
        // thread, which results in unterminated durations. All of the callers
        // with durations tail-call this method, so terminating the duration
        // here should not cause significant inaccuracy of the outer duration.
        // The inner scope is owned and ends on drop; the outer scope is owned by the
        // C++ caller and ended through its erased callback.
        drop(end_inner_trace);
        if let Some(scope) = end_outer_trace {
            scope.end();
        }

        if SCHEDULER_QUEUE_TRACING_ENABLED {
            let arg0: u64 = 0;
            let arg1: u64 = core::cmp::min(self.this_cpu() as u64, 0xF) << 16;
            ktrace::cpu_instant!(
                "kernel:probe",
                "tqe_afinish",
                "arg0" => arg0,
                "arg1" => arg1,
            );
        }

        // SAFETY: Interrupts are disabled, `self` is the current CPU's `Scheduler` with
        // initialized per-CPU and kernel architectural state, `current_thread` (this
        // CPU's current thread, with no conflicting `ChainLockProof` or live borrow of
        // its lock-protected state) and `next_thread` (distinct, not running on any CPU,
        // with a valid initialized `ArchThread`, and remaining live while installed as
        // current thread) are both locked with the reserved scheduler token saved in
        // `saved_state`. After `crate::arch_rs::arch_context_switch` returns on
        // `current_thread`'s stack, `current_thread` is a valid non-null pointer to the
        // newly switched-to live current thread with interrupts disabled (guaranteeing
        // exclusive access to its `rseq_accessor_`), and `Self::lock_handoff_internal`
        // looks up the new CPU's `Scheduler` rather than using `self` or `next_thread`.
        unsafe {
            // Time for the context switch. Before actually performing the switch,
            // record the current thread as the "previous thread" for the next thread
            // becoming scheduled. The next thread needs to know which thread preceded
            // it in order to drop its lock before unwinding, and our current stack is
            // not going to be available to it.
            debug_assert!(
                (*self.state.get())
                    .previous_thread
                    .load(core::sync::atomic::Ordering::Relaxed)
                    .is_null()
            );
            (*self.state.get())
                .previous_thread
                .store(current_thread, core::sync::atomic::Ordering::Relaxed);
            crate::arch_rs::arch_context_switch(current_thread, next_thread);

            // We made it to the other side of the switch. We have switched stacks, so
            // the local variable meanings have become redefined.
            //
            // ++ The value of `current_thread` after the context switch is the value of
            //    `next_thread` before the switch.
            // ++ The value of `next_thread` after the context switch is the thread that
            //    the new `current_thread` context-switched to the last time it ran
            //    through here. We don't even know if this thread exists now, so its
            //    value is junk.
            // ++ The value of `current_thread` before the switch has been stashed in
            //    this scheduler's `previous_thread` member.

            // If the new current thread has a restartable sequence registered, we
            // need to signal the thread to check for the restartable sequence before
            // it returns to userspace.
            ThreadPtr::from_raw(current_thread)
                .unwrap_unchecked()
                .signal_check_restartable_sequence_if_needed();

            // We need to drop the old current thread's lock, while continuing to hold
            // the new current thread's lock as we unwind.
            // `Self::lock_handoff_internal` will take care of dropping the previous
            // `current_thread`'s lock.
            Self::lock_handoff_internal(saved_state, current_thread);
        }
    }

    /// Common logic for reschedule API.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `self` is the current CPU's `Scheduler` with interrupts disabled and
    ///   `queue_lock_` not held (`TA_EXCL(queue_lock_)`).
    /// - `current_thread` is the current CPU's active thread (`current_get()`),
    ///   and its lock is the only lock held by an active, finalized
    ///   `ChainLockTransaction`
    ///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`), with
    ///   no conflicting `ChainLockProof` or live borrow of `current_thread`'s
    ///   lock-protected state.
    pub(super) unsafe fn reschedule_common(
        &self,
        current_thread: *mut Thread,
        end_outer_trace: Option<&mut dyn ktrace::ErasedScope>,
        timeslice: RescheduleTimeslice,
    ) {
        let mut trace = local_ktrace_begin_scope!(DETAILED, "reschedule_common");
        debug_assert_eq!(current_thread, thread::current_get());
        let current_cpu = crate::arch_rs::curr_cpu_num();
        debug_assert_eq!(current_cpu, self.this_cpu());

        // No spinlocks should be held as we come into a reschedule operation. Only
        // the current thread's lock should be held.
        debug_assert_eq!(crate::arch_rs::ops::num_spinlocks_held(), 0);
        debug_assert!(!crate::arch_rs::blocking_disallowed());

        // SAFETY: The caller guarantees an active `ChainLockTransaction` on the
        // current CPU.
        let token = unsafe { ChainLockTransaction::assert_active() };
        ChainLockTransaction::active_ref(&token).assert_num_locks_held(1);
        stats::inc_reschedules();

        // Prepare for rescheduling by backing up the chain lock context and switching
        // to the special "sched token" which we use during reschedule operations in
        // order to guarantee that we will win arbitration with other active
        // transactions which are not reschedule operations. We will restore this
        // context at the end of the operation (whether we context switched or not).
        //
        // Verify `current_thread`'s lock is the held lock before switching to the
        // reserved token, since `sync_token` cannot check ownership against the
        // prior token afterward.
        // SAFETY: `current_thread` is valid and its lock is held by the active
        // transaction per the caller's contract.
        let curr_lock = unsafe {
            let curr_lock = thread_get_lock(current_thread);
            (*curr_lock).assert_held(&token);
            curr_lock
        };
        let saved_state = ChainLockTransaction::save_state_and_use_reserved_token(&token);
        // SAFETY: `curr_lock` is valid and held by the active transaction, which
        // now uses the reserved token.
        unsafe {
            (*curr_lock).sync_token(&token);
        }

        // Process all threads in the `save_state_list`. We do this before performing any
        // other reschedule operation.
        // SAFETY: Interrupts are disabled, `queue_lock_` is not held, and the active
        // transaction holds the reserved scheduler token.
        unsafe {
            self.process_save_state_list();
        }

        // SAFETY: `self` is valid, interrupts are disabled, and `queue_lock` is
        // not currently held.
        unsafe {
            self.lock_queue();
        }

        if timeslice == RescheduleTimeslice::Expire {
            // `current_thread`'s lock has been held continuously since `yield_thread` checked
            // `is_fair()`, so no other CPU could change its profile to deadline before
            // `queue_lock_` was acquired above.
            // SAFETY: `current_thread`'s lock and `self`'s `queue_lock_` are both held
            // exclusively, so no other CPU can concurrently read or write `effective_profile`,
            // `time_slice_ns`, or `time_slice_used_ns`.
            unsafe {
                let current_state = Thread::scheduler_state_raw(current_thread);
                debug_assert!(
                    SchedulerState::profile_ref(current_state).effective_profile().is_fair()
                );
                (*current_state).time_slice_used_ns = (*current_state).time_slice_ns;
            }
        }

        // Sample the current time after acquiring the queue lock to avoid large skews
        // between accounting based on now and trace events that should occur
        // approximately now.
        let now_ticks = sample_mono_time_and_boot_ticks();
        let now = now_ticks.mono_time;
        let boot_ticks = now_ticks.boot_ticks;

        // SAFETY: `self`'s `queue_lock_` and `current_thread`'s lock are held with the
        // reserved scheduler token.
        let result = unsafe { self.reschedule_common_helper(current_thread, now, boot_ticks) };

        let next_thread = result.next_thread;
        let (curr_is_idle, next_is_idle) = (result.curr_is_idle, result.next_is_idle);
        // SAFETY: `self` is the current CPU's `Scheduler` with interrupts disabled, `queue_lock`
        // is held untracked (acquired via `self.lock_queue()` above), no other `queue_lock`
        // or power-controller lock is held on the current CPU (`num_spinlocks_held() == 0` on
        // entry), and `reschedule_common` tolerates `queue_lock` being temporarily released and
        // re-acquired before updating the processing rate and CPU stats below.
        let down_hold_deadline = unsafe { self.reschedule_power_control(now, next_is_idle) };

        // Update the current processing rate only after any uses in the reschedule
        // path above to ensure the scale is applied consistently over the interval
        // between reschedules (i.e. not earlier than the requested update).
        //
        // Updating the processing rate also results in updating the target preemption
        // time below when the current thread is deadline scheduled.
        //
        // TODO(eieio): Shed load when total utilization is above the processing rate.
        // SAFETY: `self`'s `queue_lock_` is held.
        let (previous_processing_rate, processing_rate_updated) =
            unsafe { (self.processing_rate(), self.update_processing_rate()) };

        // CRITICAL: Maintain Coherency of Idle and Busy States
        //
        // Apply the following rules:
        //
        //   2. Transition Update: If the CPU's idle state changes, upon re-acquiring
        //      the lock, stats MUST be updated again using FRESH time samples.
        //   3. Processing Rate Update: If the CPU's processing rate changes, upon
        //      re-acquiring the lock, stats MUST be updated again using FRESH time
        //      samples.
        //
        // See `update_cpu_stats_segment` for the full set of coherency rules.
        //
        // The queue lock has been released and re-acquired one or more times, each of
        // which may have been interposed by another CPU sampling the critical values
        // and forward projecting idle or normalized busy time. If there is transition
        // to/from idle or the processing rate changed while non-idle, advance the CPU
        // stats to cover the segment since the initial update.
        self.set_idle(next_is_idle);
        if next_is_idle != curr_is_idle || (!curr_is_idle && processing_rate_updated) {
            // SAFETY: `queue_lock_` is held.
            unsafe {
                self.update_cpu_stats_segment(
                    sample_mono_time(),
                    Self::to_cpu_stats_segment_type(curr_is_idle),
                    previous_processing_rate,
                );
            }
        }

        // SAFETY: `queue_lock_` and `next_thread`'s lock are held, and the state
        // pointer and idle flag were latched from `next_thread` by the helper.
        let preemption_time_ns = unsafe {
            self.calculate_preemption_time(
                current_thread,
                &result,
                now,
                processing_rate_updated,
                down_hold_deadline,
            )
        };
        // SAFETY: Interrupts are disabled on `current_cpu`.
        unsafe {
            preempt_reset(now.raw_value(), preemption_time_ns.raw_value());
        }

        // Assert that there is no path beside running the idle thread can leave the
        // preemption timer unarmed. However, the preemption timer may or may not be
        // armed when running the idle thread.
        // SAFETY: Interrupts are disabled on `current_cpu`, and `PerCpu::get_current()` returns
        // the calling CPU's `PerCpu`, so this is the current CPU's timer queue.
        debug_assert!(next_is_idle || unsafe { PerCpu::get_current().timer_queue.preempt_armed() });

        // Almost done, we need to handle the actual context switch (if any).
        if result.need_context_switch {
            // SAFETY: Both `current_thread` and `next_thread` are locked, and
            // `queue_lock` is held prior to `self.unlock_queue()`.
            unsafe {
                local_ktrace_instant!(
                    DETAILED,
                    "switch_threads",
                    "total threads" => self.runnable_task_count(),
                    "total weight" => self.weight_total().raw_value(),
                    "current thread time slice" =>
                        (*Thread::scheduler_state_raw(current_thread)).remaining_time_slice_ns(),
                    "next thread time slice" =>
                        (*Thread::scheduler_state_raw(next_thread)).remaining_time_slice_ns(),
                );
                self.trace_thread_queue_event(ktrace::intern_string!("tqe_astart"), next_thread);
                // Release queue lock before context switching.
                self.unlock_queue();

                // Finish the migration of the current thread, if pending.
                if result.current_is_migrating {
                    let target_cpu =
                        Self::find_active_scheduler_for_thread(current_thread, |thread, target| {
                            // The target can be this CPU: an affinity migration whose
                            // soft-affinity targets deactivated in the meantime falls back to
                            // hard affinity, and a demand-driven migration can find the larger
                            // CPU it was aiming for filled up. The thread is then simply
                            // re-inserted here and runs after the next reschedule.
                            // Sample under `target`'s `queue_lock_` so `insert` cannot move
                            // `fair_affine_transform` backward.
                            target.insert(sample_mono_time(), thread, Placement::Migration);
                        });
                    if target_cpu == current_cpu {
                        // The thread stayed on `current_cpu`: skip `MigrateStage::Save`, and
                        // send a self-IPI (`mp::reschedule` masks out the local CPU) so
                        // `current_cpu` re-evaluates its run queue after the context switch
                        // below.
                        mp::reschedule_self();
                    } else {
                        Thread::call_migrate_fn_locked_ptr(current_thread, MigrateStage::Save);
                        mp::reschedule(cpu_num_to_mask(target_cpu), 0);
                    }
                }
            }

            // SAFETY: `self` is `current_cpu`'s `Scheduler` with interrupts disabled,
            // `queue_lock_` unlocked above, and kernel/per-CPU architectural state
            // initialized; `current_thread` (`current_get()`) and `next_thread`
            // (distinct runnable/idle thread selected by `reschedule_common_helper`,
            // not running on any CPU, with a valid initialized `ArchThread`, remaining
            // live while installed as current thread) are both locked exclusively under
            // `saved_state` (pinned on `current_thread`'s stack) with no conflicting
            // `ChainLockProof` or live `&`/`&mut` borrow of either thread's
            // lock-protected state.
            unsafe {
                self.context_switch(
                    current_thread,
                    next_thread,
                    &saved_state,
                    trace.take(),
                    end_outer_trace,
                );
            }
        } else {
            // Restore the transaction state and drop the queue lock before unwinding.
            // Verify `curr_lock` is still the sole lock held under the reserved
            // token before restoring the saved token and syncing it back.
            ChainLockTransaction::active_ref(&token).assert_num_locks_held(1);
            // SAFETY: `saved_state` is valid, `curr_lock` is valid and held by the
            // active transaction, and `queue_lock` is held on `self`.
            unsafe {
                (*curr_lock).assert_held(&token);
                ChainLockTransaction::restore_state(saved_state);
                (*curr_lock).sync_token(&token);
                self.unlock_queue();
            }
        }
    }
}

/// Releases the lock held by the previous and current threads after a context
/// switch. This must be called by trampoline routines at some point before
/// jumping to the current thread's entry point.
///
/// # Safety
/// Must be called on thread trampoline entry with interrupts disabled and an
/// active `ChainLockTransaction` holding both `previous_thread`'s and
/// `current_thread`'s locks with the reserved scheduler token.
pub(crate) unsafe fn trampoline_lock_handoff() {
    // SAFETY: The thread trampoline runs with the transaction registered by the
    // reschedule that switched to this thread.
    let token = unsafe { ChainLockTransaction::assert_active() };

    // Construct the fake chainlock transaction we will be restoring. It should:
    //
    // 1) Not attempt to register itself with the per-cpu data structure. There
    //    should already be a registered CLT, and attempting to instantiate a new
    //    one using the typical constructor would trigger an ASSERT. This should
    //    look like a transaction which had been sitting on a stack, but swapped
    //    out using `save_state_and_use_reserved_token` at some point in the past.
    // 2) Report that there are currently two locks held (because there are).
    //    We have the previously running thread's lock, and the current (new)
    //    thread's lock held (obtained by `Scheduler::reschedule_common`).
    // 3) Report that the transaction has been finalized, as it would have been
    //    had we come in via `Scheduler::reschedule_common`.
    let tx = ChainLockTransaction::new_unregistered(clt_tag!("Trampoline"), 2, true);

    // Assert that the current thread's lock was "acquired" here. It was
    // actually acquired during the context switch from
    // `Scheduler::reschedule_common`, but we now need to release it before letting
    // the new thread run. The currently registered CLT should be using the
    // scheduler token that was used to acquire the new thread's lock during
    // `Scheduler::reschedule_common`.
    let current_thread = thread::current_get();
    // SAFETY: `current_thread` is valid and its lock is held by the active
    // `ChainLockTransaction` with the reserved scheduler token.
    let curr_lock = unsafe { thread_get_lock(current_thread) };
    // SAFETY: `curr_lock` is valid and held by the active transaction.
    unsafe {
        (*curr_lock).assert_acquired(&token);
    }

    // Now perform our lock handoff. This will release our previous
    // thread's lock, and restore the transaction we just instantiated as
    // the active transaction, and replace the current thread's lock's
    // token with the new non-scheduler token.
    let saved_state = tx.save_state_initial(&token);
    // SAFETY: `tx` stays at this stack address (it is not moved after
    // `save_state_initial`), interrupts are disabled, and both `previous_thread`'s
    // and `current_thread`'s locks are held with the reserved token.
    unsafe {
        Scheduler::lock_handoff_internal(&saved_state, current_thread);

        // Finally, we just need to release the current thread's lock and we
        // are finished.
        (*curr_lock).release(&token);
    }
}
