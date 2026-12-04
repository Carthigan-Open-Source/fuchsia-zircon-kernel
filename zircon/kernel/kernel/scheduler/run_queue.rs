// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::fair_starvation::COUNTER_FAIR_STARVATION_RELIEF_PICKS;
use super::placement::ThreadDemand;
use super::profile::{
    EffectiveProfile, NO_RESERVATION_CPU, QueueDisposition, SchedDiscipline, SchedulerState,
    SubtreeInvariants,
};
use super::{
    Affine, COUNTER_FAIR_TIMELINE_SNAP_COUNT, COUNTER_FAIR_TIMELINE_SNAP_TIME,
    K_CPU_UTILIZATION_LIMIT, K_DEFAULT_FAIR_PERIOD, K_MIN_FAIR_UTILIZATION,
    K_MINIMUM_FAIR_CAPACITY, K_RECIPROCAL_DEFAULT_FAIR_PERIOD, K_THREAD_UTILIZATION_MAX,
    LOCAL_KTRACE_LEVEL, Placement, SCHEDULER_QUEUE_TRACING_ENABLED, SchedDuration,
    SchedProcessingRate, SchedTime, SchedUtilization, SchedWeight, Scheduler, Slope,
    ZX_TIME_INFINITE, enable_new_wakeup_accounting, peek_active_mask, placement_to_str, sched_s,
    scheduler_get, thread_name, variable_demand_reservation_enabled,
};
use crate::counters::define_kcounter;
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler_state::ThreadStateKind as ThreadState;
use crate::kernel::thread::Thread;
use crate::kernel::types::{INVALID_CPU, cpu_num_t as CpuNum, cpu_num_to_mask};
use crate::{flow_id, ktrace};
use core::pin::Pin;
use fbl::{
    Cursor, DefaultObjectTag, TrackingSize, WavlTree, WavlTreeAugmentedInvariantObserver,
    WavlTreeAugmentedInvariantObserverTraits, WavlTreeContainable, WavlTreeKeyable, WavlTreeNode,
};

/// Logs the critical deadline utilization warning emitted by `Scheduler::insert`.
///
/// Kept out of line and cold so that the formatting state does not occupy the
/// stack frame of the hot insert path.
#[cold]
#[inline(never)]
fn warn_critical_deadline_utilization_exceeded(utilization: SchedUtilization, cpu: CpuNum) {
    debug::dprintf!(
        CRITICAL,
        "SCHEDULER WARNING: Critical deadline utilization ({}) exceeds limit ({}) on CPU {}\n",
        utilization,
        K_CPU_UTILIZATION_LIMIT,
        cpu,
    );
}

