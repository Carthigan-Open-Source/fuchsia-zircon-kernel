// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::{
    K_THREAD_UTILIZATION_MAX, SchedCompactDuration, SchedDuration, SchedTime, SchedUtilization,
    SchedWeight,
};
use crate::kernel::scheduler_state::{
    HIGHEST_PRIORITY, LOWEST_PRIORITY, ThreadStateKind as ThreadState,
};
use crate::kernel::thread::Thread;
use crate::kernel::types::{CPU_MASK_ALL, INVALID_CPU, cpu_mask_t as CpuMask, cpu_num_t as CpuNum};
use fbl::WavlTreeNode;
use ffl::Fixed;

/// Table of fixed-point constants converting from kernel priority to fair
/// scheduler weight. Scales the integer value to a fixed-point weight in the
/// interval (0.0, 1.0].
const K_PRIORITY_TO_WEIGHT_TABLE: [SchedWeight; 32] = [
    SchedWeight::from_raw(53),
    SchedWeight::from_raw(58),
    SchedWeight::from_raw(64),
    SchedWeight::from_raw(71),
    SchedWeight::from_raw(78),
    SchedWeight::from_raw(85),
    SchedWeight::from_raw(94),
    SchedWeight::from_raw(103),
    SchedWeight::from_raw(114),
    SchedWeight::from_raw(125),
    SchedWeight::from_raw(138),
    SchedWeight::from_raw(152),
    SchedWeight::from_raw(167),
    SchedWeight::from_raw(184),
    SchedWeight::from_raw(202),
    SchedWeight::from_raw(222),
    SchedWeight::from_raw(245),
    SchedWeight::from_raw(269),
    SchedWeight::from_raw(296),
    SchedWeight::from_raw(326),
    SchedWeight::from_raw(358),
    SchedWeight::from_raw(394),
    SchedWeight::from_raw(434),
    SchedWeight::from_raw(477),
    SchedWeight::from_raw(525),
    SchedWeight::from_raw(578),
    SchedWeight::from_raw(635),
    SchedWeight::from_raw(699),
    SchedWeight::from_raw(769),
    SchedWeight::from_raw(846),
    SchedWeight::from_raw(930),
    SchedWeight::from_raw(1024),
];

/// Represents the key deadline scheduler parameters using fixed-point types.
/// This is a fixed-point version of the ABI type `zx_sched_deadline_params_t` that
/// makes expressions in the scheduler logic less verbose.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedDeadlineParams {
    pub capacity_ns: SchedDuration,
    pub deadline_ns: SchedDuration,
    pub utilization: SchedUtilization,
}

impl SchedDeadlineParams {
    /// Constructs a new [`SchedDeadlineParams`] from `capacity_ns` and `deadline_ns`.
    ///
    /// # Panics
    ///
    /// Panics if `deadline_ns` is zero, and asserts in debug builds that
    /// `0 < capacity_ns <= deadline_ns`.
    #[inline]
    pub fn new(capacity_ns: SchedDuration, deadline_ns: SchedDuration) -> Self {
        debug_assert!(SchedDuration::from_raw(0) < capacity_ns);
        debug_assert!(capacity_ns <= deadline_ns);
        Self {
            capacity_ns,
            deadline_ns,
            utilization: SchedUtilization::from(capacity_ns / deadline_ns),
        }
    }

    /// Creates a `SchedDeadlineParams` with an explicit precomputed `utilization`.
    #[inline]
    pub fn with_utilization(
        capacity_ns: SchedDuration,
        deadline_ns: SchedDuration,
        utilization: SchedUtilization,
    ) -> Self {
        debug_assert!(SchedDuration::from_raw(0) < capacity_ns);
        debug_assert!(capacity_ns <= deadline_ns);
        // Because different code paths either use capacity and deadline to derive
        // utilization or utilization and deadline to derive capacity, there can be
        // small differences, due to rounding, between the resulting utilization
        // values, even when the capacity and deadline values are the same here.
        // Checking consistency requires verifying that at least one relationship is
        // valid.
        debug_assert!(
            utilization == SchedUtilization::from(capacity_ns / deadline_ns)
                || capacity_ns == SchedDuration::from(utilization * deadline_ns),
            "{} = {}/{} ; {} = {}*{}",
            SchedUtilization::from(capacity_ns / deadline_ns).raw_value(),
            capacity_ns.raw_value(),
            deadline_ns.raw_value(),
            SchedDuration::from(utilization * deadline_ns).raw_value(),
            utilization.raw_value(),
            deadline_ns.raw_value(),
        );
        Self { capacity_ns, deadline_ns, utilization }
    }
}

impl Default for SchedDeadlineParams {
    #[inline]
    fn default() -> Self {
        Self {
            capacity_ns: SchedDuration::from_raw(0),
            deadline_ns: SchedDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
        }
    }
}

/// Specifies the type of scheduling algorithm applied to a thread.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedDiscipline {
    Fair = 0,
    Deadline = 1,
}

mod base_profile {
    use super::{SchedDeadlineParams, SchedDiscipline, SchedWeight, SchedulerState};

    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FairProfile {
        pub weight: SchedWeight,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union BaseProfileUnion {
        pub fair: FairProfile,
        pub deadline: SchedDeadlineParams,
    }

    /// Specifies the base scheduling profile of a thread.
    ///
    /// # Safety Invariant
    ///
    /// - When `self.discipline == SchedDiscipline::Fair`, the active variant of `self.u` is `fair`.
    /// - When `self.discipline == SchedDiscipline::Deadline`, the active variant of `self.u` is
    ///   `deadline`.
    #[repr(C)]
    pub struct BaseProfile {
        discipline: SchedDiscipline,
        pub inheritable: bool,
        pub critical: bool,
        u: BaseProfileUnion,
    }

    // We need to implement Clone and Copy for BaseProfile manually because of the union.
    impl Clone for BaseProfile {
        fn clone(&self) -> Self {
            *self
        }
    }
    impl Copy for BaseProfile {}

    impl BaseProfile {
        pub const fn new_fair(priority: i32) -> Self {
            Self::new_fair_with_weight(SchedulerState::convert_priority_to_weight(priority), true)
        }

        pub const fn new_fair_with_weight(weight: SchedWeight, inheritable: bool) -> Self {
            Self {
                discipline: SchedDiscipline::Fair,
                inheritable,
                critical: false,
                u: BaseProfileUnion { fair: FairProfile { weight } },
            }
        }

        pub const fn new_deadline(deadline: SchedDeadlineParams, critical: bool) -> Self {
            Self {
                discipline: SchedDiscipline::Deadline,
                inheritable: true,
                critical,
                u: BaseProfileUnion { deadline },
            }
        }

        #[inline]
        pub const fn discipline(&self) -> SchedDiscipline {
            self.discipline
        }

        #[inline]
        pub fn is_deadline(&self) -> bool {
            self.discipline == SchedDiscipline::Deadline
        }

        #[inline]
        pub fn is_fair(&self) -> bool {
            self.discipline == SchedDiscipline::Fair
        }

        #[inline]
        pub fn fair_weight(&self) -> SchedWeight {
            assert!(self.is_fair());
            // SAFETY: `self.is_fair()` is asserted above, so `u.fair` is the active variant.
            unsafe { self.u.fair.weight }
        }

        #[inline]
        pub fn deadline(&self) -> SchedDeadlineParams {
            assert!(self.is_deadline());
            // SAFETY: `self.is_deadline()` is asserted above, so `u.deadline` is the active
            // variant.
            unsafe { self.u.deadline }
        }
    }
}

pub use base_profile::BaseProfile;

/// Values stored in the `SchedulerState` of `Thread` instances which track the
/// aggregate profile values inherited from upstream contributors.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InheritedProfileValues {
    /// Inherited from fair threads.
    pub total_weight: SchedWeight,
    /// Inherited from deadline threads.
    pub uncapped_utilization: SchedUtilization,
    pub min_deadline: SchedDuration,
    pub critical_count: i32,
}

