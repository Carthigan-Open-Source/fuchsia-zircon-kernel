// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::profile::{EffectiveProfile, SchedDeadlineParams, SchedDiscipline};
use super::{
    QueueLockGuard, RawFileWriter, SchedDuration, SchedTime, Scheduler, scheduler_get, thread_name,
};
use crate::counters::define_kcounter;
use crate::kernel::relaxed_atomic::{RelaxedAtomicI64, RelaxedAtomicU64};
use crate::kernel::thread::{Thread, ThreadName};
use crate::kernel::types::{cpu_mask_t as CpuMask, cpu_num_t as CpuNum};

/// Converts a boot option in milliseconds to nanoseconds, saturating instead of wrapping.
pub(super) fn fair_starvation_ms_to_ns(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX).saturating_mul(1_000_000)
}

/// Returns the window over which fair threads are guaranteed their relief share, from
/// `kernel.lockup-detector.fair-starvation-relief-window-ms`. See `Scheduler::fair_relief_owed`.
fn fair_relief_window_ns() -> i64 {
    let window_ms = boot_options::BootOptions::get()
        .lockup_detector_fair_starvation_relief_window_ms
        .clamp(1, 1_000);
    fair_starvation_ms_to_ns(window_ms)
}

/// Returns `kernel.lockup-detector.fair-starvation-relief-percent`, clamped to its range.
fn fair_relief_percent() -> i64 {
    i64::from(
        boot_options::BootOptions::get()
            .lockup_detector_fair_starvation_relief_percent
            .clamp(1, 50),
    )
}

/// A continuing starvation episode is reported again after this many thresholds.
const FAIR_STARVATION_REPEAT_THRESHOLDS: i64 = 10;

/// A starvation episode that `FairStarvationCpuState::poll` found due for a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FairStarvationEpisode {
    /// How long fair threads have gone without running.
    pub(super) starved_ns: i64,
    /// The deadline thread that is known to have run for more than half of the episode, or 0
    /// if there is none.
    pub(super) culprit_tid: u64,
    /// Whether the report armed a relief cool-down.
    pub(super) relief_armed: bool,
}

/// Per-CPU state of the fair starvation check. Each entry is only accessed with its CPU's
/// `queue_lock_` held; the atomics are for interior mutability, not for sharing. Entries are
/// aligned so that CPUs do not share cache lines.
///
/// The logic lives in methods that take the time and the scheduler's observations as arguments,
/// so that it can be tested without a scheduler.
#[repr(align(64))]
pub(super) struct FairStarvationCpuState {
    /// When this CPU last began running deadline threads with fair threads queued, without
    /// running a fair thread since. 0 when fair threads are not being starved.
    pub(super) starved_since: RelaxedAtomicI64,
    /// The value of `starved_since` for the episode that was last reported.
    reported_since: RelaxedAtomicI64,
    /// When the last report was made.
    last_report: RelaxedAtomicI64,
    /// The leader of a weighted majority vote over the deadline threads that ran during the
    /// episode, its lead, and how long it has run since it took the lead. See `vote`.
    pub(super) culprit_tid: RelaxedAtomicU64,
    culprit_vote_ns: RelaxedAtomicI64,
    pub(super) culprit_run_ns: RelaxedAtomicI64,
    /// When the relief cool-down ends. 0 when relief is not armed.
    relief_until: RelaxedAtomicI64,
    /// The start of the current relief window and the time fair threads have run in it.
    relief_window_start: RelaxedAtomicI64,
    relief_window_fair_ns: RelaxedAtomicI64,
}

zr::static_assert!(core::mem::size_of::<FairStarvationCpuState>() == 128);

impl FairStarvationCpuState {
    pub(super) const fn new() -> Self {
        Self {
            starved_since: RelaxedAtomicI64::new(0),
            reported_since: RelaxedAtomicI64::new(0),
            last_report: RelaxedAtomicI64::new(0),
            culprit_tid: RelaxedAtomicU64::new(0),
            culprit_vote_ns: RelaxedAtomicI64::new(0),
            culprit_run_ns: RelaxedAtomicI64::new(0),
            relief_until: RelaxedAtomicI64::new(0),
            relief_window_start: RelaxedAtomicI64::new(0),
            relief_window_fair_ns: RelaxedAtomicI64::new(0),
        }
    }

    /// Updates the starvation clock after a thread was selected to run at `now`. `starving` is
    /// true when a deadline thread was selected while fair threads are queued. The clock starts
    /// when that first happens and stops when a fair thread is selected or none is waiting.
    pub(super) fn update_clock(&self, now: i64, starving: bool) {
        let since = self.starved_since.load();
        if !starving {
            // Most reschedules find nothing starving; do not dirty the cache line for them.
            if since != 0 {
                self.starved_since.store(0);
            }
        } else if since == 0 {
            self.start_clock(now);
        }
    }