/// Reports a fair thread whose activation window is empty or inverted when its
/// bandwidth is adjusted (https://fxbug.dev/578020457); see
/// `Scheduler::adjust_fair_bandwidth`. Rate limited to one report per second so
/// a recurring corruption cannot flood the log.
///
/// # Safety
/// `thread` must point to a valid `Thread`.
#[cold]
#[inline(never)]
unsafe fn warn_fair_invalid_period(
    thread: *const Thread,
    state: &SchedulerState,
    cpu: CpuNum,
    now: SchedTime,
) {
    // Relaxed suffices: `LAST_LOG_TIME_NS` only gates the diagnostic rate limit
    // and does not synchronize any other memory access. Zero means no report has
    // been made yet, so a report in the first second after boot is not suppressed.
    static LAST_LOG_TIME_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
    let last_ns = LAST_LOG_TIME_NS.load(core::sync::atomic::Ordering::Relaxed);
    if (last_ns != 0 && now.raw_value() - last_ns < sched_s(1).raw_value())
        || LAST_LOG_TIME_NS
            .compare_exchange(
                last_ns,
                now.raw_value(),
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
    {
        return;
    }
    // SAFETY: `thread` is valid per the caller's contract.
    let (name, tid) = unsafe { (thread_name(thread), Thread::tid_ptr(thread)) };
    debug::dprintf!(
        CRITICAL,
        "SCHEDULER WARNING: fair thread {} (tid {}) has an invalid activation window on CPU {} \
         (start {} finish {} slice {} used {} last_cpu {} now {}); starting a new activation\n",
        name,
        tid,
        cpu,
        state.start_time.raw_value(),
        state.finish_time.raw_value(),
        state.time_slice_ns.raw_value(),
        state.time_slice_used_ns.raw_value(),
        state.last_cpu,
        now.raw_value(),
    );
}

// Counts the number of times we dequeue a deadline thread whose finish_time is
// earlier than its eligible_time.
define_kcounter!(COUNTER_DEADLINE_PAST, "scheduler.deadline_past", Sum);

// Counts the number of times a fair thread's activation window was found empty or
// inverted when its bandwidth was adjusted and a new activation was started in
// its place (https://fxbug.dev/578020457).
define_kcounter!(
    COUNTER_FAIR_INVALID_PERIOD_COUNT,
    "scheduler.fair-invalid-period-recovered.count",
    Sum
);

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvaluateStatus {
    Selected = 0,
    Idle = 1,
    StealWork = 2,
}

/// A utility result type to help avoid missing updates to a thread's
/// start/finish times when dequeuing from a run queue with a variable
/// timeline.
#[repr(C)]
#[derive(Debug)]
pub struct EvaluateResult {
    pub status: EvaluateStatus,
    pub thread: *mut Thread,
    pub mono_start_time_ns: SchedTime,
    pub mono_finish_time_ns: SchedTime,
}

impl EvaluateResult {
    /// Constructs an empty result.
    pub fn empty() -> Self {
        Self {
            status: EvaluateStatus::Idle,
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a selected result from a `DequeueResult`, preserving any
    /// pending update to start/finish times.
    pub fn selected(mut res: DequeueResult) -> Self {
        let out = Self {
            status: EvaluateStatus::Selected,
            thread: res.thread,
            mono_start_time_ns: res.mono_start_time_ns,
            mono_finish_time_ns: res.mono_finish_time_ns,
        };
        res.mono_start_time_ns = SchedTime::from_raw(0);
        res.mono_finish_time_ns = SchedTime::from_raw(0);
        out
    }

    /// Updates the thread's start/finish times while holding the thread's lock.
    /// May be called unconditionally and more than once, whether or not there
    /// are pending updates.
    ///
    /// If the thread transitioned from fair to deadline while `queue_lock_` was
    /// temporarily dropped to acquire the thread's lock, its start/finish times
    /// were already updated to monotonic deadline parameters and must not be
    /// overwritten with stale fair times.
    ///
    /// # Safety
    ///
    /// When `self.is_updated_pending()` is true, the caller must ensure that:
    ///
    /// - `self.thread` points to a valid, initialized `Thread` whose lock is
    ///   held exclusively.
    /// - Either `self.thread` is not associated with any scheduler or is
    ///   in-transition `ThreadState::Ready` (neither `ThreadState::Running` nor
    ///   enqueued in any `RunQueue`), or its owning scheduler's `queue_lock_` is
    ///   also held alongside `self.thread`'s lock.
    /// - No live Rust reference (`&` or `&mut`) aliases `self.thread`'s
    ///   `SchedulerState` or its `effective_profile`, `start_time`, or
    ///   `finish_time` fields for the duration of the call.
    pub unsafe fn update_thread_timeline(&mut self) {
        if self.is_updated_pending() {
            // SAFETY: When `is_updated_pending()` is true, the caller guarantees
            // `self.thread` is valid, its lock is held exclusively, concurrent
            // `queue_lock_` readers of `effective_profile`, `start_time`, and
            // `finish_time` are excluded (either because `self.thread` is not
            // associated with any scheduler or is in-transition `ThreadState::Ready`
            // (neither `Running` nor in a `RunQueue`), or because its owning
            // scheduler's `queue_lock_` is also held), and no live references alias
            // `SchedulerState` or those fields.
            unsafe {
                let state_ptr = Thread::scheduler_state_raw(self.thread);
                SchedulerState::apply_pending_fair_timeline_update(
                    state_ptr,
                    self.mono_start_time_ns,
                    self.mono_finish_time_ns,
                );
            }
            self.mono_start_time_ns = SchedTime::from_raw(0);
            self.mono_finish_time_ns = SchedTime::from_raw(0);
        }
    }

    /// Returns true if the thread's timeline needs to be updated by calling
    /// `update_thread_timeline`.
    pub fn is_updated_pending(&self) -> bool {
        self.mono_start_time_ns.raw_value() != 0 || self.mono_finish_time_ns.raw_value() != 0
    }

    pub fn steal_work() -> Self {
        Self {
            status: EvaluateStatus::StealWork,
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }
}

impl Drop for EvaluateResult {
    fn drop(&mut self) {
        debug_assert!(
            !self.is_updated_pending(),
            "Destroyed an EvaluateResult with a pending timeline update!"
        );
    }
}

/// A utility result type to help avoid missing updates to a thread's
/// start/finish times when dequeuing from a run queue with a variable
/// timeline.
#[repr(C)]
#[derive(Debug)]
pub struct DequeueResult {
    pub thread: *mut Thread,
    pub mono_start_time_ns: SchedTime,
    pub mono_finish_time_ns: SchedTime,
}

impl DequeueResult {
    /// Constructs an empty result.
    pub fn empty() -> Self {
        Self {
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a result without a pending timeline update. If `thread` is
    /// null, an empty result is constructed.
    pub fn from_thread(thread: *mut Thread) -> Self {
        Self {
            thread,
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a result with a pending timeline update.
    pub fn with_pending_update(
        thread: *mut Thread,
        mono_start_time_ns: SchedTime,
        mono_finish_time_ns: SchedTime,
    ) -> Self {
        debug_assert!(!thread.is_null());
        debug_assert!(mono_start_time_ns.raw_value() != 0 || mono_finish_time_ns.raw_value() != 0);
        Self { thread, mono_start_time_ns, mono_finish_time_ns }
    }

    /// Updates the thread's start/finish times while holding the thread's lock.
    /// May be called unconditionally and more than once, whether or not there
    /// are pending updates.
    ///
    /// If the thread transitioned from fair to deadline while `queue_lock_` was
    /// temporarily dropped to acquire the thread's lock, its start/finish times
    /// were already updated to monotonic deadline parameters and must not be
    /// overwritten with stale fair times.
    ///
    /// # Safety
    ///
    /// When `self.is_updated_pending()` is true, the caller must ensure that:
    ///
    /// - `self.thread` points to a valid, initialized `Thread` whose lock is
    ///   held exclusively.
    /// - Either `self.thread` is not associated with any scheduler or is
    ///   in-transition `ThreadState::Ready` (neither `ThreadState::Running` nor
    ///   enqueued in any `RunQueue`), or its owning scheduler's `queue_lock_` is
    ///   also held alongside `self.thread`'s lock.
    /// - No live Rust reference (`&` or `&mut`) aliases `self.thread`'s
    ///   `SchedulerState` or its `effective_profile`, `start_time`, or
    ///   `finish_time` fields for the duration of the call.
    pub unsafe fn update_thread_timeline(&mut self) {
        if self.is_updated_pending() {
            // SAFETY: When `is_updated_pending()` is true, the caller guarantees
            // `self.thread` is valid, its lock is held exclusively, concurrent
            // `queue_lock_` readers of `effective_profile`, `start_time`, and
            // `finish_time` are excluded (either because `self.thread` is not
            // associated with any scheduler or is in-transition `ThreadState::Ready`
            // (neither `Running` nor in a `RunQueue`), or because its owning
            // scheduler's `queue_lock_` is also held), and no live references alias
            // `SchedulerState` or those fields.
            unsafe {
                let state_ptr = Thread::scheduler_state_raw(self.thread);
                SchedulerState::apply_pending_fair_timeline_update(
                    state_ptr,
                    self.mono_start_time_ns,
                    self.mono_finish_time_ns,
                );
            }
            self.mono_start_time_ns = SchedTime::from_raw(0);
            self.mono_finish_time_ns = SchedTime::from_raw(0);
        }
    }

    /// Returns true if the thread's timeline needs to be updated by calling
    /// `update_thread_timeline`.
    pub fn is_updated_pending(&self) -> bool {
        self.mono_start_time_ns.raw_value() != 0 || self.mono_finish_time_ns.raw_value() != 0
    }
}

impl Drop for DequeueResult {
    fn drop(&mut self) {
        debug_assert!(
            !self.is_updated_pending(),
            "Destroyed a DequeueResult with a pending timeline update!"
        );
    }
}

// RunQueue layout assertions
zr::static_assert!(core::mem::size_of::<RunQueue>() == 32);
zr::static_assert!(core::mem::align_of::<RunQueue>() == 8);

// DequeueResult layout parity
zr::static_assert!(core::mem::size_of::<DequeueResult>() == 24);
zr::static_assert!(core::mem::align_of::<DequeueResult>() == 8);
zr::static_assert!(core::mem::offset_of!(DequeueResult, thread) == 0);
zr::static_assert!(core::mem::offset_of!(DequeueResult, mono_start_time_ns) == 8);
zr::static_assert!(core::mem::offset_of!(DequeueResult, mono_finish_time_ns) == 16);

impl Scheduler {
    /// Emits queue event traces for trace-based scheduler performance analysis.
    ///
    /// Records details about the threads entering/exiting the run queues for various
    /// CPUs, as well as which task on each CPU is currently active. These events are
    /// used for trace analysis to compute statistics about overall utilization,
    /// taking CPU affinity into account.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with `self` or locked by
    /// the caller, and the caller must hold `queue_lock_`.
    pub(super) unsafe fn trace_thread_queue_event(
        &self,
        name: &'static ktrace::InternedString,
        thread: *const Thread,
    ) {
        // Traces marking the end of a queue/dequeue operation have arguments encoded
        // as follows:
        //
        // arg0[ 0..64] : TID
        //
        // arg1[ 0..15] : CPU availability mask.
        // arg1[16..19] : CPU_ID of the affected queue.
        // arg1[20..27] : Number of runnable tasks on this CPU after the queue event.
        // arg1[28..28] : 1 == fair, 0 == deadline
        // arg1[29..29] : 1 == eligible, 0 == ineligible
        // arg1[30..30] : 1 == idle thread, 0 == normal thread
        //
        if SCHEDULER_QUEUE_TRACING_ENABLED {
            // SAFETY: `thread` is associated with `self` or locked by the caller, and
            // `queue_lock_` is held. We project fields through raw pointers rather than forming
            // `&SchedulerState` or `&EffectiveProfile` because `steal_work` calls this under
            // `queue_lock_` alone while `dirty_flags` may be modified under `thread`'s lock alone.
            unsafe {
                // TODO(johngro): plumb this in from above
                let now = crate::platform_rs::timer::current_mono_time().0;
                let state_ptr = Thread::scheduler_state_raw(thread);
                let ep_ptr = &raw const (*state_ptr).effective_profile;
                let is_fair = EffectiveProfile::discipline_raw(ep_ptr) == SchedDiscipline::Fair;
                let eligible = is_fair || ((*state_ptr).start_time.raw_value() <= now);

                let sched_state = self.state.get();
                let active_thread = (*sched_state).active_thread;
                let active_is_not_idle =
                    !active_thread.is_null() && !Thread::is_idle_ptr(active_thread);

                let cnt = (*sched_state).fair_run_queue.len()
                    + (*sched_state).critical_deadline_run_queue.len()
                    + (*sched_state).deadline_run_queue.len()
                    + (if active_is_not_idle { 1 } else { 0 });

                let effective_cpu_mask =
                    SchedulerState::get_effective_cpu_mask_raw(state_ptr, peek_active_mask())
                        as u64;
                let this_cpu = self.this_cpu() as u64;
                let is_idle = Thread::is_idle_ptr(thread);

                let arg0 = Thread::tid_ptr(thread);
                let arg1 = (effective_cpu_mask & 0xFFFF)
                    | (core::cmp::min(this_cpu, 0xF) << 16)
                    | ((core::cmp::min(cnt as u64, 0xFF)) << 20)
                    | ((if is_fair { 1u64 } else { 0u64 }) << 28)
                    | ((if eligible { 1u64 } else { 0u64 }) << 29)
                    | ((if is_idle { 1u64 } else { 0u64 }) << 30);

                ktrace::cpu_instant!(
                    "kernel:probe",
                    name,
                    "arg0" => arg0,
                    "arg1" => arg1
                );
            }
        }
    }

    /// Returns a new flow id when flow tracing is enabled, zero otherwise.
    fn next_flow_id(&self) -> u64 {
        if local_ktrace_level_enabled!(FLOW) { flow_id::generate() } else { 0 }
    }

    /// Updates the thread's start/finish times and capacity if the current
    /// activation has expired.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    unsafe fn update_activation(&self, thread: *mut Thread, now: SchedTime) {
        // SAFETY: `thread` is valid and both its lock and `queue_lock_` are held
        // exclusively, so no other reference to its `SchedulerState` is live for
        // the duration of this borrow.
        let state = unsafe { &mut *Thread::scheduler_state_raw(thread) };
        debug_assert_eq!(state.state, ThreadState::Ready);
        // SAFETY: `thread` is valid.
        debug_assert!(!unsafe { Thread::is_idle_ptr(thread) });

        let update_trace = local_ktrace_begin_scope!(
            DETAILED,
            "update",
            "remaining timeslice before" => state.remaining_time_slice_ns(),
        );

        let ep = &state.effective_profile;

        let is_fair = ep.is_fair();
        // Determine how much time is left before the finish time. This might be less
        // than the remaining time slice or negative if the thread blocked.
        let time_until_finish_time_ns = state.finish_time - now;

        if time_until_finish_time_ns <= 0 || state.remaining_time_slice_ns() <= 0 {
            // Start a new activation and update the period and capacity with the latest
            // fair or deadline bandwidth parameters. Although the fair capacity is
            // determined dynamically during reschedules by calculate_timeslice, use a
            // non-zero initial value here to ensure that multiple successive calls to
            // update_activation do not incorrectly start new activations with start
            // times further into the future.
            //
            // For example, such a succession can occur when a fair thread wakes after
            // its current activation has expired, is re-activated as it enters the run
            // queue, and is later stolen and potentially re-activated again. Both wake
            // and steal operations can occur after a thread's activation has expired
            // and must start a new activation. Using a non-zero value for the new
            // activation's capacity ensures that the second call to update_activation
            // during stealing does not enter this conditional block unless enough time
            // has passed in the run queue for the finish time to expire.
            let period_ns = if is_fair {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.fair_period() }
            } else {
                ep.deadline().deadline_ns
            };

            let capacity_ns = if is_fair { period_ns } else { ep.deadline().capacity_ns };

            let period_finish_ns = state.start_time + period_ns;

            state.start_time = if now >= period_finish_ns { now } else { period_finish_ns };
            state.finish_time = state.start_time + period_ns;
            state.time_slice_ns = capacity_ns;
            state.time_slice_used_ns = SchedDuration::from_raw(0);
            state.activation_count += 1;
        }

        debug_assert!(state.remaining_time_slice_ns() > 0);

        ktrace::end_scope!(
            update_trace,
            "remaining time slice after" => state.remaining_time_slice_ns(),
            "time until finish time" => time_until_finish_time_ns,
            "start time" => state.start_time,
            "finish time" => state.finish_time,
            "effective period" => state.finish_time - state.start_time,
            "eligible" => state.start_time <= now,
        );
    }

    /// Adjusts the given fair thread's bandwidth and dynamic parameters for
    /// changes in bandwidth demand since it was last scheduled.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    pub(super) unsafe fn adjust_fair_bandwidth(&self, thread: *mut Thread, now: SchedTime) {
        let trace = local_ktrace_begin_scope!(DETAILED, "adjust_bandwidth");

        // Calculate the new time slice before borrowing the thread's state mutably,
        // as `calculate_timeslice` borrows that state itself.
        // SAFETY: Forwarded from the caller.
        let time_slice_ns = unsafe { self.calculate_timeslice(thread) };

        // SAFETY: `thread` is valid and both its lock and `queue_lock_` are held
        // exclusively, so no other reference to its `SchedulerState` is live for
        // the duration of this borrow.
        let state = unsafe { &mut *Thread::scheduler_state_raw(thread) };
        debug_assert!(state.effective_profile.is_fair());
        debug_assert!(state.remaining_time_slice_ns() > 0 && state.finish_time > now);

        // Calculate the new remaining time slice from the current remaining time
        // slice and the changes to period and utilization, such that lag is
        // conserved, keeping the same finish time.
        let time_until_finish_time_ns = state.finish_time - now;

        // SAFETY: `queue_lock_` is held.
        let fair_period = unsafe { self.fair_period() };

        let old_effective_period = state.effective_period();
        if old_effective_period <= SchedDuration::from_raw(0) {
            core::hint::cold_path();
            // The activation window is empty or inverted, which the lag-conserving adjustment
            // below cannot work with (it divides by the period). This should not happen; it has
            // been seen on threads arriving through work stealing
            // (https://fxbug.dev/578020457). Rather than panic, start a fresh activation now
            // with the current fair slice, as `update_activation` does for an expired one, and
            // record the event. The diagnostic is emitted before the debug assertion so that a
            // debug build also logs the state.
            COUNTER_FAIR_INVALID_PERIOD_COUNT.add(1);
            // SAFETY: `this_cpu` is initialized once the scheduler runs threads, and `thread`
            // is valid per this function's contract.
            unsafe {
                let cpu = self.this_cpu();
                warn_fair_invalid_period(thread, state, cpu, now);
            }
            debug_assert!(false, "fair thread with an invalid activation window");
            state.start_time = now;
            state.finish_time = now + fair_period;
            state.time_slice_ns = time_slice_ns;
            state.time_slice_used_ns = SchedDuration::from_raw(0);
            state.activation_count += 1;
            ktrace::end_scope!(trace, "invalid_period" => true);
            return;
        }
        let old_utilization = SchedUtilization::from(state.time_slice_ns / old_effective_period);
        // SAFETY: `queue_lock_` is held.
        let reciprocal_fair_period = unsafe { self.reciprocal_fair_period() };

        let new_utilization = SchedUtilization::from(time_slice_ns * reciprocal_fair_period);
        let utilization_delta = new_utilization - old_utilization;

        let old_remaining_time_slice_ns = state.remaining_time_slice_ns();
        let new_remaining_time_slice =
            old_remaining_time_slice_ns + utilization_delta * time_until_finish_time_ns;

        // Update the dynamic parameters, clamping the remaining time slice to the end
        // of the period.
        state.time_slice_ns = time_slice_ns;
        state.time_slice_used_ns =
            time_slice_ns - core::cmp::min(new_remaining_time_slice, time_until_finish_time_ns);

        let period_delta = fair_period - old_effective_period;
        state.start_time = state.finish_time - fair_period;

        ktrace::end_scope!(
            trace,
            "r_i" => old_remaining_time_slice_ns,
            "r_i'" => new_remaining_time_slice,
            "r_{i,e}" => state.remaining_time_slice_ns(),
            "dU_i" => utilization_delta,
            "dT_i" => period_delta,
            "d_i" => time_until_finish_time_ns,
            "eligible" => state.start_time <= now,
        );
    }

    /// Removes the thread from this CPU's scheduler to move it to another CPU
    /// (i.e. stealing or migration). This method does not require the thread to be
    /// locked exclusively, and consequently leaves a stale value for the thread's
    /// current CPU id. The stale value is later corrected when the thread is
    /// locked exclusively and added to the new target CPU by calling `insert`.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with this scheduler, and
    /// the caller must hold `queue_lock_`. When `stolen_by` is `INVALID_CPU` (the
    /// thread is blocking, exiting or being migrated by its own CPU rather than
    /// stolen), the caller must also hold `thread`'s lock: only then are the
    /// thread's state and reservation record read and written.
    pub(super) unsafe fn remove(&self, now: SchedTime, thread: *mut Thread, stolen_by: CpuNum) {
        let _trace = local_ktrace_begin_scope!(DETAILED, "remove");
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held.
        // We project `SchedulerState` and `EffectiveProfile` fields via raw pointers
        // rather than forming `&mut SchedulerState` or `&EffectiveProfile` because
        // `steal_work` calls `remove` under `queue_lock_` alone while another CPU
        // may hold `thread`'s lock.
        unsafe {
            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
            let state_ptr = Thread::scheduler_state_raw(thread);
            let ep_ptr = &raw const (*state_ptr).effective_profile;

            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(!queue_state.in_queue());

            // Ensure that removal happens only once, even if block() is called multiple times.
            if queue_state.on_remove(stolen_by) {
                let expected_runtime_ns = (*state_ptr).expected_runtime_ns;
                let discipline = EffectiveProfile::discipline_raw(ep_ptr);

                // Keep a blocking fair thread's variable demand reserved on this CPU for one
                // fair period so a periodic thread finds the processing rate still provisioned
                // when it wakes. Not when stolen or migrating (the thread is still ready): the
                // demand moves with the thread, and a reservation it may still hold on another
                // CPU stays valid. Reserve before withdrawing the expected runtime so the
                // exported demand never dips. The thread's state and reservation record are
                // only touched when `thread`'s lock is held (`stolen_by == INVALID_CPU`).
                if stolen_by == INVALID_CPU {
                    let thread_state = (*state_ptr).state;
                    if thread_state != ThreadState::Ready {
                        (*state_ptr).variable_reservation_cpu = NO_RESERVATION_CPU;
                        // Likewise for the deadline record: set again below only if a
                        // reservation is added on this block.
                        (*state_ptr).deadline_reservation_cpu = NO_RESERVATION_CPU;
                        if discipline == SchedDiscipline::Fair
                            && thread_state != ThreadState::Death
                            && expected_runtime_ns >= K_MINIMUM_FAIR_CAPACITY
                            && variable_demand_reservation_enabled()
                            && self.power_level_control_is_enabled()
                        {
                            let utilization = core::cmp::min(
                                SchedUtilization::from(
                                    K_RECIPROCAL_DEFAULT_FAIR_PERIOD * expected_runtime_ns,
                                ),
                                K_THREAD_UTILIZATION_MAX,
                            );
                            let until = now + K_DEFAULT_FAIR_PERIOD;
                            if (*self.state.get()).variable_reservation_cache.add_evicting_expired(
                                Thread::tid_ptr(thread),
                                now,
                                until,
                                utilization,
                            ) {
                                (*state_ptr).variable_reservation_cpu = self.this_cpu() as u8;
                                (*state_ptr).variable_reservation_until = until;
                            }
                        }
                    }
                }

                // Only fair threads contribute to the CPU's variable demand; a deadline
                // thread's demand is its declared utilization, accounted for below.
                if discipline == SchedDiscipline::Fair {
                    let delta = SchedDuration::from_raw(-expected_runtime_ns.raw_value());
                    self.update_total_expected_runtime(delta);

                    let mut weight_total = self.weight_total();
                    weight_total -= (*ep_ptr).weight;
                    debug_assert!(weight_total.raw_value() >= 0);
                    self.set_weight_total(weight_total);
                    self.update_fair_bandwidth_period(now);
                } else {
                    // Add the thread to the bandwidth demand cache and adjust the total
                    // demand if there was an eviction of another active entry. If the thread
                    // is being stolen, simply remove its demand from the total demand, since
                    // its influence is migrating to another CPU.
                    let deadline = EffectiveProfile::deadline_raw(ep_ptr);
                    let mut utilization_to_remove = deadline.utilization;
                    if self.power_level_control_is_enabled() && stolen_by == INVALID_CPU {
                        // The thread's lock is held (see `# Safety`): record where the
                        // reservation lives so CPU selection can check it is still present.
                        let (withdraw, slot) = self.bandwidth_reservation_cache_add(
                            Thread::tid_ptr(thread),
                            (*state_ptr).finish_time,
                            utilization_to_remove,
                        );
                        utilization_to_remove = withdraw;
                        if let Some(slot) = slot {
                            (*state_ptr).deadline_reservation_cpu = self.this_cpu() as u8;
                            (*state_ptr).deadline_reservation_slot = slot as u8;
                            (*state_ptr).deadline_reservation_utilization = deadline.utilization;
                        }
                    }

                    if self.is_critical_deadline_thread(thread) {
                        let mut critical_deadline_utilization =
                            self.critical_deadline_utilization();
                        critical_deadline_utilization -= deadline.utilization;
                        debug_assert!(critical_deadline_utilization.raw_value() >= 0);
                        self.set_critical_deadline_utilization(critical_deadline_utilization);
                    }

                    let delta_util = SchedUtilization::from_raw(-utilization_to_remove.raw_value());
                    self.update_total_deadline_utilization(delta_util);
                }

                let runnable_task_count = self.runnable_task_count();
                debug_assert!(runnable_task_count > 0);
                self.set_runnable_task_count(runnable_task_count - 1);
                self.trace_total_runnable_threads();
            }
        }
    }

    /// Makes a thread active on this CPU's scheduler and inserts it into the
    /// run queue tree.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    pub(super) unsafe fn insert(&self, now: SchedTime, thread: *mut Thread, placement: Placement) {
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding a long-lived `&mut SchedulerState`
        // across `adjust_fair_bandwidth`, `update_activation`, and `queue_thread`, which
        // themselves borrow `thread`'s `SchedulerState`.
        unsafe {
            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
            let state_ptr = Thread::scheduler_state_raw(thread);
            let start_time = (*state_ptr).start_time;
            let finish_time = (*state_ptr).finish_time;

            let _trace = local_ktrace_begin_scope!(
                DETAILED,
                "insert",
                "start time" => start_time,
                "finish time" => finish_time,
                "expired finish time" => now >= finish_time,
            );

            debug_assert_eq!((*state_ptr).state, ThreadState::Ready);
            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(
                self.is_scheduler_active_locked()
                    || (*state_ptr).hard_affinity == cpu_num_to_mask(self.this_cpu())
            );

            // Ensure insertion happens only once, even if unblock is called multiple times.
            if queue_state.on_insert() {
                // Insertion can happen from a different CPU. Set the thread's current
                // CPU to the one this scheduler instance services.
                (*state_ptr).curr_cpu = self.this_cpu();
                // Any demand still reserved for this thread on this CPU is superseded by its
                // expected runtime being counted again below; drop it so it is not counted twice.
                // A reservation left on a different CPU expires on its own.
                let dropped_variable_reservation = if variable_demand_reservation_enabled()
                    && self.power_level_control_is_enabled()
                {
                    (*self.state.get()).variable_reservation_cache.remove(Thread::tid_ptr(thread))
                } else {
                    SchedUtilization::from_raw(0)
                };
                if (*state_ptr).variable_reservation_cpu == self.this_cpu() as u8 {
                    (*state_ptr).variable_reservation_cpu = NO_RESERVATION_CPU;
                }
                // Placement is done: drop the record of any deadline reservation, whatever the
                // thread's discipline is now (it may have changed while blocked). One left on
                // another CPU expires or is cleared there on its own.
                (*state_ptr).deadline_reservation_cpu = NO_RESERVATION_CPU;
                // Any pending demand-driven migration is resolved by this placement. The thread
                // saturated its previous CPU, so its demand is known to be at least that CPU's
                // maximum rate even though its estimate (bounded by what that CPU supplied)
                // reads lower. Raise the estimate to that bound so the thread is not immediately
                // stolen back by an idle CPU of the class it just left (see `steal_work`), and so
                // the new CPU's demand reflects it until the next sample.
                if (*state_ptr).demand_migration_pending {
                    (*state_ptr).demand_migration_pending = false;
                    if (*state_ptr).effective_profile.is_fair()
                        && (*state_ptr).last_cpu != INVALID_CPU
                    {
                        let last_cpu_max_rate = SchedProcessingRate::from_raw(
                            (*(*scheduler_get((*state_ptr).last_cpu)).state.get())
                                .exported_max_processing_rate
                                .load(),
                        );
                        let this_cpu_max_rate = SchedProcessingRate::from_raw(
                            (*self.state.get()).exported_max_processing_rate.load(),
                        );
                        // Only when the thread did move to a larger CPU: if placement fell
                        // back to its last CPU or to a sibling of the same class (the target
                        // filled up after the queue lock dropped), an inflated estimate would
                        // only stop idle siblings from stealing it later.
                        if this_cpu_max_rate > last_cpu_max_rate {
                            let floor_runtime_ns = SchedDuration::from(
                                ThreadDemand::migration_placement_utilization(
                                    SchedUtilization::from_raw(0),
                                    last_cpu_max_rate,
                                ) * K_DEFAULT_FAIR_PERIOD,
                            );
                            if (*state_ptr).expected_runtime_ns < floor_runtime_ns {
                                (*state_ptr).expected_runtime_ns = floor_runtime_ns;
                            }
                        }
                    }
                }
                if (*state_ptr).effective_profile.is_fair() {
                    // Only fair threads contribute to the CPU's variable demand; a deadline
                    // thread's demand is its declared utilization, accounted for below.
                    self.update_total_expected_runtime((*state_ptr).expected_runtime_ns);

                    let mut weight_total = self.weight_total();
                    weight_total += (*state_ptr).effective_profile.weight;
                    debug_assert!(weight_total.raw_value() > 0);
                    self.set_weight_total(weight_total);

                    self.update_fair_bandwidth_period(now);

                    // If the thread is unblocking, set the start and finish time using the new
                    // period.
                    // TODO(https://fxbug.dev/322207536): Stop resetting start and finish times
                    // when unblocking once we solve races higher in the stack.
                    let enable_new_wakeup = enable_new_wakeup_accounting();
                    if !enable_new_wakeup && placement == Placement::Insertion {
                        let period = (*state_ptr).effective_period();
                        (*state_ptr).start_time = now;
                        (*state_ptr).finish_time = now + period;
                    }
                    let remaining_ns = (*state_ptr).remaining_time_slice_ns();
                    if remaining_ns.raw_value() > 0 && (*state_ptr).finish_time > now {
                        self.adjust_fair_bandwidth(thread, now);
                        // If we're unblocking, update the start and finish time again now that
                        // we've adjusted the fair bandwidth.
                        // TODO(https://fxbug.dev/322207536): Stop resetting start and finish
                        // times when unblocking once we solve races higher in the stack.
                        if !enable_new_wakeup && placement == Placement::Insertion {
                            let period = (*state_ptr).effective_period();
                            (*state_ptr).start_time = now;
                            (*state_ptr).finish_time = now + period;
                        }
                    }
                } else {
                    // The thread blocked as a fair thread and wakes as a deadline thread (via
                    // inheritance or a profile change). The fair branch above refreshes the
                    // exported fair demand through `update_total_expected_runtime`; this branch
                    // does not, so refresh it here if dropping the reservation changed it.
                    // Otherwise cross-CPU readers would count both the cancelled fair
                    // reservation and the new deadline load until the next fair event here.
                    if dropped_variable_reservation.raw_value() > 0 {
                        self.trace_fair_demand();
                    }

                    // Remove the thread from the bandwidth demand cache, if present, and
                    // subtract any cached utilization that is still reflected in the
                    // total demand. This value may be different than the thread's current
                    // bandwidth demand due to bandwidth inheritance or a profile change since
                    // last blocking.
                    // TODO(eieio): Optimize based on placement type?
                    let utilization_to_remove = if self.power_level_control_is_enabled() {
                        self.bandwidth_reservation_cache_remove(Thread::tid_ptr(thread))
                    } else {
                        SchedUtilization::from_raw(0)
                    };

                    let deadline_util = (*state_ptr).effective_profile.deadline().utilization;
                    if (*state_ptr).effective_profile.is_deadline()
                        && (*state_ptr).effective_profile.critical
                    {
                        let mut critical_deadline_utilization =
                            self.critical_deadline_utilization();
                        critical_deadline_utilization += deadline_util;
                        self.set_critical_deadline_utilization(critical_deadline_utilization);
                        if critical_deadline_utilization > K_CPU_UTILIZATION_LIMIT {
                            static LAST_LOG_TIME_NS: core::sync::atomic::AtomicI64 =
                                core::sync::atomic::AtomicI64::new(0);
                            let last_ns =
                                LAST_LOG_TIME_NS.load(core::sync::atomic::Ordering::Relaxed);
                            if now.raw_value() - last_ns >= sched_s(1).raw_value()
                                && LAST_LOG_TIME_NS
                                    .compare_exchange(
                                        last_ns,
                                        now.raw_value(),
                                        core::sync::atomic::Ordering::Relaxed,
                                        core::sync::atomic::Ordering::Relaxed,
                                    )
                                    .is_ok()
                            {
                                warn_critical_deadline_utilization_exceeded(
                                    critical_deadline_utilization,
                                    self.this_cpu(),
                                );
                            }
                        }
                    }

                    self.update_total_deadline_utilization(deadline_util - utilization_to_remove);
                }

                // Increase the processing rate when the required utilization increases
                // beyond the current rate, accounting for current limits, provided this
                // scheduler is currently active.
                if self.is_scheduler_active_locked() {
                    self.power_level_control_update_rate();
                }

                let runnable_task_count = self.runnable_task_count() + 1;
                debug_assert!(runnable_task_count > 0);
                self.set_runnable_task_count(runnable_task_count);
                self.trace_total_runnable_threads();

                // Start a new activation, if necessary.
                self.update_activation(thread, now);

                if placement != Placement::Association {
                    self.queue_thread(thread, placement, now);
                } else {
                    // Connect the flow into the previous queue to the new queue.
                    local_ktrace_flow_step!(FLOW, "sched_latency", (*state_ptr).flow_id);
                }
            }
        }
    }

    /// Evaluates the fair bandwidth demand and updates the period scale, preventing fair bandwidth
    /// time slices from becoming too small, and causing thrashing, by ensuring that threads with
    /// the minimum weight in the queue get at least the minimum capacity.
    ///
    /// To guarantee that a fair bandwidth thread receives at least a minimum capacity, the
    /// following relationship must hold:
    ///
    ///   w_min / w_total >= C_min / T_default
    ///
    /// Where:
    ///
    ///   w_min is the minimum weight of threads in the run queue and the active thread.
    ///   w_total is the total weight of the run queue.
    ///   C_min is the minimum capacity.
    ///   T_default is the default fair task period.
    ///
    /// If this relationship does not hold, a scale factor is applied to expand the fair task period
    /// and ensure that tasks with the minimum weight receive the minimum capacity:
    ///
    ///   s = C_min / T_default * w_total / w_min
    ///
    /// # Safety
    /// The caller must hold this scheduler's `queue_lock_`. On the C++ side
    /// `rust_state_` is `TA_GUARDED(queue_lock_)`, so holding the lock gives this
    /// call exclusive access to the fair run queue and `fair_affine_transform`
    /// for its duration.
    pub(super) unsafe fn update_fair_bandwidth_period(&self, now: SchedTime) {
        // SAFETY: The caller holds `queue_lock_`, which guards `active_thread_weight`.
        let active_thread_weight = unsafe { (*self.state.get()).active_thread_weight };

        // Returns the minimum weight of the run queue, including the active thread.
        let get_min_weight = || {
            // SAFETY: The caller holds `queue_lock_`, so the fair run queue cannot
            // change while this shared reference is live.
            let fair_run_queue = unsafe { &*self.fair_run_queue() };
            if fair_run_queue.is_empty() {
                return active_thread_weight;
            }
            // Note that `root_cursor()` is only meaningful for a non-empty tree: the root
            // pointer of an empty `WavlTree` is null rather than the sentinel.
            let root = fair_run_queue.root_cursor().get().expect("non-empty run queue has a root");
            // SAFETY: `root` is a live thread enqueued on this scheduler, and `queue_lock_`
            // is held, which guards its `subtree_invariants`.
            unsafe {
                self.assert_in_run_queue(root);
                core::cmp::min(
                    active_thread_weight,
                    (*Thread::scheduler_state_raw(root)).subtree_invariants.min_weight,
                )
            }
        };

        let min_weight = get_min_weight();
        // SAFETY: Forwarded from the caller.
        let weight_total = unsafe { self.weight_total() };

        // `fair_affine_transform` is guarded by `queue_lock_`, which the caller holds.
        // Access it through a raw pointer so that no reference is live across the
        // calls to `set_fair_period`.
        let affine = unsafe { &raw mut (*self.state.get()).fair_affine_transform };

        if min_weight < weight_total * K_MIN_FAIR_UTILIZATION {
            let min_utilization = SchedUtilization::from(min_weight / weight_total);
            let slope = Slope::from(min_utilization / K_MIN_FAIR_UTILIZATION);
            let slope = core::cmp::max(slope, Affine::K_MIN_SLOPE);

            // SAFETY: `queue_lock_` is held (see above).
            if unsafe { (*affine).slope } != slope {
                // SAFETY: As above.
                unsafe { (*affine).change_slope_at_monotonic_time(now, slope) };
                let fair_period = SchedDuration::from(K_DEFAULT_FAIR_PERIOD / slope);
                // SAFETY: Forwarded from the caller.
                unsafe { self.set_fair_period(fair_period) };
            }
        } else if unsafe { (*affine).slope } != Affine::K_MAX_SLOPE {
            // SAFETY: `queue_lock_` is held (see above).
            unsafe { (*affine).change_slope_at_monotonic_time(now, Affine::K_MAX_SLOPE) };
            // SAFETY: Forwarded from the caller.
            unsafe { self.set_fair_period(K_DEFAULT_FAIR_PERIOD) };
        }
    }

    /// Evaluates the given `run_queue` for the thread with the earliest finish time
    /// that has a start time earlier than or equal to the given `eligible_time` and
    /// passes the given `predicate`, and asserts that any returned thread is
    /// associated with this scheduler.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, which protects `run_queue` and the
    /// scheduler state of threads in it.
    unsafe fn find_earliest_eligible_thread<F>(
        &self,
        run_queue: &RunQueue,
        eligible_time: SchedTime,
        predicate: F,
    ) -> *mut Thread
    where
        F: Fn(*mut Thread) -> bool,
    {
        // SAFETY: `queue_lock_` is held by the caller.
        let out = unsafe { find_earliest_eligible_thread(run_queue, eligible_time, predicate) };
        if !out.is_null() {
            // SAFETY: `out` is in `run_queue` and `queue_lock_` is held.
            unsafe { self.assert_in_scheduler(out) };
        }
        out
    }

    /// Returns true if there is at least one eligible deadline thread in the
    /// run queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn is_deadline_thread_eligible(&self, eligible_time: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller, which guards the deadline run
        // queues and the `start_time` of threads enqueued in them.
        unsafe {
            let critical_queue = self.critical_deadline_queue();
            let deadline_queue = self.deadline_queue();

            for queue in [critical_queue, deadline_queue] {
                if let Some(front) = (*queue).front() {
                    self.assert_in_run_queue(front);
                    let state_ptr = Thread::scheduler_state_raw(front);
                    if (*state_ptr).start_time <= eligible_time {
                        return true;
                    }
                }
            }
            false
        }
    }

    /// Returns true if there is at least one eligible fair thread in the run
    /// queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn is_fair_thread_eligible(&self, eligible_time: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the `start_time` of enqueued threads.
        unsafe {
            let fair_queue = self.fair_run_queue();
            let Some(front_ref) = (*fair_queue).front() else {
                return false;
            };

            let variable_eligible_time = self.monotonic_to_variable(eligible_time);
            self.assert_in_run_queue(front_ref);
            let state_ptr = Thread::scheduler_state_raw(front_ref);
            (*state_ptr).start_time <= variable_eligible_time
        }
    }

    /// Returns true if the given thread is critical deadline scheduled.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold either
    /// `queue_lock_` (if `thread` is associated with this scheduler) or at least
    /// shared access to `thread`'s lock.
    pub(super) unsafe fn is_critical_deadline_thread(&self, thread: *const Thread) -> bool {
        // SAFETY: The caller holds `queue_lock_` or `thread`'s lock, synchronizing
        // access to `effective_profile.critical`. We project through a raw pointer
        // rather than forming `&SchedulerState` because `dirty_flags` may be written
        // under `thread`'s lock alone.
        unsafe {
            let state = Thread::scheduler_state_raw(thread);
            (*state).effective_profile.critical
        }
    }

    /// Dequeues the eligible thread with the earliest deadline. The caller must
    /// ensure that there is at least one eligible thread in either the critical
    /// deadline run queue or the deadline run queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_deadline_thread(&self, eligible_time: SchedTime) -> DequeueResult {
        let trace = local_ktrace_begin_scope!(DETAILED, "dequeue_deadline_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the deadline run
        // queues, power level control state, and the SOVs (`start_time`, `finish_time`,
        // queue node) of threads enqueued in this scheduler (matching C++
        // `MarkHasOwnedThreadAccess`).
        unsafe {
            let critical_queue = self.critical_deadline_queue_mut();
            let deadline_queue = self.deadline_queue_mut();
            debug_assert!(!(*critical_queue).is_empty() || !(*deadline_queue).is_empty());

            let critical_thread =
                self.find_earliest_eligible_thread(&*critical_queue, eligible_time, accept_all);

            let is_oversubscribed = self.normalized_utilization() > K_CPU_UTILIZATION_LIMIT;

            let eligible_thread = if is_oversubscribed && !critical_thread.is_null() {
                critical_thread
            } else {
                let normal_thread =
                    self.find_earliest_eligible_thread(&*deadline_queue, eligible_time, accept_all);
                // There must be at least one eligible deadline thread, whether critical or
                // normal.
                debug_assert!(!critical_thread.is_null() || !normal_thread.is_null());
                self.earliest_deadline_thread(critical_thread, normal_thread)
            };

            debug_assert!(
                !eligible_thread.is_null(),
                "eligible_time={}",
                eligible_time.raw_value()
            );

            // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
            // and the thread is in a run queue protected by the same lock.
            let is_critical = self.is_critical_deadline_thread(eligible_thread);
            let queue = if is_critical { critical_queue } else { deadline_queue };
            pin_run_queue(queue).erase_raw(eligible_thread);
            self.trace_thread_queue_event(
                ktrace::intern_string!("tqe_deque_deadline"),
                eligible_thread,
            );
            debug_assert_eq!(
                (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                QueueDisposition::Associated
            );

            let state_ptr = Thread::scheduler_state_raw(eligible_thread);
            let start_time = (*state_ptr).start_time;
            let finish_time = (*state_ptr).finish_time;
            if finish_time <= eligible_time {
                COUNTER_DEADLINE_PAST.add(1);
            }

            ktrace::end_scope!(
                trace,
                "start time" => start_time,
                "finish time" => finish_time,
            );

            DequeueResult::from_thread(eligible_thread)
        }
    }

    /// Dequeues the eligible thread with the earliest virtual finish time. The
    /// caller must ensure that there is at least one thread in the queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_fair_thread(&self, monotonic_eligible_time: SchedTime) -> DequeueResult {
        let trace = local_ktrace_begin_scope!(DETAILED, "dequeue_fair_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the SOVs (`start_time`, `finish_time`,
        // `subtree_invariants`, queue node) of threads enqueued in this scheduler
        // (matching C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let fair_queue = self.fair_run_queue_mut();

            // Convert monotonic eligible time to variable time to compare with fair run
            // queue values.
            let mut variable_eligible_time = self.monotonic_to_variable(monotonic_eligible_time);

            // `earliest_thread`'s scheduler variables may be accessed here: `queue_lock_`
            // is held and the thread is in a run queue protected by the same lock.
            let earliest_thread: *const Thread =
                (*fair_queue).front().map_or(core::ptr::null(), core::ptr::from_ref);
            debug_assert!(!earliest_thread.is_null());
            let earliest_state_ptr = Thread::scheduler_state_raw(earliest_thread);

            // If there are no eligible fair threads, snap the variable timeline to the
            // earliest start time.
            let earliest_start = (*earliest_state_ptr).start_time;
            if variable_eligible_time < earliest_start {
                COUNTER_FAIR_TIMELINE_SNAP_COUNT.add(1);
                let diff = earliest_start - variable_eligible_time;
                COUNTER_FAIR_TIMELINE_SNAP_TIME.add(diff.raw_value());

                (*self.state.get())
                    .fair_affine_transform
                    .snap(monotonic_eligible_time, earliest_start);
                variable_eligible_time = earliest_start;
            }

            let eligible_thread = self.find_earliest_eligible_thread(
                &*fair_queue,
                variable_eligible_time,
                accept_all,
            );
            debug_assert!(
                !eligible_thread.is_null(),
                "vearliest_start={}, veligible_time={} , vstart_time={}, vfinish_time={}, vmin_finish_time={}!",
                earliest_start.raw_value(),
                variable_eligible_time.raw_value(),
                (*earliest_state_ptr).start_time.raw_value(),
                (*earliest_state_ptr).finish_time.raw_value(),
                (*earliest_state_ptr).subtree_invariants.min_finish_time.raw_value(),
            );

            // Same argument as before for `MarkHasOwnedThreadAccess(*eligible_thread)`:
            // we are holding `queue_lock_`, and we just found this thread in the scheduler.
            pin_run_queue(fair_queue).erase_raw(eligible_thread);
            self.trace_thread_queue_event(
                ktrace::intern_string!("tqe_deque_fair"),
                eligible_thread,
            );
            debug_assert_eq!(
                (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                QueueDisposition::Associated
            );

            let state_ptr = Thread::scheduler_state_raw(eligible_thread);
            let var_start_time = (*state_ptr).start_time;
            let var_finish_time = (*state_ptr).finish_time;
            let mono_start_time_ns = self.variable_to_monotonic(var_start_time);
            let mono_finish_time_ns = self.variable_to_monotonic(var_finish_time);

            ktrace::end_scope!(
                trace,
                "var_start_time" => var_start_time,
                "var_finish_time" => var_finish_time,
                "mono_start_time" => mono_start_time_ns,
                "mono_finish_time" => mono_finish_time_ns,
            );

            DequeueResult::with_pending_update(
                eligible_thread,
                mono_start_time_ns,
                mono_finish_time_ns,
            )
        }
    }

    /// Returns the eligible fair thread in the run queue with a finish time
    /// earlier than the given finish time, or null if one does not exist.
    ///
    /// See the note in `find_earliest_eligible_thread` for lifecycle rules for the
    /// returned pointer (if any).
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn find_earlier_fair_thread(
        &self,
        eligible_time: SchedTime,
        finish_time: SchedTime,
    ) -> *mut Thread {
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the `finish_time` of enqueued threads
        // (matching C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let fair_queue = self.fair_run_queue();
            // Convert monotonic to variable times to compare with fair run queue values.
            let variable_eligible_time = self.monotonic_to_variable(eligible_time);
            let variable_finish_time = self.monotonic_to_variable(finish_time);

            let eligible_thread = self.find_earliest_eligible_thread(
                &*fair_queue,
                variable_eligible_time,
                accept_all,
            );

            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let state_ptr = Thread::scheduler_state_raw(eligible_thread);
                if (*state_ptr).finish_time < variable_finish_time {
                    return eligible_thread;
                }
            }
            core::ptr::null_mut()
        }
    }

    /// Removes the eligible fair thread with a finish time earlier than the given
    /// finish time and returns it, or an empty result if one does not exist.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_earlier_fair_thread(
        &self,
        eligible_time: SchedTime,
        finish_time: SchedTime,
    ) -> DequeueResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "dequeue_earlier_fair_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the SOVs (`start_time`, `finish_time`,
        // queue node) of threads enqueued in this scheduler (matching C++
        // `MarkHasOwnedThreadAccess`).
        unsafe {
            let eligible_thread = self.find_earlier_fair_thread(eligible_time, finish_time);
            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let fair_queue = self.fair_run_queue_mut();
                pin_run_queue(fair_queue).erase_raw(eligible_thread);
                self.trace_thread_queue_event(
                    ktrace::intern_string!("tqe_deque_earlier_fair"),
                    eligible_thread,
                );
                debug_assert_eq!(
                    (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                    QueueDisposition::Associated
                );

                let state_ptr = Thread::scheduler_state_raw(eligible_thread);
                let mono_start_time_ns = self.variable_to_monotonic((*state_ptr).start_time);
                let mono_finish_time_ns = self.variable_to_monotonic((*state_ptr).finish_time);

                DequeueResult::with_pending_update(
                    eligible_thread,
                    mono_start_time_ns,
                    mono_finish_time_ns,
                )
            } else {
                DequeueResult::empty()
            }
        }
    }

    /// Removes the eligible deadline thread with a finish time earlier than the
    /// given reference thread's finish time and criticality and returns it, or an
    /// empty result if one does not exist.
    ///
    /// # Safety
    /// `reference_thread` must point to a valid `Thread`, and the caller must hold
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock.
    unsafe fn dequeue_earlier_deadline_thread(
        &self,
        eligible_time: SchedTime,
        reference_thread: *const Thread,
    ) -> DequeueResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "dequeue_earlier_deadline_thread");
        // SAFETY: `queue_lock_` and `reference_thread`'s lock are held by the caller,
        // guarding the deadline run queues and the SOVs of enqueued threads (matching
        // C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let eligible_thread =
                self.find_earlier_deadline_thread(eligible_time, reference_thread);
            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let is_critical = self.is_critical_deadline_thread(eligible_thread);
                let queue = if is_critical {
                    self.critical_deadline_queue_mut()
                } else {
                    self.deadline_queue_mut()
                };
                pin_run_queue(queue).erase_raw(eligible_thread);
                self.trace_thread_queue_event(
                    ktrace::intern_string!("tqe_deque_earlier_deadline"),
                    eligible_thread,
                );
                debug_assert_eq!(
                    (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                    QueueDisposition::Associated
                );
                DequeueResult::from_thread(eligible_thread)
            } else {
                DequeueResult::empty()
            }
        }
    }

    /// Adds a thread to the run queue tree. The thread must be active on this
    /// CPU.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    pub(super) unsafe fn queue_thread(
        &self,
        thread: *mut Thread,
        placement: Placement,
        now: SchedTime,
    ) {
        let trace = local_ktrace_begin_scope!(
            DETAILED,
            "queue_thread",
            "placement" => placement_to_str(placement),
        );
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding `&mut SchedulerState` across
        // `insert_raw` (whose WAVLTree observer hooks borrow `thread`'s `SchedulerState`)
        // and `trace_thread_queue_event`.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(thread);

            debug_assert_eq!((*state_ptr).state, ThreadState::Ready);
            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(placement != Placement::Association);

            // Check the consistency of the start and finish times before adding the
            // thread to the run queue.
            // LINT.IfChange(scheduler_start_finish_time)
            debug_assert!(
                (*state_ptr).start_time < (*state_ptr).finish_time,
                "state.start_time < state.finish_time: now={} start={} finish={} \
                 remaining_time_slice={} fair_period={} mono_ref={} var_ref={} slope={}\n",
                now.raw_value(),
                (*state_ptr).start_time.raw_value(),
                (*state_ptr).finish_time.raw_value(),
                (*state_ptr).remaining_time_slice_ns().raw_value(),
                self.fair_period().raw_value(),
                (*self.state.get()).fair_affine_transform.monotonic_reference_time.raw_value(),
                (*self.state.get()).fair_affine_transform.variable_reference_time.raw_value(),
                (*self.state.get()).fair_affine_transform.slope,
            );
            // LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml:scheduler_start_finish_time)

            // Only update the enqueue time and emit a flow event if this is an insertion,
            // preemption, or migration. In contrast, an adjustment only changes the queue
            // position in the same queue due to a parameter change and should not perform
            // these actions.
            if !matches!(placement, Placement::Adjustment) {
                if matches!(placement, Placement::Migration) {
                    // Connect the flow into the previous queue to the new queue.
                    local_ktrace_flow_step!(FLOW, "sched_latency", (*state_ptr).flow_id);
                } else {
                    // Reuse this member to track the time the thread enters the run queue. It
                    // is not read outside of the scheduler unless the thread state is
                    // THREAD_RUNNING.
                    (*state_ptr).last_started_running = now;
                    let flow_id = self.next_flow_id();
                    (*state_ptr).flow_id = flow_id;
                    local_ktrace_flow_begin!(FLOW, "sched_latency", flow_id);
                }
            }

            let is_fair = (*state_ptr).effective_profile.is_fair();
            let is_critical = (*state_ptr).effective_profile.critical;

            // Insert the thread into the appropriate run queue.
            if is_fair {
                // Convert start and finish times to variable time before inserting.
                // TODO(eieio): Convert from standard period to local period.
                self.monotonic_to_variable_in_place(&mut (*state_ptr).start_time);
                self.monotonic_to_variable_in_place(&mut (*state_ptr).finish_time);

                let fair_queue = self.fair_run_queue_mut();
                pin_run_queue(fair_queue).insert_raw(thread);
            } else {
                let queue = if is_critical {
                    self.critical_deadline_queue_mut()
                } else {
                    self.deadline_queue_mut()
                };
                pin_run_queue(queue).insert_raw(thread);
            }

            if !matches!(placement, Placement::Adjustment) {
                self.trace_thread_queue_event(ktrace::intern_string!("tqe_enque"), thread);
            }

            ktrace::end_scope!(
                trace,
                "start time" => (*state_ptr).start_time,
                "finish time" => (*state_ptr).finish_time,
            );
        }
    }

    /// Removes a specific thread from its current `RunQueue`. Note that the thread
    /// must currently exist in its queue, it is an error otherwise.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    pub(super) unsafe fn erase_from_queue(&self, thread: *mut Thread) {
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding `&mut SchedulerState` across
        // `erase_raw` (whose WAVLTree observer hooks borrow `thread`'s `SchedulerState`).
        unsafe {
            debug_assert!((*Thread::scheduler_queue_state_raw(thread)).in_queue());
            let state_ptr = Thread::scheduler_state_raw(thread);
            let is_fair = (*state_ptr).effective_profile.is_fair();
            let is_critical = (*state_ptr).effective_profile.critical;

            let queue = if is_fair {
                self.fair_run_queue_mut()
            } else if is_critical {
                self.critical_deadline_queue_mut()
            } else {
                self.deadline_queue_mut()
            };

            pin_run_queue(queue).erase_raw(thread);

            if is_fair {
                self.variable_to_monotonic_in_place(&mut (*state_ptr).start_time);
                self.variable_to_monotonic_in_place(&mut (*state_ptr).finish_time);
            }
        }
    }

    /// Removes the thread at the head of the first eligible run queue. If there is
    /// an eligible deadline thread, it takes precedence over available fair
    /// threads. If there is no eligible work, returns `EvaluateResult::steal_work()`
    /// to indicate that the caller should attempt to steal work from other busy CPUs
    /// or fall back to this scheduler's idle thread.
    ///
    /// In all cases where a thread is returned, the thread will not be locked, and
    /// will not be a member of any current run queue. One of the following *must*
    /// happen to the thread after this:
    ///
    /// 1) The thread is added back to one of these scheduler's run queues (this
    ///    is common during a PI interaction involving the thread).
    /// 2) The thread is flagged as `QueueDisposition::Associated` in its
    ///    scheduler-owned variables, before becoming the active thread in its
    ///    scheduler (after dropping the scheduler lock and re-obtaining the
    ///    thread's lock exclusively). This happens in `reschedule_common_helper`
    ///    when `evaluate_next_thread` chooses a new thread to run.
    /// 3) The thread is flagged as `QueueDisposition::Stolen` after being removed
    ///    from another scheduler's run queue, but before being locked exclusively
    ///    and re-inserted into its new scheduler's run queue.
    ///
    /// Note that these rules apply to *all* the `dequeue_*` methods.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_thread(&self, now: SchedTime) -> EvaluateResult {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            // During a relief cool-down, fair threads run ahead of deadline threads until they
            // have had their share of the window. See `fair_relief_owed`.
            if self.fair_relief_selects_fair(now) {
                core::hint::cold_path();
                // Count the selection only when it displaces deadline work. Without an eligible
                // deadline thread, the fair thread would have been selected anyway.
                if self.is_deadline_thread_eligible(now) {
                    COUNTER_FAIR_STARVATION_RELIEF_PICKS.add(1);
                }
                let res = self.dequeue_fair_thread(now);
                return EvaluateResult::selected(res);
            }

            if self.is_deadline_thread_eligible(now) {
                let res = self.dequeue_deadline_thread(now);
                return EvaluateResult::selected(res);
            }

            let fair_queue = self.fair_run_queue();
            if !(*fair_queue).is_empty() {
                let res = self.dequeue_fair_thread(now);
                return EvaluateResult::selected(res);
            }

            EvaluateResult::steal_work()
        }
    }

    /// Evaluates the schedule and returns the thread that should execute.
    ///
    /// # Safety
    /// `self` must have an initialized `this_cpu` (`< PerCpu::processor_count()`),
    /// `current_thread` must point to a valid `Thread`, and the caller must hold
    /// both `queue_lock_` and `current_thread`'s lock exclusively.
    pub(super) unsafe fn evaluate_next_thread(
        &self,
        now: SchedTime,
        current_thread: *mut Thread,
        current_is_migrating: bool,
    ) -> EvaluateResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "find_thread");

        // SAFETY: `self`'s `this_cpu` is initialized by `PerCpu::init` (so
        // `(self.this_cpu() as usize) < PerCpu::processor_count()`), `current_thread` is valid,
        // and both `queue_lock_` and `current_thread`'s lock are held exclusively by the caller.
        // We use `state_ptr` rather than holding `&SchedulerState` across `update_activation` and
        // `queue_thread`, both of which mutate `current_thread`'s `SchedulerState`.
        unsafe {
            // First things first. If we have pending power work, we choose the idle-power thread.
            if self.has_pending_power_work() {
                let idle_power_thread = PerCpu::get(self.this_cpu()).idle_power_thread.thread_ptr();
                return EvaluateResult::selected(DequeueResult::from_thread(idle_power_thread));
            }

            let state_ptr = Thread::scheduler_state_raw(current_thread);
            let is_idle = Thread::is_idle_ptr(current_thread);
            let is_runnable = (*state_ptr).state == ThreadState::Ready;
            let is_deadline = (*state_ptr).effective_profile.is_deadline();

            if is_runnable && !is_idle && !current_is_migrating {
                // Start a new activation, if necessary, before comparing with other threads.
                self.update_activation(current_thread, now);

                // Determine eligibility after updating the activation period.
                let is_eligible = (*state_ptr).start_time <= now;

                if is_deadline && !is_eligible {
                    // Ineligible deadline threads must wait until they become eligible again.
                    return self.dequeue_thread(now);
                }

                // During a relief cool-down, fair threads run ahead of deadline threads until
                // they have had their share of the window. See `fair_relief_owed`.
                let relief_owed = self.fair_relief_owed(now).raw_value() > 0;
                if relief_owed && is_deadline && !(*self.fair_run_queue()).is_empty() {
                    core::hint::cold_path();
                    COUNTER_FAIR_STARVATION_RELIEF_PICKS.add(1);
                    let res = self.dequeue_fair_thread(now);
                    return EvaluateResult::selected(res);
                }

                // A fair thread that is using the relief share is not preempted by deadline work.
                let fair_relief_running = relief_owed && !is_deadline;
                if !fair_relief_running && self.is_deadline_thread_eligible(now) {
                    if is_deadline {
                        // The current thread is deadline and eligible. Select the eligible
                        // thread with the earliest finish time, which may still be the current
                        // thread.
                        let earlier_thread_result =
                            self.dequeue_earlier_deadline_thread(now, current_thread);
                        if !earlier_thread_result.thread.is_null() {
                            return EvaluateResult::selected(earlier_thread_result);
                        }

                        // The current thread is eligible and has the earliest finish time.
                        return EvaluateResult::selected(DequeueResult::from_thread(
                            current_thread,
                        ));
                    }

                    // The current thread is fair. An eligible deadline thread should preempt
                    // the current thread.
                    let res = self.dequeue_deadline_thread(now);
                    return EvaluateResult::selected(res);
                }

                if !is_deadline {
                    if is_eligible {
                        if self.is_fair_thread_eligible(now) {
                            // Select the eligible fair thread with the earliest finish time,
                            // which may still be the current thread.
                            let finish_time = (*state_ptr).finish_time;
                            let earlier_thread_result =
                                self.dequeue_earlier_fair_thread(now, finish_time);
                            if !earlier_thread_result.thread.is_null() {
                                return EvaluateResult::selected(earlier_thread_result);
                            }
                        }

                        // The current fair thread has the earliest eligible finish time.
                        return EvaluateResult::selected(DequeueResult::from_thread(
                            current_thread,
                        ));
                    }

                    if self.is_fair_thread_eligible(now) {
                        // Select an eligible fair thread.
                        let res = self.dequeue_fair_thread(now);
                        return EvaluateResult::selected(res);
                    }

                    // No fair threads are currently eligible. Temporarily add the current
                    // thread to the run queue, before snapping the variable timeline to the
                    // earliest eligible time, to simplify selection in the updated timeline.
                    // Use Placement::Adjustment to avoid emitting inconsistent trace events.
                    self.queue_thread(current_thread, Placement::Adjustment, now);

                    // Snap the variable timeline to the earliest eligible time and select the
                    // thread with the earliest eligible finish time.
                    let next_thread = self.dequeue_fair_thread(now);
                    debug_assert!(!next_thread.thread.is_null());

                    // If the current thread is not selected to run again, it must be removed
                    // from the run queue to avoid being stolen during lock juggling. It will
                    // be returned to the run queue after the lock juggling is completed and
                    // before switching to the next thread.
                    if next_thread.thread != current_thread {
                        self.erase_from_queue(current_thread);
                    }

                    return EvaluateResult::selected(next_thread);
                }

                // The current deadline thread has remaining time and no eligible contender.
                debug_assert!(is_deadline);
                debug_assert!(is_eligible);
                return EvaluateResult::selected(DequeueResult::from_thread(current_thread));
            }

            // The thread is either no longer runnable, migrating, or the idle thread.
            self.dequeue_thread(now)
        }
    }

    /// Returns the time that the next deadline task will become eligible or infinite
    /// if there are no ready deadline tasks.
    ///
    /// # Safety
    /// The caller must hold the scheduler's `queue_lock_`, which guards the
    /// deadline run queues and the queued threads' `SchedulerState`.
    pub(super) unsafe fn get_next_eligible_time(&self) -> SchedTime {
        // SAFETY: `queue_lock_` is held.
        let critical_deadline_queue = unsafe { &*self.critical_deadline_queue() };
        // SAFETY: `queue_lock_` is held.
        let deadline_queue = unsafe { &*self.deadline_queue() };

        let get_eligible_time = |queue: &RunQueue| {
            queue.front().map_or(SchedTime::from_raw(ZX_TIME_INFINITE), |front| {
                // SAFETY: `front` is in `queue` and `queue_lock_` is held, so its
                // `SchedulerState` is valid for shared access (see the locking note on
                // `SchedulerState`).
                unsafe { (*Thread::scheduler_state_raw(front)).start_time }
            })
        };

        core::cmp::min(
            get_eligible_time(critical_deadline_queue),
            get_eligible_time(deadline_queue),
        )
    }

    /// Returns the completion time clamped to the start of the earliest deadline
    /// thread that will become eligible in that time frame.
    ///
    /// # Safety
    /// The caller must hold the scheduler's `queue_lock_`.
    pub(super) unsafe fn clamp_to_deadline(&self, completion_time: SchedTime) -> SchedTime {
        // SAFETY: Forwarded from the caller.
        core::cmp::min(completion_time, unsafe { self.get_next_eligible_time() })
    }

    /// Returns the eligible deadline thread in the run queue with a finish time
    /// earlier than the given reference thread's finish time and criticality, or
    /// null if one does not exist.
    ///
    /// See the note in `find_earliest_eligible_thread` for lifecycle rules for the
    /// returned pointer (if any).
    ///
    /// # Safety
    /// `reference_thread` must be valid, and the caller must hold the scheduler's
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock,
    /// which guard the deadline run queues and the reference thread's
    /// `SchedulerState`, respectively.
    unsafe fn find_earlier_deadline_thread(
        &self,
        eligible_time: SchedTime,
        reference_thread: *const Thread,
    ) -> *mut Thread {
        // The following logic governs how the scheduler finds an earlier deadline
        // thread than the reference thread based on system load:
        //
        // 1. **Scenario A: Feasible Total Demand.** When the combined demand of both
        //    critical and general queues is within CPU capacity:
        //    a. If both queues contain eligible tasks, the scheduler selects the task
        //       with the earliest eligible deadline, regardless of which queue it
        //       resides in.
        //    b. If only one queue has eligible tasks, the earliest eligible deadline
        //       task from that queue is selected.
        // 2. **Scenario B: Infeasible Total Demand (Oversubscription).** When total
        //    demand exceeds capacity, the system prioritizes the critical tier:
        //    a. If the critical deadline queue has eligible tasks, the scheduler
        //       selects the earliest eligible deadline task from this queue
        //       exclusively.
        //    b. The general deadline queue is only serviced if the critical deadline
        //       queue is empty or only has ineligible tasks.
        //
        // If the CPU is oversubscribed, an eligible critical deadline thread takes
        // precedence over any eligible general deadline thread, including the
        // reference thread. Otherwise, the scheduler selects the eligible deadline
        // thread with the earliest deadline, regardless of which type, including the
        // reference thread.
        // SAFETY: `queue_lock_` is held.
        let critical_deadline_queue = unsafe { self.critical_deadline_queue() };
        // SAFETY: `queue_lock_` is held.
        let deadline_queue = unsafe { self.deadline_queue() };

        // SAFETY: `queue_lock_` is held, keeping the run queue and its threads valid.
        let critical_thread = unsafe {
            self.find_earliest_eligible_thread(&*critical_deadline_queue, eligible_time, accept_all)
        };

        // SAFETY: `self` is valid and `queue_lock_` is held, which guards the power
        // level control state.
        let normalized_utilization = unsafe { self.normalized_utilization() };
        let is_oversubscribed = normalized_utilization > K_CPU_UTILIZATION_LIMIT;

        let eligible_thread = if is_oversubscribed && !critical_thread.is_null() {
            critical_thread
        } else {
            // SAFETY: `queue_lock_` is held, keeping the run queue and its threads valid.
            let normal_thread = unsafe {
                self.find_earliest_eligible_thread(&*deadline_queue, eligible_time, accept_all)
            };
            // SAFETY: Both threads are either null or in this scheduler's run queues,
            // which `queue_lock_` guards.
            unsafe { self.earliest_deadline_thread(critical_thread, normal_thread) }
        };

        let mut selected_thread = core::ptr::null_mut();
        if !eligible_thread.is_null() {
            // `eligible_thread` is in a run queue guarded by `queue_lock_`, but its own lock is not
            // held, so its `SchedulerState` is only read through the raw pointer, one field place at
            // a time, without forming a reference to the whole struct.
            // SAFETY: `eligible_thread` is valid; `scheduler_state_raw` only projects the field.
            let eligible_state: *const SchedulerState =
                unsafe { Thread::scheduler_state_raw(eligible_thread) };
            // SAFETY: `reference_thread` is valid and its lock is held at least shared.
            let ref_state = unsafe { &*Thread::scheduler_state_raw(reference_thread) };

            // SAFETY: `queue_lock_` is held and `eligible_thread` is in a run queue it guards, so
            // the queue-guarded fields read through `eligible_state` here and below are not
            // concurrently written. Neither is its `effective_profile.critical`: while the thread
            // is in a run queue, its effective profile is only recomputed with `queue_lock_` held
            // as well as the thread's lock.
            let eligible_is_critical = unsafe { (*eligible_state).effective_profile.critical };
            let reference_is_critical = ref_state.effective_profile.critical;

            if is_oversubscribed {
                if eligible_is_critical && !reference_is_critical {
                    selected_thread = eligible_thread;
                } else if !eligible_is_critical && reference_is_critical {
                    selected_thread = core::ptr::null_mut();
                } else if unsafe { (*eligible_state).finish_time } < ref_state.finish_time {
                    selected_thread = eligible_thread;
                }
            } else if unsafe { (*eligible_state).finish_time } < ref_state.finish_time {
                selected_thread = eligible_thread;
            }

            let contender = ktrace::intern_string!("contender");
            let active = ktrace::intern_string!("active");
            let critical_state = match (eligible_is_critical, reference_is_critical) {
                (true, true) => ktrace::intern_string!("both"),
                (true, false) => contender,
                (false, true) => active,
                (false, false) => ktrace::intern_string!("none"),
            };
            let selected_str = if !selected_thread.is_null() { contender } else { active };

            // SAFETY: Both threads are valid for the duration of this call, as above.
            local_ktrace_instant!(
                QUEUE,
                "find_earlier_deadline",
                "is_oversubscribed" => is_oversubscribed,
                "contender_name" => unsafe { thread_name(eligible_thread) }
                    .as_str()
                    .unwrap_or("<invalid utf-8>"),
                "contender_tid" => unsafe { Thread::tid_ptr(eligible_thread) },
                "contender_finish_delta_ns" => unsafe { (*eligible_state).finish_time } - eligible_time,
                "contender_start_delta_ns" => eligible_time - unsafe { (*eligible_state).start_time },
                "contender_remaining_slice_ns" => unsafe {
                    (*eligible_state).time_slice_ns - (*eligible_state).time_slice_used_ns
                },
                "contender_capacity_ns" => unsafe { (*eligible_state).time_slice_ns },
                "active_name" => unsafe { thread_name(reference_thread) }
                    .as_str()
                    .unwrap_or("<invalid utf-8>"),
                "active_tid" => unsafe { Thread::tid_ptr(reference_thread) },
                "active_finish_delta_ns" => ref_state.finish_time - eligible_time,
                "active_start_delta_ns" => eligible_time - ref_state.start_time,
                "active_remaining_slice_ns" => ref_state.remaining_time_slice_ns(),
                "active_capacity_ns" => ref_state.time_slice_ns,
                "critical_state" => critical_state,
                "selected" => selected_str,
            );
        }

        selected_thread
    }

    /// Returns the thread with the earliest finish time. Either or both threads
    /// may be null. If there is a tie between `primary` and `secondary`, `primary`
    /// is returned.
    ///
    /// # Safety
    /// Each non-null thread must be in one of this scheduler's run queues, and the
    /// caller must hold the scheduler's `queue_lock_`, which guards the
    /// queue-guarded fields of the queued threads' `SchedulerState`.
    unsafe fn earliest_deadline_thread(
        &self,
        primary: *mut Thread,
        secondary: *mut Thread,
    ) -> *mut Thread {
        if primary.is_null() {
            return secondary;
        }
        if secondary.is_null() {
            return primary;
        }
        // SAFETY: Both threads are valid and `queue_lock_` is held.
        unsafe {
            self.assert_in_scheduler(primary);
            self.assert_in_scheduler(secondary);
        }
        // SAFETY: Both threads are in this scheduler's run queues, so `finish_time` is guarded by
        // the held `queue_lock_`; it is read through the raw pointers without forming a reference
        // to either whole `SchedulerState`, whose thread-locked fields may be written concurrently.
        let (primary_finish_time, secondary_finish_time) = unsafe {
            (
                (*Thread::scheduler_state_raw(primary)).finish_time,
                (*Thread::scheduler_state_raw(secondary)).finish_time,
            )
        };
        if primary_finish_time <= secondary_finish_time { primary } else { secondary }
    }

    /// Returns the completion time clamped to the start of the earliest deadline
    /// thread that will become eligible in that time frame and also has an earlier
    /// finish time than the given reference thread, accounting for criticality.
    ///
    /// # Safety
    /// `reference_thread` must be valid, and the caller must hold the scheduler's
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock.
    pub(super) unsafe fn clamp_to_earlier_deadline(
        &self,
        completion_time: SchedTime,
        reference_thread: *const Thread,
    ) -> SchedTime {
        // SAFETY: Forwarded from the caller.
        let thread =
            unsafe { self.find_earlier_deadline_thread(completion_time, reference_thread) };
        if !thread.is_null() {
            // SAFETY: `thread` is a valid pointer to a thread in one of this scheduler's run
            // queues, and `queue_lock_` is held (satisfying `assert_in_scheduler` and guarding
            // `start_time`); `start_time` is read through the raw pointer without forming a
            // reference to the whole `SchedulerState`.
            let start_time = unsafe {
                self.assert_in_scheduler(thread);
                (*Thread::scheduler_state_raw(thread)).start_time
            };
            core::cmp::min(completion_time, start_time)
        } else {
            completion_time
        }
    }

    /// Removes the thread from this CPU's scheduler and updates the current CPU
    /// id. The thread must not be in the run queue.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `thread` points to a valid, initialized `Thread` structure.
    /// - Both the scheduler's `queue_lock_` and `thread`'s lock are held exclusively.
    pub(super) unsafe fn remove_thread_locked(&self, now: SchedTime, thread: *mut Thread) {
        // SAFETY: `thread` is valid and `queue_lock_` is held.
        unsafe { self.remove(now, thread, INVALID_CPU) };
        // SAFETY: `thread` is valid and its lock is held exclusively by the caller.
        unsafe {
            (*Thread::scheduler_state_raw(thread)).curr_cpu = INVALID_CPU;
        }
    }
}