impl InheritedProfileValues {
    /// Returns `true` if these values carry either some fair weight, some deadline utilization,
    /// or both.
    #[inline]
    pub fn is_consequential(&self) -> bool {
        self.total_weight != SchedWeight::from_raw(0)
            || self.uncapped_utilization != SchedUtilization::from_raw(0)
    }

    /// Returns `true` if these values satisfy their mutual consistency invariants.
    #[inline(always)]
    pub fn is_consistent(&self) -> bool {
        let zero_util = SchedUtilization::from_raw(0);
        let max_deadline = SchedDuration::from_raw(i64::MAX);
        self.total_weight >= SchedWeight::from_raw(0)
            && self.uncapped_utilization >= zero_util
            && self.min_deadline > SchedDuration::from_raw(0)
            && (self.uncapped_utilization == zero_util || self.min_deadline < max_deadline)
            && (self.uncapped_utilization > zero_util || self.min_deadline == max_deadline)
            && self.critical_count >= 0
            && (self.uncapped_utilization > zero_util || self.critical_count == 0)
    }

    #[inline(always)]
    pub fn assert_consistency(&self) {
        debug_assert!(self.is_consistent(), "inconsistent InheritedProfileValues");
    }
}

impl Default for InheritedProfileValues {
    #[inline]
    fn default() -> Self {
        Self {
            total_weight: SchedWeight::from_raw(0),
            uncapped_utilization: SchedUtilization::from_raw(0),
            min_deadline: SchedDuration::from_raw(i64::MAX),
            critical_count: 0,
        }
    }
}

/// Identifies which per-CPU run queue a runnable thread belongs to based on its effective profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunQueueKind {
    Fair,
    Deadline,
    CriticalDeadline,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveProfile {
    /// Internal weight values greater than or equal to zero indicate a fair
    /// profile with that weight. The internal deadline parameter values are
    /// zeroed and reading them is not allowed.
    ///
    /// Negative weight values indicate a deadline profile; see
    /// `K_MAX_DEADLINE_WEIGHT`.
    pub weight: SchedWeight,
    pub capacity_ns: SchedCompactDuration,
    pub deadline_ns: SchedCompactDuration,
    pub utilization: SchedUtilization,
    pub critical: bool,
}

impl EffectiveProfile {
    #[inline]
    pub fn discipline(&self) -> SchedDiscipline {
        if self.weight.raw_value() >= 0 { SchedDiscipline::Fair } else { SchedDiscipline::Deadline }
    }

    #[inline]
    pub fn is_fair(&self) -> bool {
        self.discipline() == SchedDiscipline::Fair
    }

    #[inline]
    pub fn is_deadline(&self) -> bool {
        !self.is_fair()
    }

    #[inline]
    pub fn weight_or(&self, alternative: SchedWeight) -> SchedWeight {
        if self.is_fair() { self.weight } else { alternative }
    }

    #[inline]
    pub fn deadline(&self) -> SchedDeadlineParams {
        debug_assert!(self.is_deadline());
        let cap_fixed = Fixed::<i64, 0>::from_fixed(self.capacity_ns.into_fixed());
        let dead_fixed = Fixed::<i64, 0>::from_fixed(self.deadline_ns.into_fixed());
        SchedDeadlineParams {
            capacity_ns: SchedDuration::from(cap_fixed),
            deadline_ns: SchedDuration::from(dead_fixed),
            utilization: self.utilization,
        }
    }

    /// Returns the run queue class that corresponds to this effective profile.
    #[inline]
    pub(super) fn run_queue_kind(&self) -> RunQueueKind {
        if self.is_fair() {
            RunQueueKind::Fair
        } else if self.critical {
            RunQueueKind::CriticalDeadline
        } else {
            RunQueueKind::Deadline
        }
    }
}

/// Profile input update applied atomically to a thread's [`ThreadProfile`].
#[derive(Clone, Copy)]
pub(crate) enum ProfileUpdate<'a> {
    Base(&'a BaseProfile),
    Inherited(&'a InheritedProfileValues),
}

mod thread_profile {
    use super::{
        BaseProfile, EffectiveProfile, InheritedProfileValues, ProfileUpdate, SchedWeight,
    };

    /// Cohesive profile state of a [`Thread`](crate::kernel::thread::Thread); all fields are
    /// private so `effective_profile` is always updated atomically with `base_profile` and
    /// `inherited_profile_values`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ThreadProfile {
        base_profile: BaseProfile,
        inherited_profile_values: InheritedProfileValues,
        effective_profile: EffectiveProfile,
    }

    impl Default for ThreadProfile {
        #[inline]
        fn default() -> Self {
            Self::new(BaseProfile::new_fair_with_weight(SchedWeight::from_raw(0), true))
        }
    }

    impl ThreadProfile {
        #[inline]
        pub fn new(base_profile: BaseProfile) -> Self {
            let inherited_profile_values = InheritedProfileValues::default();
            let effective_profile =
                EffectiveProfile::compute(&base_profile, &inherited_profile_values);
            Self { base_profile, inherited_profile_values, effective_profile }
        }

        #[inline]
        pub fn base_profile(&self) -> &BaseProfile {
            &self.base_profile
        }

        #[inline]
        pub fn inherited_profile_values(&self) -> &InheritedProfileValues {
            &self.inherited_profile_values
        }

        #[inline]
        pub fn effective_profile(&self) -> &EffectiveProfile {
            &self.effective_profile
        }

        /// Projects a raw pointer to `effective_profile` without forming `&ThreadProfile`
        /// (for lock-free panic dumps).
        ///
        /// # Safety
        ///
        /// `this` must point within a live `ThreadProfile` allocation.
        #[inline]
        pub unsafe fn effective_profile_ptr(this: *const Self) -> *const EffectiveProfile {
            // SAFETY: Caller guarantees `this` points within a live `ThreadProfile`.
            unsafe { &raw const (*this).effective_profile }
        }

        #[inline]
        pub(super) fn apply(&mut self, update: ProfileUpdate<'_>) {
            match update {
                ProfileUpdate::Base(bp) => {
                    self.base_profile = *bp;
                }
                ProfileUpdate::Inherited(ipv) => {
                    ipv.assert_consistency();
                    // Write the fields individually so LLVM does not carry `#[repr(C)]` tail
                    // padding across registers/spills on hot PI paths; exhaustive
                    // destructuring ensures new `InheritedProfileValues` fields are caught.
                    let &InheritedProfileValues {
                        total_weight,
                        uncapped_utilization,
                        min_deadline,
                        critical_count,
                    } = ipv;
                    self.inherited_profile_values.total_weight = total_weight;
                    self.inherited_profile_values.uncapped_utilization = uncapped_utilization;
                    self.inherited_profile_values.min_deadline = min_deadline;
                    self.inherited_profile_values.critical_count = critical_count;
                }
            }
            self.effective_profile.recompute(&self.base_profile, &self.inherited_profile_values);
        }
    }
}