    /// Starts a starvation episode at `now`.
    fn start_clock(&self, now: i64) {
        self.starved_since.store(now);
        self.culprit_tid.store(0);
        self.culprit_vote_ns.store(0);
        self.culprit_run_ns.store(0);
    }

    /// One step of a weighted majority vote (Boyer-Moore): returns the new leader, its lead, and
    /// how long it has run since it took the lead, after `tid` ran for `runtime`.
    ///
    /// A thread that ran for more than half of the total time ends up as the leader. If no
    /// thread did, the leader is an arbitrary one of them, so the leader alone does not show that
    /// there was a majority. The leader's time since it took the lead is a lower bound on its
    /// total: when that is more than half of the total time, the leader did have a majority.
    fn vote(leader: (u64, i64, i64), tid: u64, runtime: i64) -> (u64, i64, i64) {
        let (leader, lead_ns, run_ns) = leader;
        if leader == tid {
            (leader, lead_ns.saturating_add(runtime), run_ns.saturating_add(runtime))
        } else if runtime > lead_ns {
            (tid, runtime - lead_ns, runtime)
        } else {
            (leader, lead_ns - runtime, run_ns)
        }
    }

    /// Returns the stored state of the vote. See `vote`.
    fn vote_state(&self) -> (u64, i64, i64) {
        (self.culprit_tid.load(), self.culprit_vote_ns.load(), self.culprit_run_ns.load())
    }

    /// Moves the relief window forward on fixed boundaries until it contains `now`.
    fn advance_relief_window(&self, now: i64, window: i64) {
        let start = self.relief_window_start.load();
        let elapsed = now - start;
        if elapsed >= window {
            self.relief_window_start.store(start + elapsed / window * window);
            self.relief_window_fair_ns.store(0);
        }
    }

    /// Accounts the `runtime` that thread `tid` ran up to `now`: a fair thread's time counts
    /// against the relief window's quota, and a deadline thread's time is a vote for the culprit
    /// of the current episode.
    pub(super) fn account(&self, now: i64, tid: u64, is_deadline: bool, runtime: i64, window: i64) {
        if !is_deadline {
            if self.relief_until.load() != 0 {
                self.advance_relief_window(now, window);
                // Only the part of the run that falls in the current window counts against its
                // quota. The rest was counted against, or ran over, the previous window.
                let in_window = core::cmp::max(
                    core::cmp::min(runtime, now - self.relief_window_start.load()),
                    0,
                );
                self.relief_window_fair_ns
                    .store(self.relief_window_fair_ns.load().saturating_add(in_window));
            }
            return;
        }
        let since = self.starved_since.load();
        if since == 0 {
            return;
        }
        // Only the part of the run that falls in the episode counts.
        let runtime = core::cmp::max(core::cmp::min(runtime, now - since), 0);
        let (leader, lead_ns, run_ns) = Self::vote(self.vote_state(), tid, runtime);
        self.culprit_tid.store(leader);
        self.culprit_vote_ns.store(lead_ns);
        self.culprit_run_ns.store(run_ns);
    }

    /// Ends the relief cool-down if it is over at `now`. Returns true if it ended.
    ///
    /// Detection starts over when the cool-down ends: fair threads that were already waiting
    /// then are counted as starved from the end of the cool-down, so that the next report needs
    /// a full threshold without relief.
    pub(super) fn expire_relief(&self, now: i64) -> bool {
        let until = self.relief_until.load();
        if until != 0 && now >= until {
            self.relief_until.store(0);
            if self.starved_since.load() != 0 {
                self.start_clock(until);
            }
            true
        } else {
            false
        }
    }

    /// Returns how much more time fair threads are owed in the relief window that contains
    /// `now`: `percent` of `window`, less what they have had, and no more than what is left of
    /// the cool-down, so that relief does not hold deadline threads back after it ends. 0 when
    /// relief is not armed or the cool-down is over.
    pub(super) fn relief_owed(&self, now: i64, window: i64, percent: i64) -> i64 {
        let until = self.relief_until.load();
        if until == 0 || now >= until {
            return 0;
        }
        self.advance_relief_window(now, window);
        let owed = core::cmp::max(window / 100 * percent - self.relief_window_fair_ns.load(), 0);
        core::cmp::min(owed, until - now)
    }

    /// Returns when the relief window that contains `now` ends, or the end of the cool-down if
    /// that comes first. `i64::MAX` when relief is not armed.
    pub(super) fn relief_window_end(&self, now: i64, window: i64) -> i64 {
        let until = self.relief_until.load();
        if until == 0 {
            return i64::MAX;
        }
        self.advance_relief_window(now, window);
        core::cmp::min(self.relief_window_start.load().saturating_add(window), until)
    }

