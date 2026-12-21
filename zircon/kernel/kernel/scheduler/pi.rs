// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::profile::{
    BaseProfile, EffectiveProfile, InheritedProfileValues, ProfileUpdate, QueueDisposition,
    SchedulerState, WaitQueueInheritedSchedulerState,
};
use super::{
    COUNTER_UPDATE_IN_TRANSITION, K_DEFAULT_FAIR_PERIOD, K_MINIMUM_FAIR_CAPACITY,
    LOCAL_KTRACE_LEVEL, Placement, QueueLockGuard, SchedDuration, SchedTime, SchedUtilization,
    SchedWeight, Scheduler, pi_target_eligibility_enabled, sample_mono_time_and_boot_ticks,
    sched_trace_context_switch, scheduler_get, thread_blocking_wait_queue, thread_disposition,
    thread_name,
};
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    ChainLockProof, ChainLockTransaction, ChainLockTransactionToken, assert_transaction_active,
};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::kernel::scheduler_state::ThreadStateKind as ThreadState;
use crate::kernel::thread::{Thread, eager_resched_disable_count, preempt_disable_count};
use crate::kernel::types::{INVALID_CPU, cpu_num_to_mask};
use crate::kernel::wait_queue::WaitQueueBase;
use crate::ktrace;
use core::ptr::NonNull;

// Counts the number of deadline PI joins in which the lag equation left the
// target with less remaining time slice than it had before the join and the
// target's remaining time slice was preserved instead. See
// `join_deadline_pi_nodes`.
define_kcounter!(
    COUNTER_PI_JOIN_SLICE_PRESERVED_COUNT,
    "scheduler.pi.join-slice-preserved.count",
    Sum
);

// Counts the total time slice (ns) granted by `join_deadline_pi_nodes` beyond
// what the lag equation produced, i.e. the positive lag injected to keep PI
// targets eligible.
define_kcounter!(
    COUNTER_PI_JOIN_SLICE_PRESERVED_TIME,
    "scheduler.pi.join-slice-preserved.time",
    Sum
);

/// Provides accessors that abstract the distinction between a thread's
/// `SchedulerState` and an owned wait queue's `WaitQueueInheritedSchedulerState`
/// when working with generic methods that operate on an upstream type and a
/// target type, where each type might be either a `Thread` or an
/// `OwnedWaitQueue`.
pub(super) trait PiNodeState {
    /// Whether the node is a thread (as opposed to an `OwnedWaitQueue` or a test
    /// node). Per-thread statistics are recorded only for thread nodes so that a
    /// join propagating through intermediate queue nodes is counted once.
    const IS_THREAD: bool;
    /// The node's current effective profile (base profile combined with any
    /// inherited profile).
    fn effective_profile(&self) -> EffectiveProfile;
    /// Start of the node's current activation period (eligible time). For
    /// deadline nodes this is `finish_time - relative deadline`.
    fn start_time(&self) -> SchedTime;
    fn set_start_time(&mut self, val: SchedTime);
    /// End of the node's current activation period (absolute deadline for
    /// deadline nodes). Must be strictly greater than `start_time`.
    fn finish_time(&self) -> SchedTime;
    fn set_finish_time(&mut self, val: SchedTime);
    /// Total time slice (capacity) granted for the current activation period.
    fn time_slice_ns(&self) -> SchedDuration;
    fn set_time_slice_ns(&mut self, val: SchedDuration);
    /// Portion of `time_slice_ns` already consumed in the current period. The
    /// PI code adjusts this, rather than `time_slice_ns`, when it transfers
    /// remaining bandwidth between nodes so that `time_slice_ns` continues to
    /// reflect the capacity of the effective profile.
    fn time_slice_used_ns(&self) -> SchedDuration;
    fn set_time_slice_used_ns(&mut self, val: SchedDuration);

    /// Time slice remaining in the current period. Never negative after a PI
    /// update; see the clamping in `join_deadline_pi_nodes`.
    fn remaining_time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns() - self.time_slice_used_ns()
    }
}

/// Asserts `node.start_time() < node.finish_time()` in debug builds, reporting
/// the node's times and `deadline_ns` on failure.
#[inline]
fn debug_assert_pi_start_before_finish<N: PiNodeState>(
    label: &str,
    node: &N,
    deadline_ns: SchedDuration,
) {
    debug_assert!(
        node.start_time() < node.finish_time(),
        "{label}: start_time={} finish_time={} deadline_ns={}",
        node.start_time().raw_value(),
        node.finish_time().raw_value(),
        deadline_ns.raw_value()
    );
}

impl PiNodeState for SchedulerState {
    const IS_THREAD: bool = true;
    fn effective_profile(&self) -> EffectiveProfile {
        *self.effective_profile()
    }
    fn start_time(&self) -> SchedTime {
        self.start_time
    }
    fn set_start_time(&mut self, val: SchedTime) {
        self.start_time = val;
    }
    fn finish_time(&self) -> SchedTime {
        self.finish_time
    }
    fn set_finish_time(&mut self, val: SchedTime) {
        self.finish_time = val;
    }
    fn time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns
    }
    fn set_time_slice_ns(&mut self, val: SchedDuration) {
        self.time_slice_ns = val;
    }
    fn time_slice_used_ns(&self) -> SchedDuration {
        self.time_slice_used_ns
    }
    fn set_time_slice_used_ns(&mut self, val: SchedDuration) {
        self.time_slice_used_ns = val;
    }
}

// OwnedWaitQueues have no base profile (only inherited values) which get turned
// into an effective profile on demand by `get_effective_profile` during a PI
// interaction. We can get away with this because OWQs:
//
// 1) Cannot exist in any collections where their position is determined by
//    effective profile (otherwise we would need to remove and re-insert the
//    node in the collection during an update).
// 2) Cannot contribute to a scheduler's bookkeeping (because OWQs are not
//    things which get scheduled).
impl PiNodeState for WaitQueueInheritedSchedulerState {
    const IS_THREAD: bool = false;
    fn effective_profile(&self) -> EffectiveProfile {
        self.get_effective_profile()
    }
    fn start_time(&self) -> SchedTime {
        self.start_time
    }
    fn set_start_time(&mut self, val: SchedTime) {
        self.start_time = val;
    }
    fn finish_time(&self) -> SchedTime {
        self.finish_time
    }
    fn set_finish_time(&mut self, val: SchedTime) {
        self.finish_time = val;
    }
    fn time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns
    }
    fn set_time_slice_ns(&mut self, val: SchedDuration) {
        self.time_slice_ns = val;
    }
    fn time_slice_used_ns(&self) -> SchedDuration {
        self.time_slice_used_ns
    }
    fn set_time_slice_used_ns(&mut self, val: SchedDuration) {
        self.time_slice_used_ns = val;
    }
}

// Threads contain internal storage which holds their "effective profile", the
// combination of their base profile and all of their inherited profile
// pressure.
//
// Owned wait queues don't have quite the same arrangement. They themselves
// have no base profile, and their effective profile is really only their
// inherited deadline profile (if any), or the total of their inherited fair
// weight (if there is no inherited deadline). They do not explicitly maintain
// storage for their effective profile.
//
// When we get to this point in profile propagation, however, we need to be able
// to compute 3 things:
//
// 1) The effective profile of the target node before recomputing it because of
//    the change in profile pressure.
// 2) The effective profile of the target node after recomputing it because of
//    the change in profile pressure (note that this is the same for OWQs, but
//    not threads).
// 3) The effective profile of the upstream node which gave rise to the change
//    in target profile pressure.
//
// `PiNodeState::effective_profile` provides a uniform way to compute an OWQ's
// effective profile from its IPVs or retrieve a thread's existing effective
// profile.