pub use thread_profile::ThreadProfile;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtreeInvariants {
    /// Minimum finish time of all the descendants of this node in the run queue.
    /// Used to perform a partition search in O(log n) time, to find the thread
    /// with the earliest finish time that also has an eligible start time.
    pub min_finish_time: SchedTime,

    /// Minimum weight of all the descendants of this node in the run queue. Used
    /// to determine when period expansion is required to ensure that time slices
    /// are not too small.
    pub min_weight: SchedWeight,
}

/// Per-thread state used by the unified version of `Scheduler`.
///
/// Locking: the queue-related fields (`start_time`, `finish_time`,
/// `time_slice_ns`, `time_slice_used_ns`, `activation_count`, the run queue
/// node, and `subtree_invariants`) are guarded by the owning scheduler's
/// `queue_lock_`, while thread-owned fields outside `profile` (`state`,
/// affinities, demand migration) are written under the thread's lock alone.
///
/// `profile` (`base_profile`, `inherited_profile_values`, `effective_profile`)
/// is written only while holding the thread's lock together with `queue_lock_`
/// (when associated with a scheduler) or the blocking wait queue's lock (when
/// blocked), or the thread's lock alone when detached. Holding any one of those
/// locks excludes all writers of `profile`, so [`SchedulerState::profile_ref`]
/// may borrow `&ThreadProfile` without forming `&SchedulerState`. A whole-struct
/// `&SchedulerState` still requires both locks when `Ready` or `Running`.
#[pin_init::pin_data]
#[repr(C)]
pub struct SchedulerState {
    /// The start time of the thread's current bandwidth request. This is the
    /// virtual start time for fair tasks and the period start for deadline tasks.
    pub start_time: SchedTime,

    /// The finish time of the thread's current bandwidth request. This is the
    /// virtual finish time for fair tasks and the absolute deadline for deadline
    /// tasks.
    pub finish_time: SchedTime,

    /// Counts how many times this thread has been activated since it was created.
    pub activation_count: u64,

    /// Subtree invariants for the augmented binary search tree implemented by the
    /// run queue WAVLTrees. The WAVLTree observer hooks maintain these per-node
    /// values that describe properties of the node's subtree when the node is in
    /// the tree.
    pub subtree_invariants: SubtreeInvariants,

    /// The scheduling state of the thread.
    pub state: ThreadState,

    /// Set when the thread was removed from its CPU for demand-driven migration (see
    /// `Scheduler::should_migrate_for_demand`) and has not yet been placed. While set, CPU
    /// selection treats the thread as demanding more than its last CPU can supply at its maximum
    /// processing rate. Cleared on insertion into a run queue. Guarded by the thread's lock.
    pub demand_migration_pending: bool,

    /// The CPU `Scheduler::should_migrate_for_demand` found room on when it set
    /// `demand_migration_pending`. CPU selection starts its search there so that, if it is still
    /// feasible, the thread lands on it rather than on whichever CPU the generic search from the
    /// last CPU reaches first. Valid only while `demand_migration_pending` is set. Guarded by the
    /// thread's lock.
    pub demand_migration_target: u8,

    /// CPU on which this thread's variable demand is currently reserved (see
    /// `Scheduler::remove` and `kernel.scheduler.variable-demand-reservation`), or
    /// `NO_RESERVATION_CPU` if none was made the last time it blocked. Only a reservation that
    /// was actually added is recorded, so CPU selection does not infer one for a thread that
    /// left its CPU ready (migration, steal). Valid together with `variable_reservation_until`.
    /// Guarded by the thread's lock together with the owning scheduler's `queue_lock_`.
    pub variable_reservation_cpu: u8,

    /// CPU holding this thread's deadline bandwidth reservation (see `Scheduler::remove` and
    /// `BandwidthReservationCache`), or `NO_RESERVATION_CPU` if none was added the last time
    /// it blocked, together with the cache slot it occupies. CPU selection checks the slot's
    /// exported tid to learn whether the reservation is still present, rather than inferring
    /// it from the finish time: the cache is cleared when its CPU idles and entries are
    /// evicted under pressure. Guarded by the thread's lock together with the owning
    /// scheduler's `queue_lock_`. Cleared whenever the thread is inserted or removed without
    /// adding a reservation, so a thread that changed discipline while blocked carries no
    /// stale record.
    pub deadline_reservation_cpu: u8,
    /// Slot of `deadline_reservation_cpu`'s `bandwidth_reservation_cache` holding the
    /// reservation; meaningful only when `deadline_reservation_cpu != NO_RESERVATION_CPU`.
    pub deadline_reservation_slot: u8,

    profile: ThreadProfile,

    /// The current timeslice allocated to the thread.
    pub time_slice_ns: SchedDuration,

    /// The runtime used in the current period.
    pub time_slice_used_ns: SchedDuration,

    /// The total time in `ThreadState::Running` state. If the thread is currently in
    /// `ThreadState::Running` state, this excludes the time accrued since it last left the
    /// scheduler.
    pub runtime_ns: SchedDuration,

    /// Tracks the exponential moving average of the runtime of the thread.
    pub expected_runtime_ns: SchedDuration,

    /// Tracks runtime accumulated until voluntarily blocking or exhausting the
    /// allocated time slice. Used to exclude involuntary preemption when updating
    /// the expected runtime estimate to improve accuracy.
    pub banked_runtime_ns: SchedDuration,

    /// Tracks the accumulated energy consumption of the thread, as estimated by
    /// the processor energy model. This counter can accumulate ~580 watt years
    /// (e.g. 1W continuously for ~580 years, 10W continuously for ~58 years, ...)
    /// before overflowing.
    pub estimated_energy_consumption_nj: u64,