    /// Checks the starvation clock at `now`. Returns the episode if fair threads have gone
    /// without running for `threshold` and the episode has not been reported yet; a continuing
    /// episode is due again every `FAIR_STARVATION_REPEAT_THRESHOLDS` thresholds. A report arms
    /// a relief cool-down of `relief_ns`, if that is nonzero.
    ///
    /// Nothing is reported during a relief cool-down. Fair threads can still wait for longer
    /// than `threshold` within a relief window that is longer than that, and a report then
    /// would start the cool-down again, without end. The caller ends a cool-down that is over
    /// with `expire_relief` before it calls this.
    ///
    /// `fair_queued` is whether fair threads are queued now. `running` is the id of the running
    /// thread and how long it has run since it was last accounted, if it is a deadline thread.
    pub(super) fn poll(
        &self,
        now: i64,
        threshold: i64,
        relief_ns: i64,
        fair_queued: bool,
        running: Option<(u64, i64)>,
    ) -> Option<FairStarvationEpisode> {
        let since = self.starved_since.load();
        if since == 0 {
            return None;
        }
        if !fair_queued {
            // The clock is only updated when this CPU reschedules, and another CPU can take
            // every queued fair thread without that happening. Nothing is being starved.
            self.starved_since.store(0);
            return None;
        }
        if self.relief_until.load() != 0 {
            return None;
        }
        let due = if self.reported_since.load() == since {
            now - self.last_report.load()
                >= threshold.saturating_mul(FAIR_STARVATION_REPEAT_THRESHOLDS)
        } else {
            now - since >= threshold
        };
        if !due {
            return None;
        }
        self.reported_since.store(since);
        self.last_report.store(now);

        let relief_armed = relief_ns != 0;
        if relief_armed {
            self.relief_until.store(now.saturating_add(relief_ns));
            self.relief_window_start.store(now);
            self.relief_window_fair_ns.store(0);
        }

        // The running thread's time since it was last accounted is not in the vote yet. Count it
        // here, without storing it, so that a thread that has kept the CPU without a reschedule
        // is not passed over for one that ran briefly before it.
        let mut vote = self.vote_state();
        if let Some((tid, ran_ns)) = running {
            let ran_ns = core::cmp::max(core::cmp::min(ran_ns, now - since), 0);
            vote = Self::vote(vote, tid, ran_ns);
        }
        // Only name a thread that is known to have run for more than half of the episode. When
        // several deadline threads share the CPU, none of them is the cause on its own.
        let (leader, _, run_ns) = vote;
        let culprit_tid = if run_ns > (now - since) / 2 { leader } else { 0 };
        Some(FairStarvationEpisode { starved_ns: now - since, culprit_tid, relief_armed })
    }
}

static FAIR_STARVATION_STATE: [FairStarvationCpuState; crate::kernel::mp::SMP_MAX_CPUS] =
    [const { FairStarvationCpuState::new() }; crate::kernel::mp::SMP_MAX_CPUS];

// Counts the fair starvation episodes reported. See `Scheduler::poll_fair_starvation`.
define_kcounter!(COUNTER_FAIR_STARVATION_REPORTS, "scheduler.fair_starvation.reports", Sum);
// Counts the times a fair thread was selected ahead of deadline work during a relief cool-down.
define_kcounter!(
    COUNTER_FAIR_STARVATION_RELIEF_PICKS,
    "scheduler.fair_starvation.relief_picks",
    Sum
);

/// The values the reschedule path reads to decide whether the fair starvation check has anything
/// to do. They are read on every reschedule and written only at boot and when a relief cool-down
/// starts or ends, so they are kept together on a cache line of their own.
#[repr(align(64))]
struct FairStarvationGates {
    /// `kernel.lockup-detector.fair-starvation-threshold-ms` in nanoseconds; 0 when the check is
    /// disabled. Set once by `fair_starvation_init`.
    threshold_ns: RelaxedAtomicI64,
    /// The CPUs that have a relief cool-down armed. Each CPU reads only its own bit on the
    /// reschedule path. Bit n is set and cleared only by CPU n while it holds its own
    /// `queue_lock_`, so a relaxed read of it by CPU n always sees CPU n's last write; the
    /// atomic operations only keep the other CPUs' bits intact.
    relief_cpus: core::sync::atomic::AtomicU64,
}

static FAIR_STARVATION_GATES: FairStarvationGates = FairStarvationGates {
    threshold_ns: RelaxedAtomicI64::new(0),
    relief_cpus: core::sync::atomic::AtomicU64::new(0),
};

zr::static_assert!(crate::kernel::mp::SMP_MAX_CPUS <= u64::BITS as usize);

/// Returns the fair starvation threshold to use, in milliseconds, for the configured threshold
/// and heartbeat period: 0 (disabled) when either is 0, and at least the heartbeat period
/// otherwise. Reports are made from the heartbeat, so a shorter threshold has no effect.
pub(super) fn effective_fair_starvation_threshold_ms(
    threshold_ms: u64,
    heartbeat_period_ms: u64,
) -> u64 {
    if threshold_ms == 0 || heartbeat_period_ms == 0 {
        return 0;
    }
    core::cmp::max(threshold_ms, heartbeat_period_ms)
}