/// Returns a pointer to `owq`'s inherited scheduler state storage.
///
/// # Panics
/// Panics if `owq`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// `owq`'s lock must be held by the active `ChainLockTransaction` with no conflicting
/// `ChainLockProof` or live borrow of its `inherited_scheduler_state_storage` `KCell`.
#[inline]
unsafe fn owq_inherited_state(owq: &OwnedWaitQueue) -> NonNull<WaitQueueInheritedSchedulerState> {
    // SAFETY: `owq`'s lock is held by the caller with no conflicting proof or borrow, and the
    // proof is dropped immediately after reading the pointer.
    unsafe { ChainLockProof::assume_held_unchecked(owq) }
        .inherited_scheduler_state_storage()
        .expect("OwnedWaitQueue has inherited scheduler state storage")
}

// Handle all of the common tasks associated with each of the possible PI
// interactions. The outline of this is:
//
// 1) If the target is an active thread (meaning either running or runnable),
//    we need to:
// 1.1) Enter the scheduler's queue lock.
// 1.2) If the thread is active, but not actually running, remove the target
//      thread from its scheduler's run queue if it is in the queue.
// 1.3) Now update the thread's effective profile.
// 1.4) Apply any changes in the thread's effective profile to its scheduler's
//      bookkeeping.
// 1.5) Update the dynamic parameters of the thread.
// 1.6) Either re-insert the thread into its scheduler's run queue (if it was
//      READY AND in the queue) or adjust its scheduler's preemption time (if it
//      was RUNNING).
// 1.7) Release the scheduler's queue lock, then trigger a reschedule of the
//      thread's CPU.
// 2) If the target is either an OwnedWaitQueue, or a thread which is not
//    active:
// 2.1) Recompute the target's effective profile, adjust the target's position
//      in its wait queue if the target is a thread which is currently
//      blocked in a wait queue.
// 2.2) Recompute the target's dynamic scheduler parameters.