// Traits implementations to adapt the WavlTree to Thread with node state in the
// scheduler_queue_state member and key in the scheduler_state member.
//
// Soundness note on locking and aliasing for `RunQueue` operations:
// All `RunQueue` insertions, removals, queries, and observer callbacks execute
// exclusively while holding the owning `Scheduler`'s `queue_lock_`. While a
// `Thread` is enqueued in a `RunQueue` (`QueueDisposition::Enqueued`), the
// scheduler's `queue_lock_` synchronizes access to:
//   - `Thread::scheduler_queue_state_.run_queue_node` (`Thread::scheduler_queue_state_raw`)
//   - `Thread::scheduler_state_.start_time`, `finish_time`, `subtree_invariants`,
//     and `effective_profile` (`Thread::scheduler_state_raw`)
// Any PI or affinity operation that mutates these fields on an enqueued thread
// must first acquire `queue_lock_` and remove the thread from the `RunQueue`
// before modifying them. Therefore, no concurrent mutation of these fields can
// occur while the `WavlTree` trait methods below read or write them.
//
// `queue_lock_` does not guard every field, though. Thread-locked fields such
// as `EffectiveProfile::dirty_flags` can be written under the thread's own lock
// while the thread is enqueued. A `&SchedulerState` or `&EffectiveProfile`
// would alias that write, so the hooks below read the fields they need through
// raw pointers instead of borrowing `scheduler_state` or `effective_profile`.
impl WavlTreeContainable<Thread> for Thread {
    type Rank = bool;
    fn get_node(&self) -> &WavlTreeNode<Thread, Self::Rank> {
        // SAFETY: `self` is a valid `Thread` in or being inserted into a `RunQueue`
        // under `queue_lock_`, which exclusively guards `run_queue_node`; only that field place
        // is projected from the raw `SchedulerQueueState` pointer.
        unsafe { &(*Thread::scheduler_queue_state_raw(self)).run_queue_node }
    }
}