/// Enables the fair starvation check if the boot options ask for it. Called once by the lockup
/// detector, whose heartbeat makes the reports, before secondary CPUs start.
///
/// Returns the threshold in use, in milliseconds, if it had to be raised to the heartbeat
/// period, so that the caller can warn about the configuration.
pub fn fair_starvation_init() -> Option<u64> {
    let options = boot_options::BootOptions::get();
    let configured_ms = options.lockup_detector_fair_starvation_threshold_ms;
    let threshold_ms = effective_fair_starvation_threshold_ms(
        configured_ms,
        options.lockup_detector_heartbeat_period_ms,
    );
    FAIR_STARVATION_GATES.threshold_ns.store(fair_starvation_ms_to_ns(threshold_ms));
    (threshold_ms != 0 && threshold_ms != configured_ms).then_some(threshold_ms)
}

/// Returns the fair starvation threshold in nanoseconds; 0 when the check is disabled.
#[inline(always)]
fn fair_starvation_threshold_ns() -> i64 {
    FAIR_STARVATION_GATES.threshold_ns.load()
}

/// A fair starvation episode reported by `Scheduler::poll_fair_starvation`.
#[derive(Clone, Copy)]
pub struct FairStarvationReport {
    /// How long fair threads have gone without running.
    pub starved_ns: i64,
    /// The deadline thread that is known to have run for more than half of the episode, or 0
    /// if there is none.
    pub culprit_tid: u64,
    /// The thread running now.
    pub running_tid: u64,
    /// Whether the running thread is a user thread.
    pub running_is_user: bool,
    /// The number of fair threads queued.
    pub fair_queued: usize,
    /// The length of the relief cool-down that was armed; 0 if relief is disabled.
    pub relief_ns: i64,
}