/// Common priority inheritance handler for a target `Thread`.
///
/// # Safety
/// The caller must ensure that:
/// - `PerCpu::initialize_boot` and first-thread construction have completed on the calling CPU, so
///   the current CPU has a valid, live current `Thread` with an initialized preemption state.
/// - `thread` points to a valid, initialized `Thread` whose lock is held exclusively by an active
///   `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token, thread->get_lock())`). The
///   transaction need not be finalized and may hold additional `ChainLock`s (for example, the rest
///   of a PI chain).
/// - Interrupts are disabled (`QueueLockGuard` and `Scheduler::reschedule_mask` require interrupts
///   disabled), preemption is disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`, not merely a timeslice
///   extension, so `Scheduler::reschedule_mask` defers local preemption while `thread`'s lock
///   remains held; `EagerReschedDisable` is not required), and no scheduler `queue_lock_` is held
///   (`TA_EXCL(queue_lock_)`).
/// - `update_dynamic_params` preserves interrupts disabled, a non-zero preemption disable count,
///   `thread`'s held `ChainLock`, and the set of held scheduler `queue_lock_`s (neither releasing
///   `scheduler`'s nor acquiring another).
/// - If `thread` is blocked in a wait queue, that wait queue's lock must also
///   be held in the active `ChainLockTransaction`.
/// - No other `ChainLockProof` or guard for `thread`, or for the wait queue it is blocked in, may
///   be used to access the state its lock protects during the call (one may be live, as long as
///   nothing obtained through it is used until the call returns, and no reference obtained
///   through it may be held across the call).
unsafe fn pi_common_thread<F>(
    thread: *mut Thread,
    update: ProfileUpdate<'_>,
    update_dynamic_params: F,
) where
    F: FnOnce(&mut SchedulerState, &EffectiveProfile, &EffectiveProfile, PiTargetContext),
{
    let _trace = local_ktrace_begin_scope!(COMMON, "Pi::Common(Thread)");
    debug_assert!(
        preempt_disable_count() > 0 || eager_resched_disable_count() > 0,
        "pi_common_thread requires preemption disabled via a disable count",
    );
    // SAFETY: `thread` is valid and its lock is held by the caller.
    let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };
    // SAFETY: `thread`'s lock is held exclusively by the caller.
    let (curr_cpu, thread_state) = unsafe { ((*state_ptr).curr_cpu, (*state_ptr).state) };
    if curr_cpu != INVALID_CPU {
        debug_assert!(
            thread_state == ThreadState::Running || thread_state == ThreadState::Ready,
            "Unexpected target_ state {} for tid {}",
            thread_state as u32,
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { Thread::tid_ptr(thread) },
        );
        // SAFETY: `curr_cpu` is a valid CPU number, interrupts are disabled, and
        // `queue_lock_` is not already held.
        let scheduler = unsafe { scheduler_get(curr_cpu) };
        let queue_guard = unsafe { QueueLockGuard::acquire(scheduler) };
        // SAFETY: `scheduler` is non-null, aligned, live, and initialized (from
        // `scheduler_get(curr_cpu)`), `queue_guard` holds its `queue_lock_` on the current CPU,
        // `thread` is valid and its lock is held by the caller, and no live `&mut` aliases
        // `scheduler`'s state/run queues or any queued or active thread's `Thread`,
        // `ThreadProfile`, `SchedulerState`, or `SchedulerQueueState`.
        unsafe {
            (*scheduler).validate_invariants();
            (*scheduler).assert_in_scheduler(thread);
        }

        // Sample the current time after acquiring the queue lock to avoid large
        // skews under contention.
        let now = sample_mono_time_and_boot_ticks();

        // Keep track of the original disposition. See SchedulerQueueState for
        // more details on how the disposition and thread state indicate which
        // operations are permitted on the thread and its associated scheduler
        // bookkeeping.
        // SAFETY: `thread` is valid and both `thread`'s lock and `queue_lock_` are held.
        let disposition = unsafe { thread_disposition(thread) };
        debug_assert!(
            disposition != QueueDisposition::Unassociated,
            "Found unassociated thread {} with tid {} in state {}, curr_cpu is: {curr_cpu}",
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { thread_name(thread) },
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { Thread::tid_ptr(thread) },
            thread_state as u32,
        );

        if thread_state == ThreadState::Ready {
            if disposition == QueueDisposition::Enqueued {
                // SAFETY: `thread` is enqueued in `scheduler` and both locks are held.
                unsafe { (*scheduler).erase_from_queue(thread) };
            } else {
                COUNTER_UPDATE_IN_TRANSITION.add(1);
            }
        } else {
            let trace_update = local_ktrace_begin_scope!(
                COMMON,
                "Update Timeslice",
                // SAFETY: `scheduler` is valid and initialized.
                "target cpu" => unsafe { (*scheduler).this_cpu() },
            );
            debug_assert!(disposition == QueueDisposition::Associated);

            // Update the time slice before updating other bookkeeping.
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let actual_runtime_ns = core::cmp::max(
                now.mono_time - unsafe { (*state_ptr).last_started_running },
                SchedDuration::from_raw(0),
            );
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let was_deadline =
                unsafe { SchedulerState::profile_ref(state_ptr).effective_profile().is_deadline() };
            let scaled_actual_runtime_ns = unsafe {
                if was_deadline {
                    (*scheduler).scale_down(actual_runtime_ns)
                } else {
                    actual_runtime_ns
                }
            };

            // SAFETY: Both `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            unsafe {
                // The run segment that ends here is accounted for the fair starvation check now,
                // while the thread still has the profile it ran with: `reschedule_common` only
                // sees the time since `last_started_running`, which is reset below.
                (*scheduler).account_fair_starvation(
                    now.mono_time,
                    thread,
                    false,
                    was_deadline,
                    actual_runtime_ns,
                );
                (*state_ptr).runtime_ns += actual_runtime_ns;
                (*state_ptr).time_slice_used_ns += scaled_actual_runtime_ns;
                (*state_ptr).last_started_running = now.mono_time;
                // The run segment that ends here is otherwise invisible to the expected
                // runtime estimator: `reschedule_common` banks the time since
                // `last_started_running`, which was reset just above.
                (*scheduler).bank_runtime(state_ptr, actual_runtime_ns);
                (*(*scheduler).state.get()).start_of_current_time_slice_ns = now.mono_time;
                (*scheduler).update_estimated_energy_consumption(
                    thread,
                    now.mono_time,
                    now.boot_ticks,
                    actual_runtime_ns,
                );
            }
            ktrace::end_scope!(
                trace_update,
                "mono_now" => now.mono_time,
                "boot_ticks" => now.boot_ticks,
                "actual_runtime_ns" => actual_runtime_ns,
            );
        }

        // Atomically apply the profile input update and recompute the effective profile
        // while `thread` is unlinked from any run queue and both locks are held.
        // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
        let old_ep = unsafe { *SchedulerState::profile_ref(state_ptr).effective_profile() };
        // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held, `thread` is
        // unlinked from any run queue or wait queue, and no `SchedulerState` borrow is live.
        unsafe { SchedulerState::apply_thread_profile_update(thread, update) };
        // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
        let new_ep = unsafe { *SchedulerState::profile_ref(state_ptr).effective_profile() };

        // Update the scheduler bookkeeping, if necessary.
        let mut bandwidth_demand_changed = false;
        if disposition == QueueDisposition::Associated || disposition == QueueDisposition::Enqueued
        {
            let mut weight_delta = SchedWeight::from_raw(0);
            let mut utilization_delta = SchedUtilization::from_raw(0);
            let mut critical_utilization_delta = SchedUtilization::from_raw(0);

            if old_ep.is_fair() {
                weight_delta -= old_ep.weight_or(SchedWeight::from_raw(0));
            } else {
                utilization_delta -= old_ep.deadline().utilization;
                if old_ep.critical {
                    critical_utilization_delta -= old_ep.deadline().utilization;
                }
            }
            if new_ep.is_fair() {
                weight_delta += new_ep.weight_or(SchedWeight::from_raw(0));
            } else {
                utilization_delta += new_ep.deadline().utilization;
                if new_ep.critical {
                    critical_utilization_delta += new_ep.deadline().utilization;
                }
            }

            if weight_delta.raw_value() != 0 {
                bandwidth_demand_changed = true;
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    // Use the setter so that the exported shadow read by other CPUs for
                    // placement and work stealing follows the change.
                    let weight_total = (*scheduler).weight_total() + weight_delta;
                    (*scheduler).set_weight_total(weight_total);
                    (*scheduler).update_fair_bandwidth_period(now.mono_time);
                }
            }
            // Only fair threads contribute their runtime estimate to the CPU's variable
            // demand: move it in or out when the effective discipline changes.
            if old_ep.is_fair() != new_ep.is_fair() {
                bandwidth_demand_changed = true;
                // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
                unsafe {
                    let expected_runtime_ns = (*state_ptr).expected_runtime_ns;
                    let delta = if new_ep.is_fair() {
                        expected_runtime_ns
                    } else {
                        SchedDuration::from_raw(-expected_runtime_ns.raw_value())
                    };
                    (*scheduler).update_total_expected_runtime(delta);
                }
            }
            if utilization_delta.raw_value() != 0 {
                bandwidth_demand_changed = true;
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    (*scheduler).update_total_deadline_utilization(utilization_delta);
                }
            }
            // SAFETY: `scheduler`'s `queue_lock_` is held.
            unsafe {
                (*(*scheduler).state.get()).critical_deadline_utilization +=
                    critical_utilization_delta;
            }
        }

        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*(*scheduler).state.get()).weight_total } >= SchedWeight::from_raw(0)
        );
        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*(*scheduler).state.get()).critical_deadline_utilization }
                >= SchedUtilization::from_raw(0)
        );
        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*scheduler).normalized_utilization() } >= SchedUtilization::from_raw(0)
        );

        let ctx = PiTargetContext {
            mono_now: now.mono_time,
            // SAFETY: `scheduler`'s `queue_lock_` is held.
            fair_period: unsafe { (*scheduler).fair_period() },
            in_transition: thread_state == ThreadState::Ready
                && disposition != QueueDisposition::Enqueued,
        };
        // SAFETY: Both `thread`'s lock and `scheduler`'s `queue_lock_` are held, and
        // no other reference to `*state_ptr` is active during `update_dynamic_params`.
        update_dynamic_params(unsafe { &mut *state_ptr }, &old_ep, &new_ep, ctx);

        // A running thread that just went from deadline to fair had its activation reset to
        // the minimum fair capacity (see `reset_pi_fair_activation`). It keeps running, so no
        // reschedule recomputes its time slice before that minimum is consumed; compute the
        // slice for its weight share now, as `next_thread_timeslice` would.
        if thread_state == ThreadState::Running
            && old_ep.is_deadline()
            && new_ep.is_fair()
            && pi_target_eligibility_enabled()
        {
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held, and no
            // reference to its `SchedulerState` is live.
            unsafe {
                let time_slice_ns = (*scheduler).calculate_timeslice(thread);
                (*state_ptr).time_slice_ns = time_slice_ns;
            }
        }

        if thread_state == ThreadState::Ready {
            if disposition == QueueDisposition::Enqueued {
                // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
                unsafe { (*scheduler).queue_thread(thread, Placement::Adjustment, now.mono_time) };
            }
        } else {
            debug_assert!(thread_state == ThreadState::Running);
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let (remaining, finish_time) =
                unsafe { ((*state_ptr).remaining_time_slice_ns(), (*state_ptr).finish_time) };
            if new_ep.is_fair() {
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    let sched_state = (*scheduler).state.get();
                    (*sched_state).target_preemption_time_ns =
                        (*sched_state).start_of_current_time_slice_ns + remaining;
                }
            } else {
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                let scaled_remaining_time_slice_ns = unsafe { (*scheduler).scale_up(remaining) };
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    let sched_state = (*scheduler).state.get();
                    (*sched_state).target_preemption_time_ns = core::cmp::min(
                        (*sched_state).start_of_current_time_slice_ns
                            + scaled_remaining_time_slice_ns,
                        finish_time,
                    );
                }
            }

            // Emit a context switch event to and from the same thread to update the
            // visualized scheduling parameters if the bandwidth demand actually
            // changed.
            if bandwidth_demand_changed {
                // SAFETY: `thread` is valid and its lock is held exclusively.
                unsafe { sched_trace_context_switch(thread, thread, curr_cpu) };
            }
        }

        // Check that target is left in the same disposition.
        // SAFETY: `thread` is valid and both `thread`'s lock and `queue_lock_` are held.
        debug_assert!(disposition == unsafe { thread_disposition(thread) });

        // Validate invariants while holding `queue_lock_`, then release the
        // leaf lock before rescheduling.
        // SAFETY: `scheduler` is non-null, aligned, live, and initialized (from
        // `scheduler_get(curr_cpu)`), `queue_guard` holds its `queue_lock_` on
        // the current CPU (preserved by `update_dynamic_params`), and no live
        // `&mut` aliases `scheduler`'s state/run queues or any queued or active
        // thread's `Thread`, `ThreadProfile`, `SchedulerState`, or
        // `SchedulerQueueState` (the `&mut *state_ptr` passed to
        // `update_dynamic_params` has ended).
        unsafe { (*scheduler).validate_invariants() };
        drop(queue_guard);

        // Reschedule to reflect the updated state.
        // SAFETY: Per `pi_common_thread`'s contract (preserved across
        // `update_dynamic_params`), `PerCpu::initialize_boot` has completed,
        // the current CPU has a valid, live current `Thread` with an
        // initialized preemption state, interrupts are disabled, and
        // preemption is disabled via a disable count
        // (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`).
        // Therefore `reschedule_mask` defers local preemption and cannot enter
        // `preempt` or `preempt_locked` while `thread`'s lock (and any other
        // locks in the possibly unfinalized transaction) remain held. No
        // `queue_lock_` was held on entry per `TA_EXCL(queue_lock_)`,
        // `update_dynamic_params` acquired none, and `drop(queue_guard)` above
        // released `scheduler`'s `queue_lock_`.
        unsafe {
            Scheduler::reschedule_mask(cpu_num_to_mask(curr_cpu));
        }
    } else {
        // The target thread is not runnable; update its profile and wait-queue position
        // (if blocked) atomically while unlinked from any container.
        // SAFETY: `thread`'s lock is held exclusively by the caller.
        let old_ep = unsafe { *SchedulerState::profile_ref(state_ptr).effective_profile() };
        // SAFETY: `thread` is valid and its lock is held by the caller.
        let wq = unsafe { thread_blocking_wait_queue(thread) };
        if !wq.is_null() {
            // SAFETY: `wq` is the wait queue `thread` is blocked in, both locks are held in the
            // active transaction, and these temporary proofs do not escape the block or alias any
            // live borrow of `thread`'s `SchedulerState`.
            unsafe {
                let token = ChainLockTransaction::assert_active();
                let wq: &WaitQueueBase = &*wq;
                wq.get_lock().assert_acquired(&token);
                let mut wq_proof = ChainLockProof::assume_held_unchecked(wq);
                let mut t_proof = ChainLockProof::assume_held_unchecked(&*thread);
                wq_proof.update_blocked_thread_effective_profile(&mut t_proof, update);
            }
        } else {
            // SAFETY: `thread`'s lock is held exclusively, `thread` is detached, and no
            // `SchedulerState` borrow is live.
            unsafe { SchedulerState::apply_thread_profile_update(thread, update) };
        }
        // SAFETY: `thread`'s lock is held exclusively by the caller.
        let new_ep = unsafe { *SchedulerState::profile_ref(state_ptr).effective_profile() };
        // SAFETY: `thread`'s lock is held exclusively and no other reference to
        // `*state_ptr` is active during `update_dynamic_params`.
        update_dynamic_params(
            unsafe { &mut *state_ptr },
            &old_ep,
            &new_ep,
            PiTargetContext::current_detached(),
        );
    }

    // SAFETY: `thread`'s lock is held exclusively by the caller.
    let finish_time = unsafe { (*state_ptr).finish_time };
    debug_assert!(finish_time.raw_value() >= 0, "finish_time {}", finish_time.raw_value());
}