impl WavlTreeKeyable<(SchedTime, usize)> for Thread {
    type Key<'a> = (SchedTime, usize);

    unsafe fn get_key(&self) -> (SchedTime, usize) {
        // SAFETY: Per `get_key`'s contract the caller holds the owning Scheduler's `queue_lock_`,
        // which guards `start_time` while `self` is in (or being inserted into) the RunQueue.
        // Project through the raw pointer so no `&SchedulerState` is formed while thread-locked
        // fields may be mutated concurrently under `self.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(self);
            ((*state).start_time, state.addr())
        }
    }
}

/// Observer traits that maintain the subtree invariant `min_finish_time` and
/// `min_weight` as nodes are added to and removed from the run queue.
pub struct SubtreeInvariantTraits;

impl WavlTreeAugmentedInvariantObserverTraits for SubtreeInvariantTraits {
    type Target = Thread;
    type Value = SubtreeInvariants;

    unsafe fn get_node_value(node: &Self::Target) -> Self::Value {
        // SAFETY: Per `get_node_value`'s contract the caller holds the owning Scheduler's
        // `queue_lock_`, which guards `finish_time` and keeps the `effective_profile` parameters
        // stable while `node` is in (or being inserted into) the RunQueue. Project through the
        // raw pointer so no `&SchedulerState` or `&EffectiveProfile` is formed while
        // thread-locked fields (such as the dirty flags) may be mutated concurrently under
        // `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            let min_weight = EffectiveProfile::weight_or_raw(
                &raw const (*state).effective_profile,
                SchedWeight::max(),
            );
            SubtreeInvariants { min_finish_time: (*state).finish_time, min_weight }
        }
    }

    unsafe fn get_subtree_value(node: &Self::Target) -> Self::Value {
        // SAFETY: Per `get_subtree_value`'s contract the caller holds the owning Scheduler's
        // `queue_lock_`, which guards `subtree_invariants` while `node` is in (or being inserted
        // into) the RunQueue. Project through the raw pointer so no `&SchedulerState` is formed
        // while thread-locked fields may be mutated concurrently under `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            (*state).subtree_invariants
        }
    }

    fn combine_values(a: Self::Value, b: Self::Value) -> Self::Value {
        SubtreeInvariants {
            min_finish_time: core::cmp::min(a.min_finish_time, b.min_finish_time),
            min_weight: core::cmp::min(a.min_weight, b.min_weight),
        }
    }

    unsafe fn set_subtree_value(node: &Self::Target, val: Self::Value) {
        // SAFETY: Per `set_subtree_value`'s contract the caller has exclusive access to the
        // RunQueue `node` is linked into (or being inserted into), i.e. holds the owning
        // Scheduler's `queue_lock_`, which is the sole guard of `subtree_invariants`. Write
        // through the raw pointer so no `&mut SchedulerState` is formed while thread-locked
        // fields may be mutated concurrently under `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            (*state).subtree_invariants = val;
        }
    }

    unsafe fn reset_subtree_value(_node: &Self::Target) {
        // No-op, matches C++
    }
}