    /// The time the thread last ran. The exact point in time this value represents
    /// depends on the thread state:
    ///   * `ThreadState::Running`: The time of the last reschedule that selected the thread.
    ///   * `ThreadState::Ready`: The time the thread entered the run queue.
    ///   * Otherwise: The time the thread last ran.
    pub last_started_running: SchedTime,

    /// The current sched_latency flow id for this thread.
    pub flow_id: u64,

    /// The current CPU the thread is `Ready` or `Running` on, `INVALID_CPU` otherwise.
    pub curr_cpu: CpuNum,

    /// The last CPU the thread ran on. `INVALID_CPU` before it first runs.
    pub last_cpu: CpuNum,

    /// The set of CPUs the thread is permitted to run on. The thread is never
    /// assigned to CPUs outside of this set.
    pub hard_affinity: CpuMask,

    /// The set of CPUs the thread should run on if possible. The thread may be
    /// assigned to CPUs outside of this set if necessary.
    pub soft_affinity: CpuMask,

    /// Earliest time at which the thread is next evaluated for demand-driven migration (see
    /// `Scheduler::should_migrate_for_demand`). Guarded by the thread's lock together with the
    /// owning scheduler's `queue_lock_`.
    pub demand_migration_next_eval_time: SchedTime,

    /// Time until which the reservation recorded by `variable_reservation_cpu` lasts. The
    /// reservation cache may still drop it earlier under pressure, in which case readers
    /// over-count that CPU by this thread's demand for the remainder of the period, which is
    /// the conservative direction.
    pub variable_reservation_until: SchedTime,

    /// Utilization recorded in the reservation at `deadline_reservation_cpu/slot` when the
    /// thread blocked. The thread's effective utilization can change while it is blocked
    /// (bandwidth inheritance, a profile change), but the reservation, and what `insert` will
    /// withdraw, is this amount; CPU selection takes this amount, not the current utilization,
    /// out of the last CPU's competing load. Meaningful only when `deadline_reservation_cpu !=
    /// NO_RESERVATION_CPU`. Guarded like `deadline_reservation_cpu`.
    pub deadline_reservation_utilization: SchedUtilization,

    /// Preserves `!Unpin` so `SchedulerState` stays pinned in place inside `Thread`.
    #[pin]
    _pin: core::marker::PhantomData<core::marker::PhantomPinned>,
}

/// Marker for `SchedulerState::variable_reservation_cpu` and
/// `SchedulerState::deadline_reservation_cpu` when no reservation is recorded.
pub const NO_RESERVATION_CPU: u8 = u8::MAX;

impl SchedulerState {
    /// Returns an in-place initializer for a default `SchedulerState`.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            activation_count: 0,
            subtree_invariants: SubtreeInvariants {
                min_finish_time: SchedTime::from_raw(0),
                min_weight: SchedWeight::from_raw(0),
            },
            state: ThreadState::Initial,
            demand_migration_pending: false,
            demand_migration_target: 0,
            variable_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_slot: 0,
            profile: ThreadProfile::default(),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
            runtime_ns: SchedDuration::from_raw(0),
            expected_runtime_ns: SchedDuration::from_raw(0),
            banked_runtime_ns: SchedDuration::from_raw(0),
            estimated_energy_consumption_nj: 0,
            last_started_running: SchedTime::from_raw(0),
            flow_id: 0,
            curr_cpu: INVALID_CPU,
            last_cpu: INVALID_CPU,
            hard_affinity: CPU_MASK_ALL,
            soft_affinity: CPU_MASK_ALL,
            demand_migration_next_eval_time: SchedTime::from_raw(0),
            variable_reservation_until: SchedTime::from_raw(0),
            deadline_reservation_utilization: SchedUtilization::from_raw(0),
            _pin: core::marker::PhantomData,
        })
    }
}

/// Internal weight values greater than or equal to zero indicate a fair
/// profile. The internal values of the deadline parameters are invalid and may
/// not be accessed.
pub const K_MIN_FAIR_WEIGHT: SchedWeight = SchedWeight::from_raw(0);

/// Sentinel negative weight value indicating a deadline profile. The internal
/// values of the deadline parameters are valid. Directly reading the weight is
/// not allowed.
pub const K_MAX_DEADLINE_WEIGHT: SchedWeight = SchedWeight::from_raw(-1);

impl Default for EffectiveProfile {
    #[inline]
    fn default() -> Self {
        Self {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
        }
    }
}

impl EffectiveProfile {
    pub fn new(base_profile: &BaseProfile) -> Self {
        Self::compute(base_profile, &InheritedProfileValues::default())
    }

    pub fn set_deadline(&mut self, deadline_params: SchedDeadlineParams, is_critical: bool) {
        debug_assert!(deadline_params.capacity_ns.raw_value() <= i32::MAX as i64);
        debug_assert!(deadline_params.deadline_ns.raw_value() <= i32::MAX as i64);
        self.weight = K_MAX_DEADLINE_WEIGHT;
        let cap_i32 = Fixed::<i32, 0>::from_fixed(deadline_params.capacity_ns.into_fixed());
        let dead_i32 = Fixed::<i32, 0>::from_fixed(deadline_params.deadline_ns.into_fixed());
        self.capacity_ns = SchedCompactDuration::from(cap_i32);
        self.deadline_ns = SchedCompactDuration::from(dead_i32);
        self.utilization = deadline_params.utilization;
        self.critical = is_critical;
    }

    pub fn set_fair(&mut self, weight: SchedWeight) {
        debug_assert!(weight.raw_value() >= 0);
        self.weight = weight;
        self.capacity_ns = SchedCompactDuration::from_raw(0);
        self.deadline_ns = SchedCompactDuration::from_raw(0);
        self.utilization = SchedUtilization::from_raw(0);
        self.critical = false;
    }

    /// Returns a signed 32-bit diagnostic value representing the effective profile state: either
    /// the non-negative fair weight, or the negative packed deadline parameters computed on demand.
    ///
    /// The packed deadline parameter format renders in decimal as `-CCCCDDDD`, where `CCCC` is the
    /// capacity and `DDDD` is the relative deadline (period), with a precision of 10us. This is
    /// useful for visualization in Perfetto, which only supports 32-bit signed priority values.
    #[inline]
    pub fn get_weight_or_packed_deadline_params(&self) -> i32 {
        if self.weight >= K_MIN_FAIR_WEIGHT {
            return self.weight.raw_value() as i32;
        }
        let clamped_scaled_capacity = (self.capacity_ns.raw_value() / 10_000).clamp(1, 9_999);
        let clamped_scaled_deadline = (self.deadline_ns.raw_value() / 10_000).clamp(1, 9_999);
        -((clamped_scaled_capacity * 10_000) + clamped_scaled_deadline)
    }