#[inline]
fn current_sched_time() -> SchedTime {
    SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0)
}

/// Common priority inheritance handler for a target `OwnedWaitQueue`.
///
/// # Panics
/// Panics if `owq`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `owq`'s lock must be held exclusively by an active `ChainLockTransaction` with no conflicting
///   `ChainLockProof` or live borrow of its `inherited_scheduler_state_storage` `KCell` or of the
///   `WaitQueueInheritedSchedulerState` storage it points to.
unsafe fn pi_common_owq<F>(
    owq: &OwnedWaitQueue,
    update_dynamic_params: F,
    old_target_ep: Option<&EffectiveProfile>,
) where
    F: FnOnce(&mut WaitQueueInheritedSchedulerState, &EffectiveProfile, &EffectiveProfile),
{
    let _trace = local_ktrace_begin_scope!(COMMON, "Pi::Common(OwnedWaitQueue)");
    // SAFETY: `owq` is locked exclusively by the caller with no conflicting proof or borrow of its
    // `inherited_scheduler_state_storage` `KCell` or of the `WaitQueueInheritedSchedulerState` it
    // points to (`OwnedWaitQueue`'s field invariant guarantees the storage is valid and initialized
    // while locked).
    let iss = unsafe { owq_inherited_state(owq).as_mut() };
    let new_ep = iss.get_effective_profile();
    let old_ep = old_target_ep.copied().unwrap_or(new_ep);

    update_dynamic_params(iss, &old_ep, &new_ep);

    debug_assert!(iss.finish_time.raw_value() >= 0, "finish_time {}", iss.finish_time.raw_value());
}

/// Scheduler context for updating the dynamic parameters of a PI target node.
#[derive(Clone, Copy)]
pub(super) struct PiTargetContext {
    /// The current monotonic time.
    pub(super) mono_now: SchedTime,
    /// The fair period of the scheduler the target is associated with, or the
    /// default fair period when it is not associated with one (an
    /// `OwnedWaitQueue` node or a blocked thread).
    pub(super) fair_period: SchedDuration,
    /// True when the target is a `Ready` thread that has been dequeued but has
    /// not started running yet (`Associated` or `Stolen` disposition). Such a
    /// thread was selected as eligible and its fair timeline may still be in
    /// variable time with a monotonic update pending, so a fair activation
    /// reset would compare against the wrong timeline and be overwritten.
    pub(super) in_transition: bool,
}

impl PiTargetContext {
    /// A context for a target that is not associated with a scheduler.
    pub(super) fn detached(mono_now: SchedTime) -> Self {
        Self { mono_now, fair_period: K_DEFAULT_FAIR_PERIOD, in_transition: false }
    }

    /// A detached context at the current time.
    fn current_detached() -> Self {
        Self::detached(current_sched_time())
    }
}

/// Resets the dynamic scheduling parameters of a fair `target` to a new
/// activation starting now, making it immediately eligible. The period is the
/// associated scheduler's fair period and the time slice is set to the minimum
/// fair capacity; the actual fair time slice is determined by the scheduler
/// when the target is next scheduled (or immediately by `pi_common_thread` for
/// a running thread).
fn reset_pi_fair_activation<T: PiNodeState>(target: &mut T, ctx: PiTargetContext) {
    target.set_start_time(ctx.mono_now);
    target.set_finish_time(ctx.mono_now + ctx.fair_period);
    target.set_time_slice_ns(K_MINIMUM_FAIR_CAPACITY);
    target.set_time_slice_used_ns(SchedDuration::from_raw(0));
}

// Called when a new edge is added connecting the target of one PI graph (the
// upstream node) to a different PI graph.
//
// At the point that this method is called, propagation of the static profile
// pressure parameters (weight, deadline utilization, and minimum deadline)
// should have already been propagated to `target`, and its `EffectiveProfile`
// updated. This method updates the dynamic scheduling parameters (start time,
// finish time, time slice remaining) of `target` as needed because of the join
// operation.
pub(super) fn join_node_to_pi_graph_impl<U: PiNodeState, T: PiNodeState>(
    upstream: &U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    let upstream_ep = upstream.effective_profile();

    // If our upstream node is fair, then no changes to the target's dynamic
    // deadline scheduling parameters need to be done (since new pressure from a
    // fair thread currently has no effect on deadline utilization). Our
    // target's effective profile has already been updated appropriately, and
    // any scheduler specific side effects will be handled by the active thread
    // path in `pi_common_thread` if the target is an active thread.
    //
    // However, a fair target whose start time is in the future is ineligible:
    // it exhausted its previous activation and is waiting for the next one to
    // begin. Gaining weight does not make it eligible, so the fair thread now
    // waiting on it waits for the remainder of that period as well. When PI
    // target eligibility is enabled, start a new activation now instead. This
    // forgives the target's remaining fair debt (bounded by one fair time
    // slice and absorbed by its fair peers) rather than combining the lags of
    // the target and the upstream, which requires the fair-to-fair dynamic
    // parameter transfer that does not exist yet.
    // TODO(https://fxbug.dev/42182908): Implement fair-to-fair priority
    // inheritance.
    if upstream_ep.is_fair() {
        if pi_target_eligibility_enabled()
            && target_old_ep.is_fair()
            && target_new_ep.is_fair()
            && target_new_ep.weight > target_old_ep.weight
        {
            let ctx = ctx();
            if !ctx.in_transition && target.start_time() > ctx.mono_now {
                reset_pi_fair_activation(target, ctx);
            }
        }
        return;
    }

    // Our upstream node is not a fair node, therefore it must be a deadline
    // node. In addition, no matter what it was before, our target node must now
    // be a deadline node.
    debug_assert!(upstream_ep.is_deadline());
    debug_assert!(target_new_ep.is_deadline());

    // Verify the start/finish times of the upstream node have the required
    // relationship.
    // TODO(https://fxbug.dev/448121736): Start time == finish time.
    debug_assert_pi_start_before_finish(
        "upstream_ep",
        upstream,
        upstream_ep.deadline().deadline_ns,
    );

    if target_old_ep.is_fair() {
        // If target has just now become deadline, we can simply transfer the
        // dynamic deadline parameters from upstream to the target.
        target.set_start_time(upstream.start_time());
        target.set_finish_time(upstream.finish_time());
        target.set_time_slice_ns(upstream.time_slice_ns());
        target.set_time_slice_used_ns(upstream.time_slice_used_ns());
    } else {
        // The target was already a deadline node: recompute its dynamic deadline
        // parameters by composing the two jobs.
        let mono_now = ctx().mono_now;
        join_deadline_pi_nodes(
            upstream,
            target,
            target_old_ep,
            target_new_ep,
            mono_now,
            pi_target_eligibility_enabled(),
        );
    }
}