impl Scheduler {
    /// Returns this CPU's fair starvation state.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    unsafe fn fair_starvation_state(&self) -> &'static FairStarvationCpuState {
        &FAIR_STARVATION_STATE[self.this_cpu() as usize]
    }

    /// Returns true if this CPU has a relief cool-down armed. See `FairStarvationGates`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    unsafe fn fair_relief_armed(&self) -> bool {
        let bit = 1u64 << self.this_cpu();
        FAIR_STARVATION_GATES.relief_cpus.load(core::sync::atomic::Ordering::Relaxed) & bit != 0
    }

    /// Returns how much more time fair threads are owed in the current relief window, or 0 when
    /// no relief cool-down is in effect.
    ///
    /// After a starvation report (see `poll_fair_starvation`), this CPU guarantees fair threads
    /// `kernel.lockup-detector.fair-starvation-relief-percent` of each
    /// `kernel.lockup-detector.fair-starvation-relief-window-ms` until the cool-down ends: while
    /// time is owed and a fair thread is runnable, fair threads are selected ahead of deadline
    /// threads, and a deadline thread is preempted at the end of each window (see
    /// `clamp_deadline_to_relief`). Deadline threads can miss deadlines meanwhile; the share is
    /// not part of deadline admission because it only exists after a report.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    pub(super) unsafe fn fair_relief_owed(&self, now: SchedTime) -> SchedDuration {
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { self.fair_relief_armed() } {
            return SchedDuration::from_raw(0);
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.fair_relief_owed_slow(now) }
    }

    /// The part of `fair_relief_owed` that runs while this CPU has a relief cool-down armed.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[cold]
    #[inline(never)]
    unsafe fn fair_relief_owed_slow(&self, now: SchedTime) -> SchedDuration {
        // SAFETY: `queue_lock_` is held by the caller.
        let state = unsafe { self.fair_starvation_state() };
        let now = now.raw_value();
        if state.expire_relief(now) {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe { self.clear_fair_relief_armed() };
            return SchedDuration::from_raw(0);
        }
        SchedDuration::from_raw(state.relief_owed(
            now,
            fair_relief_window_ns(),
            fair_relief_percent(),
        ))
    }

    /// Clears this CPU's bit in `FairStarvationGates::relief_cpus`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn clear_fair_relief_armed(&self) {
        let bit = 1u64 << self.this_cpu();
        FAIR_STARVATION_GATES.relief_cpus.fetch_and(!bit, core::sync::atomic::Ordering::Relaxed);
    }

    /// Returns true if relief requires a queued fair thread to be selected ahead of deadline work.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    pub(super) unsafe fn fair_relief_selects_fair(&self, now: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            self.fair_relief_owed(now).raw_value() > 0 && !(*self.fair_run_queue()).is_empty()
        }
    }

    /// Returns the preemption time for a fair thread whose time slice ends at `completion_time`:
    /// the start of the next eligible deadline thread, if that comes first. During a relief
    /// cool-down, deadline threads do not preempt until the time owed to fair threads has run.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    pub(super) unsafe fn clamp_fair_to_deadline(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        let owed = unsafe { self.fair_relief_owed(now) };
        if owed.raw_value() != 0 {
            core::hint::cold_path();
            // SAFETY: `queue_lock_` is held by the caller.
            let eligible_time =
                core::cmp::max(unsafe { self.get_next_eligible_time() }, now + owed);
            return core::cmp::min(completion_time, eligible_time);
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.clamp_to_deadline(completion_time) }
    }

    /// Returns the preemption time for a deadline thread whose preemption time is otherwise
    /// `completion_time`. During a relief cool-down it is no later than the end of the current
    /// relief window, where fair threads are owed their share again. Without this, a deadline
    /// thread with a long time slice would run through several windows and fair threads would
    /// get less than their share. The clamp does not depend on a fair thread being queued now,
    /// so that one that wakes during the window waits at most until the window ends.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    pub(super) unsafe fn clamp_deadline_to_relief(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { self.fair_relief_armed() } {
            return completion_time;
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.clamp_deadline_to_relief_slow(completion_time, now) }
    }

    /// The part of `clamp_deadline_to_relief` that runs while this CPU has relief armed.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[cold]
    #[inline(never)]
    unsafe fn clamp_deadline_to_relief_slow(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        let state = unsafe { self.fair_starvation_state() };
        let window_end = state.relief_window_end(now.raw_value(), fair_relief_window_ns());
        core::cmp::min(completion_time, SchedTime::from_raw(window_end))
    }

    /// Accounts the time `thread` ran up to `now` for the fair starvation check. This is called
    /// wherever a run segment of the thread ends: when this scheduler's CPU switches away from
    /// it, and when a profile change restarts its time slice while it runs, which another CPU
    /// can do.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_` and `thread` must be the thread running on this
    /// scheduler's CPU.
    #[inline(always)]
    pub(super) unsafe fn account_fair_starvation(
        &self,
        now: SchedTime,
        thread: *const Thread,
        is_idle: bool,
        is_deadline: bool,
        runtime: SchedDuration,
    ) {
        if fair_starvation_threshold_ns() == 0 || is_idle {
            return;
        }
        // SAFETY: Forwarded from the caller.
        unsafe { self.account_fair_starvation_slow(now, thread, is_deadline, runtime) }
    }

    /// The part of `account_fair_starvation` that runs when the check is enabled.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_` and `thread` must be the thread running on this
    /// scheduler's CPU.
    #[cold]
    #[inline(never)]
    unsafe fn account_fair_starvation_slow(
        &self,
        now: SchedTime,
        thread: *const Thread,
        is_deadline: bool,
        runtime: SchedDuration,
    ) {
        // SAFETY: `queue_lock_` is held by the caller, and `thread` is a valid `Thread`.
        let (state, tid) = unsafe { (self.fair_starvation_state(), Thread::tid_ptr(thread)) };
        state.account(
            now.raw_value(),
            tid,
            is_deadline,
            runtime.raw_value(),
            fair_relief_window_ns(),
        );
    }

    /// Updates the fair starvation clock after `next_thread` was selected to run: the clock runs
    /// while deadline threads are selected with fair threads queued, and stops when a fair thread
    /// is selected or none is waiting.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `next_thread` must be the thread selected to run
    /// on this CPU.
    #[inline(always)]
    pub(super) unsafe fn update_fair_starvation_clock(
        &self,
        now: SchedTime,
        next_thread: *mut Thread,
        next_is_idle: bool,
    ) {
        if fair_starvation_threshold_ns() == 0 {
            return;
        }
        // SAFETY: Forwarded from the caller.
        unsafe { self.update_fair_starvation_clock_slow(now, next_thread, next_is_idle) }
    }

    /// The part of `update_fair_starvation_clock` that runs when the check is enabled.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `next_thread` must be the thread selected to run
    /// on this CPU.
    #[cold]
    #[inline(never)]
    unsafe fn update_fair_starvation_clock_slow(
        &self,
        now: SchedTime,
        next_thread: *mut Thread,
        next_is_idle: bool,
    ) {
        // SAFETY: `queue_lock_` is held by the caller, which synchronizes the fair run queue.
        // `next_thread` is associated with this scheduler, so its effective profile is stable
        // while `queue_lock_` is held; the discipline is read through a raw pointer, without
        // creating a reference to the profile, as in `dump_thread`.
        let (state, starving) = unsafe {
            let next_state = Thread::scheduler_state_raw(next_thread);
            (
                self.fair_starvation_state(),
                !next_is_idle
                    && !(*self.fair_run_queue()).is_empty()
                    && EffectiveProfile::discipline_raw(&raw const (*next_state).effective_profile)
                        == SchedDiscipline::Deadline,
            )
        };
        state.update_clock(now.raw_value(), starving);
    }

    /// Checks the current CPU's fair starvation clock. Returns a report if fair threads have gone
    /// without running for `kernel.lockup-detector.fair-starvation-threshold-ms` behind deadline
    /// threads and the episode has not been reported yet; a continuing episode is reported again
    /// every `FAIR_STARVATION_REPEAT_THRESHOLDS` thresholds.
    ///
    /// Making a report arms the relief cool-down, if
    /// `kernel.lockup-detector.fair-starvation-relief-ms` is nonzero. Relief only ever follows a
    /// report, so that it does not hide the starvation it relieves.
    ///
    /// # Safety
    /// Interrupts must be disabled, the current CPU's `queue_lock_` must not be held, and the
    /// current CPU's `PerCpu` and its `Scheduler`, including `this_cpu`, must be initialized.
    pub unsafe fn poll_fair_starvation() -> Option<FairStarvationReport> {
        let threshold = fair_starvation_threshold_ns();
        if threshold == 0 {
            return None;
        }
        let cpu = crate::arch_rs::curr_cpu_num();
        // SAFETY: Interrupts are disabled, so `cpu` is stable, and its `PerCpu` and scheduler
        // are initialized, per the caller.
        let sched = unsafe { scheduler_get(cpu) };
        // SAFETY: `sched` is valid, interrupts are disabled, and `queue_lock_` is not held.
        let _guard = unsafe { QueueLockGuard::acquire(sched) };
        // SAFETY: `_guard` holds `queue_lock_`, which synchronizes the starvation state,
        // `active_thread`, the fair run queue (making `(*sched).fair_run_queue()` and
        // `(*(*sched).fair_run_queue()).len()` sound with no `&mut RunQueue` aliasing), and the
        // scheduler state of the active thread, whose fields are read through raw pointers as in
        // `dump_thread`.
        unsafe {
            let state = (*sched).fair_starvation_state();
            let now = crate::platform_rs::timer::current_mono_time().0;
            // A CPU that stops rescheduling during a cool-down, for example because it went
            // idle, does not notice the cool-down ending in `fair_relief_owed`. End it here.
            if state.expire_relief(now) {
                (*sched).clear_fair_relief_armed();
            }
            let active_thread = (*(*sched).state.get()).active_thread;
            if active_thread.is_null() {
                return None;
            }
            let running_tid = Thread::tid_ptr(active_thread);
            let active_state = Thread::scheduler_state_raw(active_thread);
            let running_is_deadline =
                EffectiveProfile::discipline_raw(&raw const (*active_state).effective_profile)
                    == SchedDiscipline::Deadline;
            let running = running_is_deadline
                .then(|| (running_tid, now - (*active_state).last_started_running.raw_value()));
            let fair_queued = (*(*sched).fair_run_queue()).len();
            let relief_ns = fair_starvation_ms_to_ns(
                boot_options::BootOptions::get().lockup_detector_fair_starvation_relief_ms,
            );
            let episode = state.poll(now, threshold, relief_ns, fair_queued != 0, running)?;
            COUNTER_FAIR_STARVATION_REPORTS.add(1);
            if episode.relief_armed {
                FAIR_STARVATION_GATES
                    .relief_cpus
                    .fetch_or(1u64 << cpu, core::sync::atomic::Ordering::Relaxed);
            }
            Some(FairStarvationReport {
                starved_ns: episode.starved_ns,
                culprit_tid: episode.culprit_tid,
                running_tid,
                running_is_user: Thread::pid_ptr(active_thread) != 0,
                fair_queued,
                relief_ns: if episode.relief_armed { relief_ns } else { 0 },
            })
        }
    }

    /// Prints the current CPU's running thread and up to `FAIR_STARVATION_MAX_DUMPED_THREADS`
    /// threads from the front of its fair run queue, with their ids and affinity masks, to
    /// stdout.
    ///
    /// The threads are copied with `queue_lock_` held and printed after it is released, so that
    /// a slow console does not keep other CPUs waiting for the lock. They are copied into a
    /// buffer from `FAIR_STARVATION_DUMP_POOL` and not onto the stack, which belongs to whatever
    /// thread the interrupt arrived on. If every buffer is in use, the threads are not printed.
    ///
    /// The number of queued threads is read here and in `poll_fair_starvation` under separate
    /// acquisitions of the lock, so the two can differ when another CPU takes or adds threads in
    /// between.
    ///
    /// # Safety
    /// Interrupts must be disabled, the current CPU's `queue_lock_` must not be held, and the
    /// current CPU's `PerCpu` and its `Scheduler`, including `this_cpu`, must be initialized.
    /// `stdout()` must be initialized, and nothing may change the `FILE` it points to during
    /// the call.
    #[cold]
    #[inline(never)]
    pub unsafe fn dump_fair_starvation() {
        use core::fmt::Write;
        // `stdout()` is initialized and not changed during the call, per the caller.
        let mut writer = RawFileWriter(libc::stdio::stdout());
        let Some(mut dump) = FAIR_STARVATION_DUMP_POOL.claim() else {
            COUNTER_FAIR_STARVATION_DUMPS_DROPPED.add(1);
            let _ = writeln!(writer, "  thread details dropped: no free buffer");
            return;
        };
        {
            let cpu = crate::arch_rs::curr_cpu_num();
            // SAFETY: Interrupts are disabled, so `cpu` is stable, and its `PerCpu` and scheduler
            // are initialized, per the caller.
            let sched = unsafe { scheduler_get(cpu) };
            // Nothing is printed while the lock is held, so this does not need the chain lock
            // transaction that `dump_to` establishes.
            // SAFETY: `sched` is valid, interrupts are disabled, and `queue_lock_` is not held.
            let _guard = unsafe { QueueLockGuard::acquire(sched) };
            // SAFETY: `_guard` holds `queue_lock_`, which synchronizes `active_thread`, the fair
            // run queue (allowing `&(*state).fair_run_queue` with no `&mut RunQueue` aliasing
            // during `front_cursor()` and `len()`), and the threads associated with this scheduler.
            // Each entry is filled in place.
            unsafe {
                let state = (*sched).state.get();
                let active_thread = (*state).active_thread;
                if !active_thread.is_null() {
                    (*sched).fill_fair_starvation_thread_info(&mut dump.running, active_thread);
                    dump.has_running = true;
                }
                let fair_queue = &(*state).fair_run_queue;
                let mut cursor = fair_queue.front_cursor();
                while dump.queued_len < FAIR_STARVATION_MAX_DUMPED_THREADS && cursor.is_valid() {
                    let index = dump.queued_len;
                    (*sched).fill_fair_starvation_thread_info(
                        &mut dump.queued[index],
                        cursor.as_raw_ptr(),
                    );
                    dump.queued_len += 1;
                    cursor.move_next();
                }
                dump.queued_total = fair_queue.len();
            }
        }
        let _ = dump.write_to(&mut writer);
    }

    /// Copies what `dump_fair_starvation` prints about `thread` to `info`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `thread` must be this scheduler's active thread
    /// or in one of its run queues.
    unsafe fn fill_fair_starvation_thread_info(
        &self,
        info: &mut FairStarvationThreadInfo,
        thread: *const Thread,
    ) {
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held, so its
        // scheduler state is stable. Fields are projected through raw pointers, as in
        // `dump_thread`.
        unsafe {
            self.assert_in_scheduler(thread);
            let state = Thread::scheduler_state_raw(thread);
            let ep = &raw const (*state).effective_profile;
            info.tid = Thread::tid_ptr(thread);
            info.pid = Thread::pid_ptr(thread);
            info.name = thread_name(thread);
            info.hard_affinity = (*state).hard_affinity;
            info.soft_affinity = (*state).soft_affinity;
            info.last_cpu = (*state).last_cpu;
            info.deadline = (EffectiveProfile::discipline_raw(ep) == SchedDiscipline::Deadline)
                .then(|| EffectiveProfile::deadline_raw(ep));
        }
    }
}