    /// Recomputes this effective profile in place from `bp` and `ipv`.
    pub fn recompute(&mut self, bp: &BaseProfile, ipv: &InheritedProfileValues) {
        ipv.assert_consistency();

        let mut ep = Self::default();
        if bp.is_deadline() {
            let bp_deadline = bp.deadline();
            let total_util = ipv.uncapped_utilization + bp_deadline.utilization;
            let new_util = core::cmp::min(total_util, K_THREAD_UTILIZATION_MAX);
            let new_deadline = core::cmp::min(ipv.min_deadline, bp_deadline.deadline_ns);
            let new_capacity = SchedDuration::from(new_util * new_deadline);

            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: new_capacity,
                    deadline_ns: new_deadline,
                    utilization: new_util,
                },
                bp.critical || ipv.critical_count > 0,
            );
        } else if ipv.uncapped_utilization > SchedUtilization::from_raw(0) {
            let new_util = core::cmp::min(ipv.uncapped_utilization, K_THREAD_UTILIZATION_MAX);
            let capacity = SchedDuration::from(new_util * ipv.min_deadline);
            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: capacity,
                    deadline_ns: ipv.min_deadline,
                    utilization: new_util,
                },
                ipv.critical_count > 0,
            );
        } else {
            // Our thread is fair. We simply end up inheriting the total weight of the
            // threads blocked behind us.
            ep.set_fair(bp.fair_weight() + ipv.total_weight);
        }

        *self = ep;
    }

    /// Computes the effective profile from `bp` and `ipv`.
    #[inline]
    pub fn compute(bp: &BaseProfile, ipv: &InheritedProfileValues) -> Self {
        let mut ep = Self::default();
        ep.recompute(bp, ipv);
        ep
    }
}

impl SchedulerState {
    /// Converts from kernel priority value in the interval [0, 31] to weight in
    /// the interval (0.0, 1.0]. See the definition of `SchedWeight` for an
    /// explanation of the weight distribution.
    pub const fn convert_priority_to_weight(priority: i32) -> SchedWeight {
        debug_assert!(priority >= LOWEST_PRIORITY && priority <= HIGHEST_PRIORITY);
        K_PRIORITY_TO_WEIGHT_TABLE[priority as usize]
    }

    pub fn new(base_profile: BaseProfile) -> Self {
        Self {
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            activation_count: 0,
            subtree_invariants: SubtreeInvariants {
                min_finish_time: SchedTime::from_raw(0),
                min_weight: SchedWeight::from_raw(0),
            },
            state: ThreadState::Initial,
            demand_migration_pending: false,
            demand_migration_target: 0,
            variable_reservation_cpu: NO_RESERVATION_CPU,
            profile: ThreadProfile::new(base_profile),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
            runtime_ns: SchedDuration::from_raw(0),
            expected_runtime_ns: SchedDuration::from_raw(0),
            banked_runtime_ns: SchedDuration::from_raw(0),
            estimated_energy_consumption_nj: 0,
            last_started_running: SchedTime::from_raw(0),
            flow_id: 0,
            curr_cpu: INVALID_CPU,
            last_cpu: INVALID_CPU,
            hard_affinity: CPU_MASK_ALL,
            soft_affinity: CPU_MASK_ALL,
            demand_migration_next_eval_time: SchedTime::from_raw(0),
            variable_reservation_until: SchedTime::from_raw(0),
            deadline_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_slot: 0,
            deadline_reservation_utilization: SchedUtilization::from_raw(0),
            _pin: core::marker::PhantomData,
        }
    }

    #[inline]
    pub fn profile(&self) -> &ThreadProfile {
        &self.profile
    }

    #[inline]
    pub fn base_profile(&self) -> &BaseProfile {
        self.profile.base_profile()
    }

    #[inline]
    pub fn inherited_profile_values(&self) -> &InheritedProfileValues {
        self.profile.inherited_profile_values()
    }

    #[inline]
    pub fn effective_profile(&self) -> &EffectiveProfile {
        self.profile.effective_profile()
    }

    /// Projects a raw pointer to `profile` without forming `&SchedulerState` (for panic dumps).
    ///
    /// # Safety
    ///
    /// `this` must point within a live `SchedulerState` allocation.
    #[inline]
    pub unsafe fn profile_ptr(this: *const Self) -> *const ThreadProfile {
        // SAFETY: Caller guarantees `this` points within a live `SchedulerState`.
        unsafe { &raw const (*this).profile }
    }

    /// Borrows `this`'s [`ThreadProfile`] without forming `&SchedulerState`.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid, initialized `SchedulerState` live for `'a`, and no concurrent
    /// writer of `profile` may run for `'a` (holds under the thread's lock, the owning scheduler's
    /// `queue_lock_`, or the blocking wait queue's lock).
    #[inline]
    pub unsafe fn profile_ref<'a>(this: *const Self) -> &'a ThreadProfile {
        // SAFETY: `Self::profile_ptr` projects only `profile` and caller excludes writers.
        unsafe { &*Self::profile_ptr(this) }
    }