/// Recomputes the dynamic deadline parameters of a deadline `target` that a
/// deadline `upstream` node has just joined.
///
/// The target's new finish time is the earlier of the two finish times and its
/// remaining time slice is composed by the lag equation: each node's remaining
/// time slice is adjusted by its utilization times the change in its finish
/// time, so that the lag of the composed node is the sum of the lags of its
/// constituents. The composed slice is bounded by the time until the new finish
/// time and by the capacity of the new effective profile.
///
/// When `preserve_target_slice` is set, the composed slice is additionally
/// bounded below by the target's own remaining time slice (within the same
/// bounds). The lag equation produces a result smaller than that, possibly zero
/// or negative, when the target has consumed more of its capacity than its
/// share of the shortened window allows (negative lag relative to the new
/// finish time). Issuing that result would exhaust the target immediately and
/// start its next activation at the new finish time, leaving the lock holder
/// ineligible until the deadline of the thread waiting on it (the convoy in
/// https://fxbug.dev/573204130). The floor is not lag conserving: it grants the
/// target up to `min(remaining period, old remaining slice)` more than the lag
/// equation does, borrowed from the idle time of the CPU and not recovered when
/// the graph splits. It is a bounded stop gap; the lag conserving remedy is to
/// derive a synthetic finish time (and period) from the combined lag instead of
/// inheriting the minimum finish time, which requires decoupling the dynamic
/// period from the effective profile (https://fxbug.dev/574119196).
pub(super) fn join_deadline_pi_nodes<U: PiNodeState, T: PiNodeState>(
    upstream: &U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    mono_now: SchedTime,
    preserve_target_slice: bool,
) {
    let upstream_ep = upstream.effective_profile();
    debug_assert!(upstream_ep.is_deadline());
    debug_assert!(target_old_ep.is_deadline());
    debug_assert!(target_new_ep.is_deadline());

    // Compute the remaining periods of the target and upstream threads.
    let zero = SchedDuration::from_raw(0);
    let target_remaining_period = core::cmp::max(target.finish_time() - mono_now, zero);
    let upstream_remaining_period = core::cmp::max(upstream.finish_time() - mono_now, zero);
    let min_remaining_period = core::cmp::min(target_remaining_period, upstream_remaining_period);

    target.set_finish_time(core::cmp::min(target.finish_time(), upstream.finish_time()));
    target.set_start_time(target.finish_time() - target_new_ep.deadline().deadline_ns);

    // Verify the start/finish times of the target node have the required
    // relationship.
    // TODO(https://fxbug.dev/448121736): Start time == finish time.
    debug_assert_pi_start_before_finish(
        "target_new_ep",
        target,
        target_new_ep.deadline().deadline_ns,
    );

    // TODO(eieio): If a period is expired, the full bandwidth contribution of
    // the respective task is available to the target and downstream, if any.
    let target_remaining_time_slice = target.remaining_time_slice_ns();
    let composed_remaining_time_slice = target_remaining_time_slice
        + upstream.remaining_time_slice_ns()
        + (target_old_ep.deadline().utilization * (min_remaining_period - target_remaining_period))
        + (upstream_ep.deadline().utilization * (min_remaining_period - upstream_remaining_period));

    // Limit the remaining time slice. It cannot be less than zero nor can it
    // be more than the time until the absolute deadline of the combined node
    // or the capacity of the combined node.
    //
    // TODO(johngro): If we did have to clamp the TSR, the amount we clamp by
    // needs to turn into carried lag.
    let target_cap = target_new_ep.deadline().capacity_ns;
    let max_remaining_time_slice = core::cmp::min(min_remaining_period, target_cap);
    let lag_remaining_time_slice =
        composed_remaining_time_slice.clamp(zero, max_remaining_time_slice);

    let new_remaining_time_slice = if preserve_target_slice {
        let preserved_remaining_time_slice =
            core::cmp::min(target_remaining_time_slice, max_remaining_time_slice);
        if preserved_remaining_time_slice > lag_remaining_time_slice {
            if T::IS_THREAD {
                COUNTER_PI_JOIN_SLICE_PRESERVED_COUNT.add(1);
                COUNTER_PI_JOIN_SLICE_PRESERVED_TIME
                    .add((preserved_remaining_time_slice - lag_remaining_time_slice).raw_value());
            }
            preserved_remaining_time_slice
        } else {
            lag_remaining_time_slice
        }
    } else {
        lag_remaining_time_slice
    };

    target.set_time_slice_ns(target_cap);
    target.set_time_slice_used_ns(target_cap - new_remaining_time_slice);
    debug_assert!(
        target.remaining_time_slice_ns() >= zero,
        "capacity={} remaining_time_slice={} remaining_period={}",
        target_cap.raw_value(),
        composed_remaining_time_slice.raw_value(),
        min_remaining_period.raw_value()
    );
}