/// The number of queued fair threads that `Scheduler::dump_fair_starvation` prints at most.
const FAIR_STARVATION_MAX_DUMPED_THREADS: usize = 8;

/// The number of buffers in `FAIR_STARVATION_DUMP_POOL`: how many CPUs can print the threads of
/// a fair starvation report at the same time.
pub(super) const FAIR_STARVATION_DUMP_SLOTS: usize = 4;

// Counts the fair starvation reports whose thread details were not printed because every buffer
// was in use.
define_kcounter!(
    COUNTER_FAIR_STARVATION_DUMPS_DROPPED,
    "scheduler.fair_starvation.dumps_dropped",
    Sum
);

/// What `Scheduler::dump_fair_starvation` prints about one thread.
struct FairStarvationThreadInfo {
    tid: u64,
    pid: u64,
    name: ThreadName,
    hard_affinity: CpuMask,
    soft_affinity: CpuMask,
    last_cpu: CpuNum,
    /// The thread's deadline parameters, if it is a deadline thread.
    deadline: Option<SchedDeadlineParams>,
}

impl FairStarvationThreadInfo {
    /// Returns an entry that is all zeros, so that a static pool of them takes no space in the
    /// kernel image. Entries are filled before they are printed.
    const fn empty() -> Self {
        Self {
            tid: 0,
            pid: 0,
            name: ThreadName::EMPTY,
            hard_affinity: 0,
            soft_affinity: 0,
            last_cpu: 0,
            deadline: None,
        }
    }