pub type RunQueueObserver =
    WavlTreeAugmentedInvariantObserver<DefaultObjectTag, SubtreeInvariantTraits>;

/// Alias of the `WavlTree` type for the run queue.
pub type RunQueue =
    WavlTree<(SchedTime, usize), *mut Thread, DefaultObjectTag, TrackingSize, RunQueueObserver>;

/// Returns a pinned mutable reference to the run queue at `rq`, for mutating it.
///
/// Every `RunQueue` is the opaque storage of a C++ `Scheduler::RunQueue`, which is neither
/// copyable nor movable. It is initialized in place by `rust_kernel_run_queue_init` and stays at
/// that address until `rust_kernel_run_queue_destroy` drops it in place. Usually it is embedded in
/// the `RustSchedulerState` of a per-CPU `Scheduler`, but tests may also construct a standalone
/// `Scheduler::RunQueue` (e.g. on the stack).
///
/// # Safety
///
/// - `rq` must point to a valid `RunQueue` initialized by `rust_kernel_run_queue_init`, and `*rq`
///   must remain pinned at `rq` (neither moved nor overwritten) until it is dropped in place by
///   `rust_kernel_run_queue_destroy`.
/// - The caller must have exclusive access to `*rq`: no other reference to it may be live for
///   `'a`. For a run queue owned by a `Scheduler`, this means holding that scheduler's
///   `queue_lock_`.
#[inline]
pub(super) unsafe fn pin_run_queue<'a>(rq: *mut RunQueue) -> Pin<&'a mut RunQueue> {
    // SAFETY: The caller guarantees `rq` points to a valid `RunQueue` to which it has exclusive
    // access for `'a`, and that `*rq` stays pinned at `rq` until `rust_kernel_run_queue_destroy`
    // drops it in place.
    unsafe { Pin::new_unchecked(&mut *rq) }
}