// Called when an upstream node has its downstream edge removed, splitting it
// from the PI graph it was a member of and becoming the target of a new graph
// in the process.
//
// At the point that this method is called, propagation of the static profile
// pressure parameters (weight, deadline utilization, and minimum deadline)
// should have already been propagated to `target`, and its `EffectiveProfile`
// updated. This method updates the dynamic scheduling parameters (start time,
// finish time, time slice remaining) in both `target` and `upstream` as needed
// because of the split operation.
pub(super) fn split_node_from_pi_graph_impl<U: PiNodeState, T: PiNodeState>(
    upstream: &mut U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    let upstream_ep = upstream.effective_profile();

    // Was the target node a fair node? If so, there is really nothing for us to
    // do here.
    if target_old_ep.is_fair() {
        return;
    }

    debug_assert!(target_old_ep.is_deadline());
    if target_new_ep.is_fair() {
        // If target node is now a fair node, then the upstream node must have
        // been a deadline node. This split operation is what caused the target
        // node to change from deadline to fair, all of the deadline pressure must
        // have been coming from the upstream node. Assert all of this.
        debug_assert!(upstream_ep.is_deadline());
        debug_assert!(
            target_old_ep.deadline().capacity_ns == upstream_ep.deadline().capacity_ns,
            "toep.deadline.capacity={} uep.deadline.capacity={}",
            target_old_ep.deadline().capacity_ns.raw_value(),
            upstream_ep.deadline().capacity_ns.raw_value()
        );
        debug_assert!(
            target_old_ep.deadline().deadline_ns == upstream_ep.deadline().deadline_ns,
            "toep.deadline.deadline={} uep.deadline.deadline={}",
            target_old_ep.deadline().deadline_ns.raw_value(),
            upstream_ep.deadline().deadline_ns.raw_value()
        );

        // Verify the start/finish times of the target node have the required
        // relationship.
        // TODO(https://fxbug.dev/448121736): Start time == finish time.
        debug_assert_pi_start_before_finish(
            "target_old_ep",
            target,
            target_old_ep.deadline().deadline_ns,
        );

        // The upstream node keeps the dynamic parameters of its own activation.
        // While it was blocked nothing wrote them (a join only updates the
        // target), so they still describe its own job: its own relative
        // deadline, its own remaining capacity. If its finish time passed while
        // it was blocked, `update_activation` starts a fresh activation when it
        // is next queued, as for any thread.
        //
        // The target ran under the upstream's deadline on the upstream's
        // capacity, so charge the upstream for what the target consumed since
        // the join. The join gave the target the upstream's capacity and a
        // finish time no later than the upstream's (the earliest of its
        // waiters'), so if the target still holds that activation (same
        // capacity, finish time not later, time slice used not less than the
        // upstream's, which has not changed since), the difference in time
        // slice used is the consumption plus, when the window was compressed
        // to an earlier finish time by a shorter-period waiter, the
        // compression shift `U * (upstream finish - target finish)` that the
        // deadline-to-deadline split moves into time slice used (the lag
        // equation). Subtract the shift so that only consumption is charged;
        // otherwise the longer-period waiter would lose part of its capacity.
        // If the target's parameters are something else, they are not a
        // record of the inherited job and nothing is charged: a target that
        // was between READY and RUNNING when the join landed keeps its fair
        // activation, for example. Adopting the target's parameters wholesale
        // in that case gave a deadline thread a window as long as the fair
        // period (10 ms for a 3 ms deadline on Iris), under which it ran at
        // lower urgency than its profile and, as the upstream of a later
        // deadline-to-deadline join, pushed the composed start time past the
        // other node's finish time and left that node ineligible for
        // milliseconds on an idle CPU (b/577229298). Forgoing the charge there
        // costs the upstream's peers at most one capacity over its current
        // activation; the lag accounting in b/574119196 charges it exactly in
        // every case.
        if target.time_slice_ns() == upstream.time_slice_ns()
            && target.finish_time() <= upstream.finish_time()
            && target.time_slice_used_ns() >= upstream.time_slice_used_ns()
        {
            let zero = SchedDuration::from_raw(0);
            let compression_shift = SchedDuration::from(
                upstream_ep.deadline().utilization
                    * (upstream.finish_time() - target.finish_time()),
            );
            let consumed = core::cmp::max(
                target.time_slice_used_ns() - upstream.time_slice_used_ns() - compression_shift,
                zero,
            );
            upstream.set_time_slice_used_ns(core::cmp::min(
                upstream.time_slice_used_ns() + consumed,
                upstream.time_slice_ns(),
            ));
        }

        if pi_target_eligibility_enabled() {
            // Start a new fair activation now so the target does not wait out
            // the remainder of the deadline activation it just handed over
            // before becoming eligible as a fair thread.
            reset_pi_fair_activation(target, ctx());
        } else {
            // TODO(eieio): Just expire the time slice for now. This should actually
            // be split out the same way as for deadline threads.
            target.set_time_slice_used_ns(target.time_slice_ns());
        }
    } else {
        // OK, the target node is still a deadline node. If the upstream node is a
        // fair node, we don't have to do anything at all. A fair node splitting
        // off from a deadline node should not change the deadline node's dynamic
        // parameters. If the upstream fair node is a thread, it is going to
        // arrive in a new scheduler queue Real Soon Now, and have new dynamic
        // parameters computed for it.
        //
        // If both nodes are deadline nodes, then we need to invoke the lag
        // equation in order to figure out what the new time slice remaining and
        // absolute deadlines are.
        if upstream_ep.is_deadline() {
            // Compute the time until absolute deadline of the target and upstream.
            let mono_now = ctx().mono_now;
            let zero = SchedDuration::from_raw(0);
            let target_remaining_period = core::cmp::max(target.finish_time() - mono_now, zero);
            let upstream_remaining_period = core::cmp::max(upstream.finish_time() - mono_now, zero);

            // Figure out what the uncapped utilization of the combined thread
            // would have been based on the utilizations of the target and
            // upstream nodes after the split. It is important when scaling
            // timeslices to be sure that we divide by a utilization value which
            // is the sum of the two (now separated) utilization values.
            let combined_uncapped_utilization =
                target_new_ep.deadline().utilization + upstream_ep.deadline().utilization;
            let upstream_utilization_ratio = SchedUtilization::from(
                upstream_ep.deadline().utilization / combined_uncapped_utilization,
            );

            let new_upstream_remaining_time_slice = SchedDuration::from(
                upstream_utilization_ratio * target.remaining_time_slice_ns()
                    + upstream_ep.deadline().utilization
                        * (upstream_remaining_period - target_remaining_period),
            );

            // TODO(johngro): This also changes when carried lag comes into play.
            let upstream_cap = upstream_ep.deadline().capacity_ns;
            upstream.set_time_slice_ns(upstream_cap);
            upstream.set_time_slice_used_ns(
                upstream_cap - core::cmp::max(new_upstream_remaining_time_slice, zero),
            );

            // TODO(johngro): Fix this. Logically, it is not correct to preserve the
            // abs deadline of the target after the split. The target's bookkeeping
            // should be equivalent to the values which would be obtained by joining
            // all of the threads which exist upstream of this node together.
            // Because of this, our new target finish time should be equal to the
            // min across all finish times immediately upstream of this node.
            //
            // Now handle the target node. We preserve the absolute deadline of the
            // target node before and after the split, so we need to recompute its
            // start time so that the distance between the absolute deadline and the
            // start time is equal to the new relative deadline of the target node.
            target.set_start_time(target.finish_time() - target_new_ep.deadline().deadline_ns);

            // Verify the start/finish times of the target node have the required
            // relationship.
            // TODO(https://fxbug.dev/448121736): Start time == finish time.
            debug_assert_pi_start_before_finish(
                "target_new_ep",
                target,
                target_new_ep.deadline().deadline_ns,
            );

            // The time till absolute deadline of the pre and post split target
            // remains the same, so the ttad contributions to the timeslice
            // remaining simply drop out of the lag equation.
            //
            // Note that fixed point division takes the precision of the assignee
            // into account to provide headroom in certain situations. Use an
            // intermediate with the same fractional precision as the utilization
            // operands before scaling the non-fractional timeslice.
            let target_utilization_ratio = SchedUtilization::from(
                target_new_ep.deadline().utilization / combined_uncapped_utilization,
            );
            let new_target_remaining_time_slice =
                SchedDuration::from(target.remaining_time_slice_ns() * target_utilization_ratio);

            let target_cap = target_new_ep.deadline().capacity_ns;
            target.set_time_slice_ns(target_cap);
            target.set_time_slice_used_ns(
                target_cap - core::cmp::max(new_target_remaining_time_slice, zero),
            );
        }
    }
}