    /// Writes one line describing the thread, which is `role` in the report.
    fn write_to(&self, writer: &mut impl core::fmt::Write, role: &str) -> core::fmt::Result {
        write!(
            writer,
            "  {} tid={} pid={} name={} hard_affinity={:#x} soft_affinity={:#x} last_cpu={}",
            role,
            self.tid,
            self.pid,
            self.name,
            self.hard_affinity,
            self.soft_affinity,
            self.last_cpu,
        )?;
        match self.deadline {
            Some(params) => writeln!(
                writer,
                " deadline=({} ns, {} ns)",
                params.capacity_ns.raw_value(),
                params.deadline_ns.raw_value(),
            ),
            None => writeln!(writer, " fair"),
        }
    }
}

/// The threads of one fair starvation report: the contents of a buffer in
/// `FAIR_STARVATION_DUMP_POOL`.
pub(super) struct FairStarvationDump {
    /// The running thread; valid when `has_running` is set.
    running: FairStarvationThreadInfo,
    has_running: bool,
    /// The first `queued_len` entries are threads from the front of the fair run queue.
    queued: [FairStarvationThreadInfo; FAIR_STARVATION_MAX_DUMPED_THREADS],
    queued_len: usize,
    /// The number of threads in the fair run queue.
    pub(super) queued_total: usize,
}