#[inline]
fn accept_all(_: *mut Thread) -> bool {
    true
}

/// Performs an augmented binary search for the task with the earliest finish
/// time that also has a start time equal to or earlier than the given eligible
/// time. A predicate may be supplied to filter candidates based on additional
/// conditions.
///
/// The tree is ordered by start time and is augmented by maintaining an
/// additional invariant: each task node in the tree stores the minimum finish
/// time of its descendants, including itself, in addition to its own start and
/// finish time. The combination of these three values permits traversing the
/// tree along a perfect partition of minimum finish times with eligible start
/// times.
///
/// See `fbl/wavl_tree_best_node_observer.h` for an explanation of how the
/// augmented invariant is maintained.
///
/// Note: Any `*mut Thread` returned by this function may only be used as long as
/// the queue lock is held. Dropping the queue lock allows the thread to be
/// removed from the scheduler, and potentially exit, destroying the `Thread` and
/// invalidating the thread pointer in the process.
///
/// # Safety
/// The caller must hold the owning `Scheduler`'s `queue_lock_` (or have
/// exclusive access to a standalone `RunQueue` and the `queue_lock_`-guarded
/// fields (`start_time`, `finish_time`, and `subtree_invariants`) of its
/// enqueued threads, e.g. in unit tests), ensuring that `run_queue` is valid
/// and not concurrently mutated, and that all `Thread` nodes in `run_queue`
/// remain valid and unmutated in their `RunQueue` links and queue-locked
/// `SchedulerState` fields for the duration of this call.
pub unsafe fn find_earliest_eligible_thread(
    run_queue: &RunQueue,
    eligible_time: SchedTime,
    predicate: impl Fn(*mut Thread) -> bool,
) -> *mut Thread {
    // Early out if there is no eligible thread.
    let front_cursor = run_queue.front_cursor();
    if !front_cursor.is_valid() {
        return core::ptr::null_mut();
    }
    // SAFETY:
    // - `Thread::scheduler_state_raw`: `front_cursor` is valid (`is_valid()`), and per `# Safety`
    //   every `Thread` in `run_queue` is valid for the duration of this call, so
    //   `front_cursor.as_raw_ptr()` points to a live `Thread` and the returned
    //   `*mut SchedulerState` is non-null, aligned, and points to its initialized `SchedulerState`.
    // - `(*...).start_time`: `start_time` is synchronized per `# Safety`, and projecting via a
    //   raw pointer avoids forming `&SchedulerState` while thread-locked fields may be mutated
    //   concurrently under `Thread::lock`.
    let front_start_time =
        unsafe { (*Thread::scheduler_state_raw(front_cursor.as_raw_ptr())).start_time };
    if front_start_time > eligible_time {
        return core::ptr::null_mut();
    }

    let mut node = Some(run_queue.root_cursor()).filter(|c| c.is_valid());
    let mut subtree: Option<Cursor<'_, _, _, _, _, _>> = None;
    let mut path: Option<Cursor<'_, _, _, _, _, _>> = None;

    // Descend the tree, with `node` following the path from the root to a leaf,
    // such that the path partitions the tree into two parts: the nodes on the
    // left represent eligible tasks, while the nodes on the right represent tasks
    // that are not eligible. Eligible tasks are both in the left partition and
    // along the search path, tracked by `path`.
    while let Some(curr_node) = node {
        let thread_ptr = curr_node.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `curr_node` is a valid cursor in `run_queue`, so by
        //   `# Safety` `thread_ptr` points to a live `Thread` and `state` is non-null, aligned, and
        //   points to its initialized `SchedulerState`.
        // - `(*state).start_time` / `(*state).finish_time`: both fields are synchronized per
        //   `# Safety`, and projecting via raw pointers avoids forming `&SchedulerState`.
        let (node_start_time, node_finish_time) = unsafe {
            let state = Thread::scheduler_state_raw(thread_ptr);
            ((*state).start_time, (*state).finish_time)
        };

        if node_start_time <= eligible_time {
            let path_needs_update = match path {
                None => true,
                Some(p) => {
                    // SAFETY:
                    // - `Thread::scheduler_state_raw`: `p` is a valid cursor in `run_queue`, so by
                    //   `# Safety` `p.as_raw_ptr()` points to a live `Thread` and the returned
                    //   `*mut SchedulerState` is non-null, aligned, and points to its initialized
                    //   `SchedulerState`.
                    // - `(*...).finish_time`: `finish_time` is synchronized per `# Safety`, and
                    //   projecting via a raw pointer avoids forming `&SchedulerState`.
                    let p_finish_time =
                        unsafe { (*Thread::scheduler_state_raw(p.as_raw_ptr())).finish_time };
                    p_finish_time > node_finish_time
                }
            };
            if path_needs_update {
                path = Some(curr_node);
            }

            let left = Some(curr_node.left()).filter(|c| c.is_valid());
            if let Some(l) = left {
                let subtree_needs_update = match subtree {
                    None => true,
                    Some(s) => {
                        // SAFETY:
                        // - `Thread::scheduler_state_raw`: `s` is a valid cursor in `run_queue`, so
                        //   by `# Safety` `s.as_raw_ptr()` points to a live `Thread` and the
                        //   returned `*mut SchedulerState` is non-null, aligned, and points to its
                        //   initialized `SchedulerState`.
                        // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                        //   synchronized per `# Safety`, and projecting via a raw pointer avoids
                        //   forming `&SchedulerState`.
                        let s_min_finish = unsafe {
                            (*Thread::scheduler_state_raw(s.as_raw_ptr()))
                                .subtree_invariants
                                .min_finish_time
                        };
                        // SAFETY:
                        // - `Thread::scheduler_state_raw`: `l` is a valid cursor in `run_queue`, so
                        //   by `# Safety` `l.as_raw_ptr()` points to a live `Thread` and the
                        //   returned `*mut SchedulerState` is non-null, aligned, and points to its
                        //   initialized `SchedulerState`.
                        // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                        //   synchronized per `# Safety`, and projecting via a raw pointer avoids
                        //   forming `&SchedulerState`.
                        let l_min_finish = unsafe {
                            (*Thread::scheduler_state_raw(l.as_raw_ptr()))
                                .subtree_invariants
                                .min_finish_time
                        };
                        s_min_finish > l_min_finish
                    }
                };
                if subtree_needs_update {
                    subtree = Some(l);
                }
            }

            node = Some(curr_node.right()).filter(|c| c.is_valid());
        } else {
            node = Some(curr_node.left()).filter(|c| c.is_valid());
        }
    }

    let Some(s) = subtree else {
        return match path {
            Some(p) => {
                let ptr = p.as_raw_ptr();
                if predicate(ptr) { ptr } else { core::ptr::null_mut() }
            }
            None => core::ptr::null_mut(),
        };
    };

    // SAFETY:
    // - `Thread::scheduler_state_raw`: `s` is a valid cursor in `run_queue`, so by `# Safety`
    //   `s.as_raw_ptr()` points to a live `Thread` and the returned `*mut SchedulerState` is
    //   non-null, aligned, and points to its initialized `SchedulerState`.
    // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is synchronized per
    //   `# Safety`, and projecting via a raw pointer avoids forming `&SchedulerState`.
    let subtree_min_finish_time = unsafe {
        (*Thread::scheduler_state_raw(s.as_raw_ptr())).subtree_invariants.min_finish_time
    };

    if let Some(p) = path {
        let p_ptr = p.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `p` is a valid cursor in `run_queue`, so by `# Safety`
        //   `p_ptr` points to a live `Thread` and the returned `*mut SchedulerState` is non-null,
        //   aligned, and points to its initialized `SchedulerState`.
        // - `(*...).finish_time`: `finish_time` is synchronized per `# Safety`, and projecting via
        //   a raw pointer avoids forming `&SchedulerState`.
        let p_finish_time = unsafe { (*Thread::scheduler_state_raw(p_ptr)).finish_time };
        if subtree_min_finish_time >= p_finish_time && predicate(p_ptr) {
            return p_ptr;
        }
    }

    // Find the node with the earliest finish time among the descendants of the
    // subtree with the smallest minimum finish time.
    let mut node = Some(s);
    while let Some(curr_node) = node {
        let curr_ptr = curr_node.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `curr_node` is a valid cursor in `run_queue`, so by
        //   `# Safety` `curr_ptr` points to a live `Thread` and `state` is non-null, aligned, and
        //   points to its initialized `SchedulerState`.
        // - `(*state).finish_time` / `(*state).subtree_invariants.min_finish_time`: both fields are
        //   synchronized per `# Safety`, and projecting via raw pointers avoids forming
        //   `&SchedulerState`.
        let (curr_finish_time, curr_min_finish_time) = unsafe {
            let state = Thread::scheduler_state_raw(curr_ptr);
            ((*state).finish_time, (*state).subtree_invariants.min_finish_time)
        };

        if subtree_min_finish_time == curr_finish_time && predicate(curr_ptr) {
            return curr_ptr;
        }

        let left = Some(curr_node.left()).filter(|c| c.is_valid());
        let go_left = match left {
            None => false,
            Some(l) => {
                // SAFETY:
                // - `Thread::scheduler_state_raw`: `l` is a valid cursor in `run_queue`, so by
                //   `# Safety` `l.as_raw_ptr()` points to a live `Thread` and the returned
                //   `*mut SchedulerState` is non-null, aligned, and points to its initialized
                //   `SchedulerState`.
                // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                //   synchronized per `# Safety`, and projecting via a raw pointer avoids forming
                //   `&SchedulerState`.
                let l_min_finish_time = unsafe {
                    (*Thread::scheduler_state_raw(l.as_raw_ptr()))
                        .subtree_invariants
                        .min_finish_time
                };
                curr_min_finish_time == l_min_finish_time
            }
        };

        if go_left {
            node = left;
        } else {
            node = Some(curr_node.right()).filter(|c| c.is_valid());
        }
    }

    core::ptr::null_mut()
}

/// Initializes a run queue in-place.
///
/// # Safety
/// The caller must ensure that `rq` points to allocated, uninitialized memory
/// of size and alignment matching `RunQueue`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_kernel_run_queue_init(rq: *mut RunQueue) {
    use fbl::pin_init::PinInit;
    let init = RunQueue::new();
    // SAFETY: `rq` points to valid, uninitialized memory of correct size/alignment,
    // and `RunQueue::new()` is infallible (`Infallible` error type).
    unsafe {
        init.__pinned_init(rq).unwrap_or_else(|e| match e {});
    }
}

/// Destroys a run queue in-place.
///
/// # Safety
/// The caller must ensure that `rq` points to a valid, initialized `RunQueue`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_kernel_run_queue_destroy(rq: *mut RunQueue) {
    // SAFETY: `rq` points to valid initialized memory.
    unsafe {
        core::ptr::drop_in_place(rq);
    }
}