    /// Atomically applies `update` to `thread`'s [`ThreadProfile`] in place.
    ///
    /// # Safety
    ///
    /// - `thread` must point to a valid [`Thread`] whose lock is held exclusively, together with
    ///   the owning scheduler's `queue_lock_` (if `curr_cpu != INVALID_CPU`) or the blocking wait
    ///   queue's lock (if blocked).
    /// - `thread` must not be linked into any `RunQueue` or `WaitQueueCollection`.
    /// - No live Rust reference may alias `thread`'s `ThreadProfile` or `SchedulerState` (and no
    ///   `&mut` may alias `SchedulerQueueState` or `wait_queue_state`).
    #[inline]
    pub(crate) unsafe fn apply_thread_profile_update(
        thread: *mut Thread,
        update: ProfileUpdate<'_>,
    ) {
        debug_assert!(
            // SAFETY: `thread` is valid with no `&mut` aliasing `SchedulerQueueState`; projecting
            // `run_queue_node` avoids forming `&SchedulerQueueState`.
            unsafe {
                let node = &raw const (*Thread::scheduler_queue_state_raw(thread)).run_queue_node;
                !(*node).in_container()
            },
            "Cannot mutate ThreadProfile while thread is in a RunQueue"
        );
        debug_assert!(
            // SAFETY: Caller holds the required locks and guarantees no `&mut` aliases
            // `wait_queue_state`.
            unsafe { !Thread::is_in_wait_queue_collection_raw(thread) },
            "Cannot mutate ThreadProfile while thread is in a WaitQueueCollection"
        );
        // SAFETY: Caller holds the required locks and guarantees `thread` is unlinked with no
        // aliasing references. Projecting `&raw mut (*state_ptr).profile` avoids forming
        // `&mut SchedulerState`.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(thread);
            let profile_ptr = &raw mut (*state_ptr).profile;
            (*profile_ptr).apply(update);
        }
    }

    #[cfg(ktest)]
    #[inline]
    pub fn set_base_profile_for_test(
        &mut self,
        base_profile: BaseProfile,
    ) -> (EffectiveProfile, EffectiveProfile) {
        let old_ep = *self.profile.effective_profile();
        self.profile.apply(ProfileUpdate::Base(&base_profile));
        (old_ep, *self.profile.effective_profile())
    }

    #[cfg(ktest)]
    #[inline]
    pub fn set_inherited_profile_values_for_test(
        &mut self,
        ipv: InheritedProfileValues,
    ) -> (EffectiveProfile, EffectiveProfile) {
        let old_ep = *self.profile.effective_profile();
        self.profile.apply(ProfileUpdate::Inherited(&ipv));
        (old_ep, *self.profile.effective_profile())
    }

    pub fn remaining_time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns - self.time_slice_used_ns
    }
    pub fn effective_period(&self) -> SchedDuration {
        self.finish_time - self.start_time
    }

    /// Returns the effective mask of CPUs a thread may run on, based on the
    /// thread's affinity masks and CPUs currently active on the system.
    pub fn get_effective_cpu_mask(&self, active_mask: CpuMask) -> CpuMask {
        // SAFETY: `self` is a valid reference, so the affinity fields are stable.
        unsafe { Self::get_effective_cpu_mask_raw(self, active_mask) }
    }

    /// Returns the effective CPU mask of the state at `this` without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is
    /// held and other fields may be concurrently written by a CPU holding the
    /// thread's lock.
    ///
    /// # Safety
    /// `this` must point to a valid `SchedulerState` whose `hard_affinity` and
    /// `soft_affinity` are stable for the duration of the call.
    pub unsafe fn get_effective_cpu_mask_raw(this: *const Self, active_mask: CpuMask) -> CpuMask {
        // SAFETY: Reading the affinity fields through the raw pointer per the
        // caller's contract does not create a reference to the whole state.
        let (hard_affinity, soft_affinity) =
            unsafe { ((*this).hard_affinity, (*this).soft_affinity) };

        // The thread may run on any active CPU allowed by both its hard and
        // soft CPU affinity.
        let available_mask = hard_affinity & soft_affinity & active_mask;

        // Return the mask honoring soft affinity if it is viable, otherwise ignore
        // soft affinity and honor only hard affinity.
        if available_mask != 0 { available_mask } else { hard_affinity & active_mask }
    }

    /// Applies a pending fair variable-to-monotonic timeline update to the state
    /// at `state_ptr` without forming a whole-struct `&mut SchedulerState`,
    /// unless `state_ptr` has since transitioned to a deadline effective profile
    /// (for example, via priority inheritance or a base-profile update while
    /// `queue_lock_` was dropped).
    ///
    /// # Safety
    ///
    /// The caller must ensure that, for the duration of the call:
    ///
    /// - `state_ptr` points to a valid, initialized `SchedulerState` whose
    ///   `profile` has no concurrent writers and whose `start_time` and
    ///   `finish_time` fields are exclusively writable.
    /// - No live Rust reference (`&` or `&mut`) aliases `state_ptr` or its
    ///   `profile`, `start_time`, or `finish_time` fields.
    #[inline]
    pub(super) unsafe fn apply_pending_fair_timeline_update(
        state_ptr: *mut Self,
        mono_start_time_ns: SchedTime,
        mono_finish_time_ns: SchedTime,
    ) {
        // SAFETY: `state_ptr` points to a valid, initialized `SchedulerState`
        // with no concurrent writers of `profile`, `start_time` and
        // `finish_time` exclusively writable, and no aliasing references per
        // the caller's contract. `Self::profile_ref` borrows only `profile`
        // and the timeline fields are written via raw pointer projection,
        // avoiding a whole-struct `&mut SchedulerState` on a live `Thread`.
        unsafe {
            if Self::profile_ref(state_ptr).effective_profile().is_fair() {
                (*state_ptr).start_time = mono_start_time_ns;
                (*state_ptr).finish_time = mono_finish_time_ns;
            } else {
                core::hint::cold_path();
            }
        }
    }

    /// Returns the candidate target CPU mask for `find_target_cpu` and
    /// `set_cpu_affinity`.
    ///
    /// Prefers active CPUs in `active_mask`. If no active CPU satisfies hard
    /// affinity and the thread is hard-pinned to a single CPU
    /// (`hard_affinity.is_power_of_two()`), falls back to initialized CPUs in
    /// `0..processor_count` so per-CPU pinned threads can be queued on their
    /// inactive CPU until it returns online.
    pub(super) fn get_target_cpu_mask(
        &self,
        active_mask: CpuMask,
        processor_count: usize,
    ) -> CpuMask {
        let available_mask = self.get_effective_cpu_mask(active_mask);
        if available_mask != 0 {
            return available_mask;
        }
        core::hint::cold_path();
        if !self.hard_affinity.is_power_of_two() {
            return 0;
        }
        let valid_mask: CpuMask = if processor_count >= CpuMask::BITS as usize {
            CPU_MASK_ALL
        } else {
            (1 << processor_count) - 1
        };
        self.hard_affinity & valid_mask
    }
}

/// The disposition is a concise representation of the valid combinations of
/// states of the members of `SchedulerQueueState`. It is used in conjunction with the
/// thread state to determine which operations are valid on a thread and its
/// associated scheduler, if any.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDisposition {
    /// Corresponds to `active=false`, `in_queue=false`, `stolen_by=INVALID_CPU`.
    Unassociated = 0,
    /// Corresponds to `active=true`, `in_queue=false`, `stolen_by=INVALID_CPU`.
    Associated = 1,
    /// Corresponds to `active=true`, `in_queue=true`, `stolen_by=INVALID_CPU`.
    Enqueued = 2,
    /// Corresponds to `active=false`, `in_queue=false`, `stolen_by=<CPU num>`.
    Stolen = 3,
}

/// The types of affinity the scheduler understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum AffinityType {
    Hard = 0,
    Soft = 1,
}