impl FairStarvationDump {
    const fn new() -> Self {
        Self {
            running: FairStarvationThreadInfo::empty(),
            has_running: false,
            queued: [const { FairStarvationThreadInfo::empty() };
                FAIR_STARVATION_MAX_DUMPED_THREADS],
            queued_len: 0,
            queued_total: 0,
        }
    }

    /// Empties the dump. The entries themselves are left as they are; the lengths say which are
    /// valid.
    fn clear(&mut self) {
        self.has_running = false;
        self.queued_len = 0;
        self.queued_total = 0;
    }

    /// Writes one line for each thread, and one for the queued threads that are left out.
    fn write_to(&self, writer: &mut impl core::fmt::Write) -> core::fmt::Result {
        if self.has_running {
            self.running.write_to(writer, "running")?;
        }
        for info in &self.queued[..self.queued_len] {
            info.write_to(writer, "queued ")?;
        }
        if self.queued_total > self.queued_len {
            writeln!(
                writer,
                "  ... and {} more fair threads",
                self.queued_total - self.queued_len
            )?;
        }
        Ok(())
    }
}

/// One buffer of a `FairStarvationDumpPool`. Slots are aligned so that CPUs that use different
/// slots do not share cache lines.
#[repr(align(64))]
struct FairStarvationDumpSlot {
    /// Whether the slot is claimed. Safety invariant: `dump` is only accessed through the
    /// `ClaimedFairStarvationDump` that set this, until that is dropped. A free slot is false,
    /// so that a static pool is zero-initialized and takes no space in the kernel image.
    claimed: core::sync::atomic::AtomicBool,
    dump: core::cell::UnsafeCell<FairStarvationDump>,
}

// SAFETY: `dump` is only accessed through a `ClaimedFairStarvationDump`, and at most one exists
// for a slot at a time: it is created by a compare-exchange of `claimed` that only one caller
// can win, and `claimed` is only cleared when that guard is dropped.
unsafe impl Sync for FairStarvationDumpSlot {}

/// A fixed pool of buffers for the threads of fair starvation reports. A CPU claims a buffer
/// from its heartbeat interrupt, so claiming never waits: when every buffer is in use, `claim`
/// returns `None`.
pub(super) struct FairStarvationDumpPool {
    slots: [FairStarvationDumpSlot; FAIR_STARVATION_DUMP_SLOTS],
}

impl FairStarvationDumpPool {
    pub(super) const fn new() -> Self {
        Self {
            slots: [const {
                FairStarvationDumpSlot {
                    claimed: core::sync::atomic::AtomicBool::new(false),
                    dump: core::cell::UnsafeCell::new(FairStarvationDump::new()),
                }
            }; FAIR_STARVATION_DUMP_SLOTS],
        }
    }

    /// Claims a free slot and empties its dump. Returns `None` if no slot is free.
    pub(super) fn claim(&self) -> Option<ClaimedFairStarvationDump<'_>> {
        use core::sync::atomic::Ordering;
        for slot in &self.slots {
            if slot
                .claimed
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                let mut claimed = ClaimedFairStarvationDump { slot };
                claimed.clear();
                return Some(claimed);
            }
        }
        None
    }
}

/// Exclusive access to the dump of a claimed slot. The slot is freed when this is dropped.
pub(super) struct ClaimedFairStarvationDump<'a> {
    slot: &'a FairStarvationDumpSlot,
}

impl core::ops::Deref for ClaimedFairStarvationDump<'_> {
    type Target = FairStarvationDump;
    fn deref(&self) -> &FairStarvationDump {
        // SAFETY: This guard has exclusive access to the slot's dump; see the `Sync` impl.
        unsafe { &*self.slot.dump.get() }
    }
}

impl core::ops::DerefMut for ClaimedFairStarvationDump<'_> {
    fn deref_mut(&mut self) -> &mut FairStarvationDump {
        // SAFETY: This guard has exclusive access to the slot's dump; see the `Sync` impl.
        unsafe { &mut *self.slot.dump.get() }
    }
}

impl Drop for ClaimedFairStarvationDump<'_> {
    fn drop(&mut self) {
        self.slot.claimed.store(false, core::sync::atomic::Ordering::Release);
    }
}

static FAIR_STARVATION_DUMP_POOL: FairStarvationDumpPool = FairStarvationDumpPool::new();