/// Updates a target PI node's dynamic scheduling parameters after a base profile
/// change: a node that becomes or remains deadline gets parameters consistent
/// with the deadline profile, and a node that goes from deadline to fair starts
/// a new fair activation when PI target eligibility is enabled.
pub(super) fn update_base_profile_changed_dynamic_params<T: PiNodeState>(
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    // Make sure the start, finish, and time slice parameters are consistent with
    // the bandwidth parameters of the deadline profile. Consistency in fair
    // profiles is handled by `Scheduler::adjust_fair_bandwidth`, except for the
    // deadline-to-fair transition below.
    if target_new_ep.is_deadline() {
        let mono_now = ctx().mono_now;
        let deadline = target_new_ep.deadline();
        let target_relative_start_time = target.finish_time() - deadline.deadline_ns;
        // If either the original profile is fair, or the original profile is deadline and the
        // start_time calculated relative to the target's finish time is in the future, anchor
        // start_time to now to avoid a delay.
        if !target_old_ep.is_fair()
            && target.finish_time() != SchedTime::from_raw(0)
            && target_relative_start_time <= mono_now
        {
            target.set_start_time(target_relative_start_time);
        } else {
            // Carry over the consumed time-slice fraction so that a client cannot force its
            // capacity budget to be reset by transitioning to deadline mid-slice.
            // TODO(https://fxbug.dev/579947706): Extend the debt carryover to inter-slice transitions.
            let zero = SchedDuration::from_raw(0);
            let old_slice = target.time_slice_ns();
            let used_fraction = if old_slice > zero {
                let used = target.time_slice_used_ns().clamp(zero, old_slice);
                SchedUtilization::from(used / old_slice)
            } else {
                SchedUtilization::from_raw(0)
            };
            let used_ns = core::cmp::min(
                deadline.capacity_ns,
                SchedDuration::from(deadline.capacity_ns * used_fraction),
            );
            target.set_start_time(mono_now);
            target.set_finish_time(mono_now + deadline.deadline_ns);
            target.set_time_slice_ns(deadline.capacity_ns);
            target.set_time_slice_used_ns(used_ns);
        }
    } else if target_old_ep.is_deadline() && pi_target_eligibility_enabled() {
        // The target just became a fair node. Start a new fair activation now
        // so that it does not wait out the remainder of its stale deadline
        // activation.
        reset_pi_fair_activation(target, ctx());
    }
}