/// `SchedulerQueueState` tracks the association with a scheduler and run queue. To
/// accommodate the different ways a thread can be accessed (i.e. starting from a
/// thread vs. starting from a run queue), specific locking rules apply to this
/// member of `Thread` (i.e. `Thread::scheduler_queue_state`).
///
/// There are two locks that apply to interactions with the queue state:
///
///  1. `Thread::lock` (or the thread's lock): Protects most of a thread's data
///     members, including the scheduling state (i.e. `SchedulerState`).
///     `SchedulerState::curr_cpu` indicates which CPU and scheduler
///     the thread is currently associated with.
///
///  2. `Scheduler::queue_lock` (or the queue lock): Protects a scheduler's data
///     members, including the run queue and associated bookkeeping. This lock
///     also protects the thread's scheduler queue state member while the thread
///     is associated with a particular scheduler.
///
/// When both a thread's lock and a scheduler's queue lock must be held at
/// the same time, commonly needed during rescheduling and PI operations,
/// the defined lock order is to acquire the thread's lock before the queue
/// lock. Fortunately, most operations start from a thread and proceed to
/// interact with a scheduler (e.g. blocking, unblocking, PI operations),
/// naturally conforming to the required lock order. However, several
/// operations start from a scheduler (e.g. finding the next thread to run,
/// stealing a thread from another CPU), and require some lock juggling to
/// complete their operations.
///
/// Operations that start from a scheduler typically dequeue a thread from a
/// run queue while holding the queue lock protecting that run queue.
/// Locking the thread to complete the operation involves releasing the
/// currently held queue lock, acquiring the thread's lock, and then
/// acquiring either the same queue lock or a different queue lock.
///
/// For example, selecting the next thread to run during a reschedule
/// involves the following lock juggling sequence:
/// 1. With the local queue lock held, dequeue the next thread to run.
/// 2. Release the queue lock.
/// 3. Acquire the next thread's lock.
/// 4. Re-acquire the local queue lock and continue the reschedule.
///
/// Stealing a thread from another CPU involves a similar lock juggling
/// sequence:
/// 1. With the source queue lock held, dequeue the thread to steal and
///    (mostly) disassociate it with the source scheduler.
/// 2. Release the source queue lock.
/// 3. Acquire the stolen thread's lock.
/// 4. Acquire the local queue lock, associate the thread with the local
///    scheduler, and continue the reschedule.
///
/// In both cases, since the thread is no longer in a queue after step 1,
/// it cannot be selected or stolen by another CPU after the queue lock is
/// released. However, because the thread is not yet locked between steps 2 and
/// 3, an operation starting at the thread and holding the thread's lock could
/// interleave with the locking sequence. If such an interleaved operation
/// involves updating the thread's run queue position and/or the associated
/// scheduler's bookkeeping, care must be taken to avoid double-dequeuing the
/// thread, updating the wrong scheduler's bookkeeping, or rescheduling the
/// wrong CPU.
///
/// `QueueDisposition` is an enumeration of the valid combinations
/// of a thread's scheduler queue states that may be used in conjunction with the
/// thread state (i.e. `SchedulerState::state`) to determine how the thread and the
/// associated scheduler can be updated.
///
/// The following state combinations may be observed by operations that start at
/// a thread and hold both the thread's lock and the queue lock:
///
/// 1. `state=Running`, `disposition=Associated`:
///
///    Observable when a thread is running. Because the currently running
///    thread's lock is held over a reschedule, there are no observable
///    transitional states to deal with in PI and affinity change operations.
///
///    Holding the thread lock delays rescheduling and transitioning from `Running`
///    to any other state. The thread's scheduling state and scheduler
///    bookkeeping may be updated by a PI operation or affinity change. The CPU
///    performing the update is obligated to reschedule the CPU the thread is
///    running on when the update is complete.
///
/// 2. `state=Ready`, `disposition=Enqueued`:
///
///    Observable when a thread is waiting in the run queue and is not in the
///    process of rescheduling.
///
///    Holding the queue lock delays the thread from transitioning to `Running`,
///    being stolen, or migrated by another CPU. The thread's scheduling state,
///    scheduler bookkeeping, and scheduler queue state may be updated by a PI
///    operation or affinity change. The CPU performing the update is obligated
///    to reschedule the CPU the thread is associated with if the change might
///    affect the currently running thread.
///
/// 3. `state=Ready`, `disposition=Associated`:
///
///    Observable when a thread is rescheduling and transitioning from `Ready` to
///    `Running` and the lock juggling of the rescheduling CPU races with an
///    update.
///
///    During the reschedule, when the next thread has been dequeued it is
///    expected to be the next thread to run on the CPU. To complete the
///    transition, the scheduler releases the queue lock (allowing this
///    observation from another CPU), acquires the thread lock, and re-acquires
///    the queue lock.
///
///    Holding the thread lock on another CPU delays the completion of the
///    transition, allowing the effective profile, dynamic parameters, and
///    scheduler bookkeeping or affinity to be updated.
///
///    Note: An update of the thread's effective profile and dynamic parameters
///    can invalidate the thread as the correct/best choice to run. The CPU
///    performing the update is obligated to reschedule the CPU the thread is
///    running on, either unconditionally (current behavior) or conditionally if
///    another thread should run instead (future optimization).
///
///    Likewise, a change to the thread's affinity mask may invalidate the CPU
///    the thread is about to run on as a viable option. The CPU performing the
///    update is obligated to reschedule the CPU to cause it to migrate the
///    thread to a viable target.
///
/// 4. `state=Ready`, `disposition=Stolen`:
///
///    Observable when a thread is being stolen and the lock juggling of
///    the stealing CPU races with an update from another CPU.
///
///    When the thread is being stolen, it is dequeued and removed from the
///    previous scheduler's bookkeeping. To complete the steal, the source
///    queue lock is released (allowing this observation from another CPU),
///    the thread lock is acquired, and the destination queue lock is
///    acquired. Since the stolen thread will become the currently running
///    thread on the stealing CPU, rescheduling is unnecessary and can be
///    omitted in a future optimization.
///
///    Holding the thread lock on another CPU delays the steal, allowing the
///    effective profile and dynamic parameters or affinity mask to be updated.
///    In this state, the thread is not associated with any scheduler
///    bookkeeping, but the current CPU of the thread is stale. However, holding the
///    queue lock of the stale CPU allows the CPU performing the update to make a
///    coherent observation of the `stolen_by` member, which can be used to
///    determine if an affinity mask change has invalidated the stealing CPU as a
///    viable option. The updating CPU is obligated to reschedule the stealing
///    CPU if it became an invalid option due to the update.
///
/// 5. `state=Initial,Blocked*,Sleeping,Suspended,Death`,
///    `disposition=Unassociated`:
///
///    Observable only by the CPU performing a reschedule that transitions the
///    current thread from `Running` to one of the non-runnable states. Since a
///    reschedule of the current thread occurs with the thread lock held, and
///    transitioning to a non-runnable state clears the current CPU for the
///    thread, no other CPU can observe this state while holding the thread's
///    lock and a queue lock.
#[pin_init::pin_data]
#[repr(C)]
pub struct SchedulerQueueState {
    /// The WAVLTree node for enqueuing the thread in a run queue.
    #[pin]
    pub run_queue_node: WavlTreeNode<Thread>,

    /// The id of the CPU currently in the process of stealing the thread, or
    /// `INVALID_CPU` if the thread is not being stolen.
    pub stolen_by: CpuNum,