/// Called when a thread (`upstream`) in a graph whose target is a different
/// `Thread` (`target`) changes its base profile in order to update the target's
/// new effective profile, position in container, and dynamic scheduling
/// parameters.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held.
unsafe fn pi_upstream_thread_base_profile_changed_thread(
    upstream: *const Thread,
    target: *mut Thread,
    new_ipv: &InheritedProfileValues,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: base profile changed");
    // The base profile of a thread upstream of this target node has changed. We need to
    // do the following:
    //
    // 1) Apply `new_ipv` and recompute the target's effective profile.
    // 2) Handle any bookkeeping updates for the scheduler's state, if the target
    //    is a thread which is either RUNNING or READY, and therefore has a
    //    scheduler assigned to it.
    // 3) Handle any updates to the target's dynamic scheduling parameters (e.g.,
    //    start time, finish time, time slice remaining).
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: Forwarded from the caller; the closure does not alter IRQ, disable-count, or lock
    // state.
    unsafe {
        pi_common_thread(
            target,
            ProfileUpdate::Inherited(new_ipv),
            |target_state, target_old_ep, target_new_ep, ctx| {
                update_base_profile_changed_dynamic_params(
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Called when a thread in a graph whose target is an `OwnedWaitQueue` (`target`)
/// changes its base profile to update the target's dynamic scheduling parameters.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// See [`pi_common_owq`].
unsafe fn pi_upstream_thread_base_profile_changed_owq(target: &OwnedWaitQueue) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: base profile changed");
    // SAFETY: Forwarded from the caller.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                update_base_profile_changed_dynamic_params(
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Joins an upstream thread to a target thread in the PI graph.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held.
unsafe fn pi_join_thread_thread(
    upstream: *const Thread,
    target: *mut Thread,
    new_ipv: &InheritedProfileValues,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: Forwarded from the caller; `upstream` and `target` are distinct threads, and the
    // closure does not alter IRQ, disable-count, or lock state.
    unsafe {
        pi_common_thread(
            target,
            ProfileUpdate::Inherited(new_ipv),
            |target_state, target_old_ep, target_new_ep, ctx| {
                let upstream_state = &*Thread::scheduler_state_raw(upstream);
                join_node_to_pi_graph_impl(
                    upstream_state,
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Joins an upstream thread to a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` must point to a valid, initialized `Thread`, and both `upstream` and `target` must
///   have their locks held by an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s `SchedulerState` or `target`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_thread_owq(upstream: *const Thread, target: &OwnedWaitQueue) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    // SAFETY: `upstream` and `target` are locked with no conflicting proof or borrow;
    // `SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct subobjects on `Thread`,
    // so `upstream_state` never aliases `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_state = &*Thread::scheduler_state_raw(upstream);
                join_node_to_pi_graph_impl(
                    upstream_state,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Joins an upstream OwnedWaitQueue to a target thread in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `target` must point to a valid, initialized `Thread`, and `upstream`, `target`, and any wait
///   queue `target` is blocked in must have their locks held by an active `ChainLockTransaction`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held.
/// - No conflicting `ChainLockProof` or live borrow of `target`'s `SchedulerState` or `upstream`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_owq_thread(
    upstream: &OwnedWaitQueue,
    target: *mut Thread,
    new_ipv: &InheritedProfileValues,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    // SAFETY: Forwarded from the caller; `upstream_iss` and `target_state` are disjoint
    // subobjects, and the closure does not alter IRQ, disable-count, or lock state.
    unsafe {
        pi_common_thread(
            target,
            ProfileUpdate::Inherited(new_ipv),
            |target_state, target_old_ep, target_new_ep, ctx| {
                let upstream_iss = owq_inherited_state(upstream).as_ref();
                join_node_to_pi_graph_impl(
                    upstream_iss,
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Joins an upstream OwnedWaitQueue to a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s or `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` and `target` must refer to distinct `OwnedWaitQueue`s whose locks are both held by
///   an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of either queue's
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_owq_owq(upstream: &OwnedWaitQueue, target: &OwnedWaitQueue) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct locked `OwnedWaitQueue`s with no conflicting
    // proof or borrow; distinct locked queues never share `WaitQueueInheritedSchedulerState`
    // storage, so `upstream_iss` does not alias `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_iss = owq_inherited_state(upstream).as_ref();
                join_node_to_pi_graph_impl(
                    upstream_iss,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Splits an upstream thread from a target thread in the PI graph.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held.
unsafe fn pi_split_thread_thread(
    upstream: *mut Thread,
    target: *mut Thread,
    new_ipv: &InheritedProfileValues,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: Forwarded from the caller; `upstream` and `target` are distinct threads, and the
    // closure does not alter IRQ, disable-count, or lock state.
    unsafe {
        pi_common_thread(
            target,
            ProfileUpdate::Inherited(new_ipv),
            |target_state, target_old_ep, target_new_ep, ctx| {
                let upstream_state = &mut *Thread::scheduler_state_raw(upstream);
                split_node_from_pi_graph_impl(
                    upstream_state,
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Splits an upstream thread from a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` must point to a valid, initialized `Thread`, and both `upstream` and `target` must
///   have their locks held by an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s `SchedulerState` or `target`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_thread_owq(
    upstream: *mut Thread,
    target: &OwnedWaitQueue,
    old_target_ep: Option<&EffectiveProfile>,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    // SAFETY: `upstream` and `target` are locked with no conflicting proof or borrow;
    // `SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct subobjects on `Thread`,
    // so `upstream_state` never aliases `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_state = &mut *Thread::scheduler_state_raw(upstream);
                split_node_from_pi_graph_impl(
                    upstream_state,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            old_target_ep,
        );
    }
}

/// Splits an upstream OwnedWaitQueue from a target thread in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `target` must point to a valid, initialized `Thread`, and `upstream`, `target`, and any wait
///   queue `target` is blocked in must have their locks held by an active `ChainLockTransaction`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held.
/// - No conflicting `ChainLockProof` or live borrow of `target`'s `SchedulerState` or `upstream`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_owq_thread(
    upstream: &OwnedWaitQueue,
    target: *mut Thread,
    new_ipv: &InheritedProfileValues,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    // SAFETY: Forwarded from the caller; `upstream_iss` and `target_state` are disjoint
    // subobjects, and the closure does not alter IRQ, disable-count, or lock state.
    unsafe {
        pi_common_thread(
            target,
            ProfileUpdate::Inherited(new_ipv),
            |target_state, target_old_ep, target_new_ep, ctx| {
                let upstream_iss = owq_inherited_state(upstream).as_mut();
                split_node_from_pi_graph_impl(
                    upstream_iss,
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Splits an upstream OwnedWaitQueue from a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s or `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` and `target` must refer to distinct `OwnedWaitQueue`s whose locks are both held by
///   an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of either queue's
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_owq_owq(
    upstream: &OwnedWaitQueue,
    target: &OwnedWaitQueue,
    old_target_ep: Option<&EffectiveProfile>,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct locked `OwnedWaitQueue`s with no conflicting
    // proof or borrow; distinct locked queues never share `WaitQueueInheritedSchedulerState`
    // storage, so `upstream_iss` does not alias `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_iss = owq_inherited_state(upstream).as_mut();
                split_node_from_pi_graph_impl(
                    upstream_iss,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            old_target_ep,
        );
    }
}

/// A reference to a node in a PI graph, which is either a [`Thread`] or an [`OwnedWaitQueue`].
#[derive(Clone, Copy)]
pub enum PiNodeRef<'a> {
    /// A [`Thread`] node.
    Thread(&'a Thread),
    /// An [`OwnedWaitQueue`] node.
    OwnedWaitQueue(&'a OwnedWaitQueue),
}

/// Target node for a PI propagation update, pairing a [`Thread`] target with the new
/// [`InheritedProfileValues`] to apply atomically.
#[derive(Clone, Copy)]
pub enum PiTarget<'a> {
    /// A [`Thread`] target and its updated [`InheritedProfileValues`].
    Thread(&'a Thread, &'a InheritedProfileValues),
    /// An [`OwnedWaitQueue`] target whose inherited values were already updated in place.
    OwnedWaitQueue(&'a OwnedWaitQueue),
}

/// Implemented by the types which may be nodes in a PI graph ([`Thread`] and [`OwnedWaitQueue`]).
///
/// # Safety
///
/// [`PiNode::pi_node_ref`] must return a reference to `self` (and [`PiNode::IS_THREAD`] must be
/// `true` exactly when it returns [`PiNodeRef::Thread`]); unsafe code relies on this to operate
/// on the nodes whose locks its callers hold.
pub unsafe trait PiNode {
    /// `true` if `Self` is [`Thread`].
    const IS_THREAD: bool;

    /// Returns `self` as a [`PiNodeRef`].
    fn pi_node_ref(&self) -> PiNodeRef<'_>;
}

// SAFETY: `pi_node_ref` returns `self` as a `PiNodeRef::Thread`.
unsafe impl PiNode for Thread {
    const IS_THREAD: bool = true;

    #[inline]
    fn pi_node_ref(&self) -> PiNodeRef<'_> {
        PiNodeRef::Thread(self)
    }
}

// SAFETY: `pi_node_ref` returns `self` as a `PiNodeRef::OwnedWaitQueue`.
unsafe impl PiNode for OwnedWaitQueue {
    const IS_THREAD: bool = false;

    #[inline]
    fn pi_node_ref(&self) -> PiNodeRef<'_> {
        PiNodeRef::OwnedWaitQueue(self)
    }
}

/// Atomically installs `new_base` as `thread`'s base profile, recomputes its effective profile,
/// and updates its container position and scheduling parameters at the start of a base profile
/// update operation, regardless of whether `thread` is currently blocked or assigned to a
/// scheduler.
///
/// Later on, if the thread happens to be an upstream member of a PI graph whose target is either
/// an [`OwnedWaitQueue`] or another [`Thread`], [`upstream_thread_base_profile_changed`] will be
/// triggered to handle the downstream target of the graph.
///
/// # Safety
///
/// The caller must ensure that `PerCpu::initialize_boot` has completed and the current CPU has a
/// live current `Thread` with an initialized preemption state, that `thread`'s lock and every lock
/// in the PI chain downstream of `thread` is held by the active transaction, that no scheduler
/// `queue_lock_` is held, that interrupts are disabled and preemption is disabled via a disable
/// count (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and that no
/// conflicting proof or borrow exists across the call.
#[inline]
pub unsafe fn thread_base_profile_changed(
    thread: &Thread,
    new_base: &BaseProfile,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    let thread = thread.as_raw();
    // SAFETY: Forwarded from the caller; the closure does not alter IRQ, disable-count, or lock
    // state.
    unsafe {
        pi_common_thread(
            thread,
            ProfileUpdate::Base(new_base),
            |target_state, target_old_ep, target_new_ep, ctx| {
                update_base_profile_changed_dynamic_params(
                    target_state,
                    target_old_ep,
                    target_new_ep,
                    || ctx,
                );
            },
        );
    }
}

/// Called when a thread in a graph whose target is either an [`OwnedWaitQueue`] or a different
/// [`Thread`] changes its base profile in order to update the target's new effective profile,
/// position in container, and dynamic scheduling parameters.
///
/// A thread whose own base profile changes is handled by [`thread_base_profile_changed`] instead.
/// The scheduling penalty rules for a base profile change may differ between a thread's
/// effective profile changing because of its own base profile and because of the base profile of
/// a thread upstream of it in a PI graph, so the two cases are kept separate.
///
/// # Panics
///
/// Panics if `target` is an [`OwnedWaitQueue`] whose `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`.
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held on the current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn upstream_thread_base_profile_changed(
    upstream: &Thread,
    target: PiTarget<'_>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match target {
        PiTarget::Thread(t, new_ipv) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_upstream_thread_base_profile_changed_thread(upstream, t.as_raw(), new_ipv) }
        }
        PiTarget::OwnedWaitQueue(t) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_upstream_thread_base_profile_changed_owq(t) }
        }
    }
}

/// Called when a new edge is added connecting the target of one PI graph (the upstream node) to a
/// different PI graph.
///
/// # Panics
///
/// Panics if `upstream` or `target` is an [`OwnedWaitQueue`] whose
/// `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`. (The transaction need not be finalized;
///   `OwnedWaitQueue::assign_owner` propagates before finalizing, as in C++.)
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held on the current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn join_node_to_pi_graph<U: PiNode>(
    upstream: &U,
    target: PiTarget<'_>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match (upstream.pi_node_ref(), target) {
        (PiNodeRef::Thread(u), PiTarget::Thread(t, new_ipv)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_thread_thread(u, t.as_raw(), new_ipv) }
        }
        (PiNodeRef::Thread(u), PiTarget::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_thread_owq(u, t) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiTarget::Thread(t, new_ipv)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_owq_thread(u, t.as_raw(), new_ipv) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiTarget::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_owq_owq(u, t) }
        }
    }
}

/// Called when an upstream node has its downstream edge removed, splitting it from the PI graph it
/// was a member of and becoming the target of a new graph in the process.
///
/// # Panics
///
/// Panics if `upstream` or `target` is an [`OwnedWaitQueue`] whose
/// `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`. (The transaction need not be finalized;
///   `OwnedWaitQueue::assign_owner` propagates before finalizing, as in C++.)
/// - `PerCpu::initialize_boot` must have completed and the current CPU must have a live current
///   `Thread` with an initialized preemption state.
/// - Interrupts must be disabled, preemption must be disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), and no scheduler
///   `queue_lock_` may be held on the current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn split_node_from_pi_graph<U: PiNode>(
    upstream: &U,
    target: PiTarget<'_>,
    old_target_ep: Option<&EffectiveProfile>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match (upstream.pi_node_ref(), target) {
        (PiNodeRef::Thread(u), PiTarget::Thread(t, new_ipv)) => {
            debug_assert!(old_target_ep.is_none());
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_thread_thread(u.as_raw(), t.as_raw(), new_ipv) }
        }
        (PiNodeRef::Thread(u), PiTarget::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_thread_owq(u.as_raw(), t, old_target_ep) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiTarget::Thread(t, new_ipv)) => {
            debug_assert!(old_target_ep.is_none());
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_owq_thread(u, t.as_raw(), new_ipv) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiTarget::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_owq_owq(u, t, old_target_ep) }
        }
    }
}