    /// Flag indicating whether this thread is associated with a specific CPU's
    /// scheduler and bookkeeping.
    pub active: bool,

    /// Preserves `!Unpin` because `run_queue_node` holds intrusive links to the owning `Thread`.
    #[pin]
    _pin: core::marker::PhantomData<core::marker::PhantomPinned>,
}

impl SchedulerQueueState {
    /// Returns an in-place initializer for a default `SchedulerQueueState`.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            run_queue_node: WavlTreeNode::new(),
            stolen_by: INVALID_CPU,
            active: false,
            _pin: core::marker::PhantomData,
        })
    }

    /// Sets the thread state to active (i.e. associated with a specific CPU's
    /// scheduler and bookkeeping).
    ///
    /// Returns true if the thread was not previously active.
    pub fn on_insert(&mut self) -> bool {
        let was_active = self.active;
        self.active = true;
        self.stolen_by = INVALID_CPU;
        !was_active
    }

    /// Sets the thread state to inactive (i.e. not associated with a CPU's
    /// scheduler or bookkeeping). If the thread is being stolen from another CPU's
    /// run queue, `stolen_by` must be the CPU id of the stealing CPU, otherwise it
    /// must be `INVALID_CPU`.
    ///
    /// Returns true if the task was previously active.
    pub fn on_remove(&mut self, stolen_by: CpuNum) -> bool {
        let was_active = self.active;
        self.active = false;
        self.stolen_by = stolen_by;
        was_active
    }

    /// Returns true if the thread is currently enqueued in a run queue.
    pub fn in_queue(&self) -> bool {
        self.run_queue_node.in_container()
    }

    /// Returns the disposition of this scheduler queue state. Asserts on invalid
    /// combinations.
    pub fn disposition(&self) -> QueueDisposition {
        if self.active {
            debug_assert_eq!(self.stolen_by, INVALID_CPU);
            if self.in_queue() { QueueDisposition::Enqueued } else { QueueDisposition::Associated }
        } else {
            debug_assert!(!self.in_queue());
            if self.stolen_by == INVALID_CPU {
                QueueDisposition::Unassociated
            } else {
                QueueDisposition::Stolen
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WaitQueueInheritedSchedulerState {
    pub ipvs: InheritedProfileValues,
    pub start_time: SchedTime, // TODO(johngro): Do we need this?
    pub finish_time: SchedTime,
    pub time_slice_ns: SchedDuration,
    pub time_slice_used_ns: SchedDuration,
}

impl Default for WaitQueueInheritedSchedulerState {
    #[inline]
    fn default() -> Self {
        Self {
            ipvs: InheritedProfileValues::default(),
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
        }
    }
}

impl WaitQueueInheritedSchedulerState {
    /// Resets this state to its default (newly constructed) values.
    #[inline]
    pub fn reset(&mut self) {
        self.ipvs = InheritedProfileValues::default();
        self.start_time = SchedTime::from_raw(0);
        self.finish_time = SchedTime::from_raw(0);
        self.time_slice_ns = SchedDuration::from_raw(0);
        self.time_slice_used_ns = SchedDuration::from_raw(0);
    }

    /// If we have extra validation enabled, and this queue is no longer
    /// inheriting any deadline pressure (even if there are still waiters),
    /// then reset the dynamic parameters as well.
    ///
    /// The dynamic parameters (start time, finish time, time slice) are
    /// technically undefined when we are not inheriting any utilization.  Fair
    /// thread do not have defined dynamic parameters when they are blocked.
    ///
    /// In a production build with no extra validation checks, it should not be
    /// necessary to ever touch them once they become undefined. Their values
    /// will be overwritten later on if/when they do finally become defined
    /// again.  In a build with extra checks enabled, however, it can be
    /// beneficial to reset them to known default values when they are in the
    /// "undefined" state, in order to make it easier to catch an accidental use
    /// of the parameters when they have no defined meaning.
    #[inline]
    pub fn reset_dynamic_parameters(&mut self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.uncapped_utilization == SchedUtilization::from_raw(0));
            assert!(self.ipvs.min_deadline == SchedDuration::from_raw(i64::MAX));
            self.start_time = SchedTime::from_raw(0);
            self.finish_time = SchedTime::from_raw(0);
            self.time_slice_ns = SchedDuration::from_raw(0);
            self.time_slice_used_ns = SchedDuration::from_raw(0);
        }
    }

    /// Asserts (when extra validation is enabled) that the dynamic parameters are reset.
    #[inline]
    pub fn assert_dynamic_parameters_are_reset(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.uncapped_utilization == SchedUtilization::from_raw(0));
            assert!(self.ipvs.min_deadline == SchedDuration::from_raw(i64::MAX));
            assert!(self.start_time == SchedTime::from_raw(0));
            assert!(self.finish_time == SchedTime::from_raw(0));
            assert!(self.time_slice_ns == SchedDuration::from_raw(0));
            assert!(self.time_slice_used_ns == SchedDuration::from_raw(0));
        }
    }

    /// Asserts (when extra validation is enabled) that this state is reset.
    #[inline]
    pub fn assert_is_reset(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.total_weight == SchedWeight::from_raw(0));
            self.assert_dynamic_parameters_are_reset();
        }
    }

    /// Get the effective profile of an `OwnedWaitQueue`. The effective profile of an
    /// `OwnedWaitQueue` is the composition of the effective profiles of all the
    /// threads currently waiting in that queue. As such, the effective profile may
    /// change as threads are added to or removed from the queue or when the
    /// effective profile of any thread in the queue changes, either due to base
    /// profile changes or transitive propagation of upstream profile changes from
    /// owned wait queues that they own.
    #[inline]
    pub fn get_effective_profile(&self) -> EffectiveProfile {
        let mut ep = EffectiveProfile::default();
        self.ipvs.assert_consistency();
        if self.ipvs.uncapped_utilization > SchedUtilization::from_raw(0) {
            let utilization =
                core::cmp::min(K_THREAD_UTILIZATION_MAX, self.ipvs.uncapped_utilization);
            let capacity = SchedDuration::from(utilization * self.ipvs.min_deadline);
            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: capacity,
                    deadline_ns: self.ipvs.min_deadline,
                    utilization,
                },
                self.ipvs.critical_count > 0,
            );
        } else {
            ep.set_fair(self.ipvs.total_weight);
        }
        ep
    }
}

// Layout assertions against C++ opaque storage in `WaitQueueCollection::ThreadState`
// (`OpaqueStorage<64, 8> inherited_scheduler_state_storage_`). `SchedulerState` and
// `SchedulerQueueState` are validated against C++ bindgen storage in `thread/mod.rs`.
zr::static_assert!(core::mem::size_of::<WaitQueueInheritedSchedulerState>() == 64);
zr::static_assert!(core::mem::align_of::<WaitQueueInheritedSchedulerState>() == 8);
