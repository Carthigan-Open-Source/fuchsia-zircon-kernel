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

    /// Creates a `SchedDeadlineParams` with explicit `utilization`, matching C++
    /// `SchedDeadlineParams(capacity_ns, deadline_ns, utilization)`.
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
        pub fn new_fair(priority: i32) -> Self {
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
        pub fn set_fair_weight(&mut self, weight: SchedWeight) {
            self.discipline = SchedDiscipline::Fair;
            self.u = BaseProfileUnion { fair: FairProfile { weight } };
        }

        #[inline]
        pub fn deadline(&self) -> SchedDeadlineParams {
            assert!(self.is_deadline());
            // SAFETY: `self.is_deadline()` is asserted above, so `u.deadline` is the active
            // variant.
            unsafe { self.u.deadline }
        }

        #[inline]
        pub fn set_deadline(&mut self, deadline: SchedDeadlineParams) {
            self.discipline = SchedDiscipline::Deadline;
            self.u = BaseProfileUnion { deadline };
        }
    }

    // BaseProfile layout assertions
    zr::static_assert!(core::mem::size_of::<BaseProfile>() == 32);
    zr::static_assert!(core::mem::align_of::<BaseProfile>() == 8);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, discipline) == 0);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, inheritable) == 4);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, critical) == 5);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, u) == 8);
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

    #[inline(always)]
    pub fn assert_consistency(&self) {
        debug_assert!(
            self.total_weight >= SchedWeight::from_raw(0)
                && self.uncapped_utilization >= SchedUtilization::from_raw(0)
                && self.min_deadline > SchedDuration::from_raw(0)
                && (self.uncapped_utilization == SchedUtilization::from_raw(0)
                    || self.min_deadline < SchedDuration::from_raw(i64::MAX)),
            "inconsistent InheritedProfileValues"
        );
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EffectiveProfile {
    /// Internal weight values greater than or equal to zero indicate a fair
    /// profile with that weight. The internal deadline parameter values are
    /// arbitrary and reading them is not allowed.
    ///
    /// Negative weight values indicate a deadline profile; see
    /// `K_MAX_DEADLINE_WEIGHT`.
    pub weight: SchedWeight,
    pub capacity_ns: SchedCompactDuration,
    pub deadline_ns: SchedCompactDuration,
    pub utilization: SchedUtilization,
    pub critical: bool,
    #[cfg(scheduler_extra_invariant_validation)]
    pub dirty_flags: u32,
}

impl EffectiveProfile {
    pub const DIRTY_FLAG_CLEAN: u32 = 0;
    pub const DIRTY_FLAG_BASE_DIRTY: u32 = 1 << 0;
    pub const DIRTY_FLAG_INHERITED_DIRTY: u32 = 1 << 1;

    pub fn discipline(&self) -> SchedDiscipline {
        if self.weight.raw_value() >= 0 { SchedDiscipline::Fair } else { SchedDiscipline::Deadline }
    }

    /// Returns the discipline of the effective profile at `this` without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is
    /// held and other fields (such as the dirty flags) may be concurrently written
    /// by a CPU holding the thread's lock.
    ///
    /// # Safety
    /// `this` must point to a valid `EffectiveProfile` whose `weight` is stable
    /// for the duration of the call.
    pub unsafe fn discipline_raw(this: *const Self) -> SchedDiscipline {
        // SAFETY: Reading the `weight` field through the raw pointer per the
        // caller's contract does not create a reference to the whole profile.
        if unsafe { (*this).weight }.raw_value() >= 0 {
            SchedDiscipline::Fair
        } else {
            SchedDiscipline::Deadline
        }
    }

    /// Returns the deadline parameters of the effective profile at `this` without
    /// forming a reference to it, for use when only the owning scheduler's
    /// `queue_lock_` is held and other fields (such as the dirty flags) may be
    /// concurrently written by a CPU holding the thread's lock.
    ///
    /// # Safety
    /// `this` must point to a valid deadline `EffectiveProfile` whose deadline
    /// fields are stable for the duration of the call.
    pub unsafe fn deadline_raw(this: *const Self) -> SchedDeadlineParams {
        // SAFETY: Reading the deadline fields through the raw pointer per the
        // caller's contract does not create a reference to the whole profile.
        unsafe {
            debug_assert!(Self::discipline_raw(this) == SchedDiscipline::Deadline);
            let cap_fixed = Fixed::<i64, 0>::from_fixed((*this).capacity_ns.into_fixed());
            let dead_fixed = Fixed::<i64, 0>::from_fixed((*this).deadline_ns.into_fixed());
            SchedDeadlineParams {
                capacity_ns: SchedDuration::from(cap_fixed),
                deadline_ns: SchedDuration::from(dead_fixed),
                utilization: (*this).utilization,
            }
        }
    }

    pub fn is_fair(&self) -> bool {
        self.discipline() == SchedDiscipline::Fair
    }

    pub fn is_deadline(&self) -> bool {
        !self.is_fair()
    }

    pub fn weight_or(&self, alternative: SchedWeight) -> SchedWeight {
        if self.is_fair() { self.weight } else { alternative }
    }

    /// Like [`Self::weight_or`], for the effective profile at `this`, without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is held and other
    /// fields (such as the dirty flags) may be concurrently written by a CPU holding the thread's
    /// lock.
    ///
    /// # Safety
    /// `this` must point to a valid `EffectiveProfile` whose `weight` is stable for the duration
    /// of the call.
    pub unsafe fn weight_or_raw(this: *const Self, alternative: SchedWeight) -> SchedWeight {
        // SAFETY: Reading the `weight` field through the raw pointer per the caller's contract
        // does not create a reference to the whole profile.
        unsafe {
            if Self::discipline_raw(this) == SchedDiscipline::Fair {
                (*this).weight
            } else {
                alternative
            }
        }
    }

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

    #[inline]
    pub fn mark_base_profile_changed(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags |= Self::DIRTY_FLAG_BASE_DIRTY;
        }
    }

    #[inline]
    pub fn mark_inherited_profile_changed(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags |= Self::DIRTY_FLAG_INHERITED_DIRTY;
        }
    }

    /// Sets `flag` in `dirty_flags` through a raw pointer without forming `&mut Self`, for use
    /// when only the thread's lock is held and another CPU holding the owning scheduler's
    /// `queue_lock_` may concurrently read the profile parameters.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid `EffectiveProfile` whose owning thread's lock is held
    /// exclusively. If the thread is blocked in a wait queue, that wait queue's lock must also
    /// be held, since wait queue ordering hooks form `&EffectiveProfile` under the queue lock.
    #[inline]
    unsafe fn mark_dirty_raw(this: *mut Self, flag: u32) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            // SAFETY: By the caller's contract, no other reader or writer of `dirty_flags` runs
            // concurrently, and projecting only `dirty_flags` avoids aliasing concurrent
            // `queue_lock_` raw-pointer reads of the remaining `EffectiveProfile` fields.
            unsafe {
                let flags = &raw mut (*this).dirty_flags;
                flags.write(flags.read() | flag);
            }
        }
        #[cfg(not(scheduler_extra_invariant_validation))]
        let _ = (this, flag);
    }

    /// Marks the base profile dirty through a raw pointer without forming `&mut Self`.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid `EffectiveProfile` whose owning thread's lock is held
    /// exclusively. If the thread is blocked in a wait queue, that wait queue's lock must also
    /// be held, since wait queue ordering hooks form `&EffectiveProfile` under the queue lock.
    #[inline]
    pub unsafe fn mark_base_profile_changed_raw(this: *mut Self) {
        // SAFETY: Forwarded from the caller.
        unsafe {
            Self::mark_dirty_raw(this, Self::DIRTY_FLAG_BASE_DIRTY);
        }
    }

    /// Marks the inherited profile dirty through a raw pointer without forming `&mut Self`.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid `EffectiveProfile` whose owning thread's lock is held
    /// exclusively. If the thread is blocked in a wait queue, that wait queue's lock must also
    /// be held, since wait queue ordering hooks form `&EffectiveProfile` under the queue lock.
    #[inline]
    pub unsafe fn mark_inherited_profile_changed_raw(this: *mut Self) {
        // SAFETY: Forwarded from the caller.
        unsafe {
            Self::mark_dirty_raw(this, Self::DIRTY_FLAG_INHERITED_DIRTY);
        }
    }

    #[inline]
    pub fn clean(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags = Self::DIRTY_FLAG_CLEAN;
        }
    }

    #[inline]
    pub fn assert_dirty_state(&self, expected: u32) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            assert!(
                self.dirty_flags == expected,
                "EffectiveProfile::dirty_flags ({:#x}) != expected ({:#x})",
                self.dirty_flags,
                expected
            );
        }
        #[cfg(not(scheduler_extra_invariant_validation))]
        let _ = expected;
    }

    #[inline]
    pub fn assert_dirty(&self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            assert!(
                self.dirty_flags != Self::DIRTY_FLAG_CLEAN,
                "EffectiveProfile::dirty_flags is clean when expected dirty"
            );
        }
    }
}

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
/// `queue_lock_`, while `base_profile`, `inherited_profile_values`, and the
/// `effective_profile` dirty flags are written under the thread's lock (not `queue_lock_`);
/// for a thread blocked in a wait queue, its `effective_profile` (dirty flags included) is
/// written with that queue's lock held as well. A `&SchedulerState` (or `&EffectiveProfile`)
/// may therefore only be formed while the thread's lock is held (for a `&SchedulerState` of a
/// `Ready` or `Running` thread, which also covers the queue-related fields, together with the
/// owning scheduler's `queue_lock_`), or, for the `effective_profile` of a thread blocked in a
/// wait queue, under that queue's lock (through `WaitQueueEffectiveProfile`; see
/// `Thread::effective_profile_in_wait_queue`); with only `queue_lock_` held, read the
/// queue-guarded fields and the stable `effective_profile` parameters through a raw pointer
/// (`(*state_ptr).field`, `EffectiveProfile::discipline_raw`, `EffectiveProfile::deadline_raw`,
/// `SchedulerState::get_effective_cpu_mask_raw`), since another CPU holding the thread's lock
/// may concurrently write the thread-locked fields of the same object. This is the Rust
/// counterpart of the C++ `MarkHasOwnedThreadAccess` idiom, with the reference restriction that
/// Rust's aliasing rules additionally require.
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

    pub base_profile: BaseProfile,
    pub inherited_profile_values: InheritedProfileValues,
    pub effective_profile: EffectiveProfile,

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

    /// Preserves `!Unpin` to match C++ deleted copy/move constructors on `SchedulerState`.
    #[pin]
    _pin: core::marker::PhantomData<core::marker::PhantomPinned>,
}

/// Marker for `SchedulerState::variable_reservation_cpu` and
/// `SchedulerState::deadline_reservation_cpu` when no reservation is recorded.
pub const NO_RESERVATION_CPU: u8 = u8::MAX;

impl SchedulerState {
    /// Returns an in-place initializer for a default `SchedulerState`, matching C++
    /// `SchedulerState::SchedulerState()`'s member initializers.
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
            base_profile: BaseProfile::new_fair_with_weight(SchedWeight::from_raw(0), true),
            inherited_profile_values: InheritedProfileValues::default(),
            effective_profile: EffectiveProfile::default(),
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
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: Self::DIRTY_FLAG_CLEAN,
        }
    }
}

impl EffectiveProfile {
    pub fn new(base_profile: &BaseProfile) -> Self {
        let mut ep = Self {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: Self::DIRTY_FLAG_CLEAN,
        };
        if base_profile.is_fair() {
            let weight = base_profile.fair_weight();
            debug_assert!(weight >= K_MIN_FAIR_WEIGHT);
            ep.weight = weight;
        } else {
            let deadline = base_profile.deadline();
            debug_assert!(deadline.capacity_ns.raw_value() <= i32::MAX as i64);
            debug_assert!(deadline.deadline_ns.raw_value() <= i32::MAX as i64);
            ep.weight = K_MAX_DEADLINE_WEIGHT;
            let cap_fixed = ffl::Fixed::<i32, 0>::from_fixed(deadline.capacity_ns.into_fixed());
            let dead_fixed = ffl::Fixed::<i32, 0>::from_fixed(deadline.deadline_ns.into_fixed());
            ep.capacity_ns = SchedCompactDuration::from(cap_fixed);
            ep.deadline_ns = SchedCompactDuration::from(dead_fixed);
            ep.utilization = deadline.utilization;
            ep.critical = base_profile.critical;
        }
        ep
    }
    pub fn set_deadline(&mut self, deadline_params: SchedDeadlineParams, is_critical: bool) {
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
    }

    /// Returns a signed 32-bit diagnostic value representing the effective profile state: either
    /// the non-negative fair weight, or the negative packed deadline parameters computed on demand.
    ///
    /// The packed deadline parameter format renders in decimal as `-CCCCDDDD`, where `CCCC` is the
    /// capacity and `DDDD` is the relative deadline (period), with a precision of 10us. This is
    /// useful for visualization in Perfetto, which only supports 32-bit signed priority values.
    ///
    /// Reads `weight` (and, for deadline profiles, `capacity_ns` and `deadline_ns`) by value
    /// through `this` without forming a reference to `Self` or mutating `weight`, for use in trace
    /// hooks where `queue_lock_` may not be held.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid `EffectiveProfile` whose owning thread's lock is held
    /// exclusively (preventing concurrent writes to `weight`, `capacity_ns`, and `deadline_ns`).
    pub unsafe fn get_weight_or_packed_deadline_params_raw(this: *const Self) -> i32 {
        // SAFETY: `this` is valid and `weight` is stable under the owning thread's lock; reading
        // fields by value through the raw pointer forms no reference to `Self`.
        let weight = unsafe { (*this).weight };
        if weight >= K_MIN_FAIR_WEIGHT {
            return weight.raw_value() as i32;
        }
        // SAFETY: As above; `weight < 0` indicates a deadline profile, so `capacity_ns` and
        // `deadline_ns` are valid and stable under the owning thread's lock.
        let (capacity_ns, deadline_ns) = unsafe { ((*this).capacity_ns, (*this).deadline_ns) };
        let clamped_scaled_capacity = (capacity_ns.raw_value() / 10_000).clamp(1, 9_999);
        let clamped_scaled_deadline = (deadline_ns.raw_value() / 10_000).clamp(1, 9_999);
        -((clamped_scaled_capacity * 10_000) + clamped_scaled_deadline)
    }

    /// Recomputes `self` from `bp` and `ipv`.
    /// This should only ever be called while holding the thread's lock.
    pub fn recompute(&mut self, bp: &BaseProfile, ipv: &InheritedProfileValues) {
        self.assert_dirty();
        ipv.assert_consistency();

        if bp.is_deadline() {
            let bp_deadline = bp.deadline();
            let total_util = ipv.uncapped_utilization + bp_deadline.utilization;
            let new_util = core::cmp::min(total_util, K_THREAD_UTILIZATION_MAX);
            let new_deadline = core::cmp::min(ipv.min_deadline, bp_deadline.deadline_ns);
            let new_capacity = SchedDuration::from(new_util * new_deadline);

            self.set_deadline(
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
            self.set_deadline(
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
            self.set_fair(bp.fair_weight() + ipv.total_weight);
        }

        self.clean();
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
            base_profile,
            inherited_profile_values: InheritedProfileValues {
                total_weight: SchedWeight::from_raw(0),
                uncapped_utilization: SchedUtilization::from_raw(0),
                min_deadline: SchedDuration::from_raw(i64::MAX),
                critical_count: 0,
            },
            effective_profile: EffectiveProfile::new(&base_profile),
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

    /// Recomputes the effective profile from `base_profile` and `inherited_profile_values`.
    /// This should only ever be called while holding the thread's lock.
    pub fn recompute_effective_profile(&mut self) {
        self.effective_profile.recompute(&self.base_profile, &self.inherited_profile_values);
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
    /// thread's lock (see `EffectiveProfile::discipline_raw`).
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
    /// - `state_ptr` must point to a valid, initialized `SchedulerState` whose
    ///   `effective_profile` weight is stable for reading and whose `start_time`
    ///   and `finish_time` fields are exclusively writable for the duration of
    ///   the call.
    /// - No live Rust reference (`&` or `&mut`) may alias `state_ptr` or its
    ///   `effective_profile`, `start_time`, or `finish_time` fields for the
    ///   duration of the call.
    #[inline]
    pub(super) unsafe fn apply_pending_fair_timeline_update(
        state_ptr: *mut Self,
        mono_start_time_ns: SchedTime,
        mono_finish_time_ns: SchedTime,
    ) {
        // SAFETY: Projecting `effective_profile`, `start_time`, and `finish_time`
        // through `state_ptr` per the caller's contract avoids forming a
        // whole-struct `&mut SchedulerState` on a live `Thread`.
        unsafe {
            if EffectiveProfile::discipline_raw(&raw const (*state_ptr).effective_profile)
                == SchedDiscipline::Fair
            {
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
    /// Returns an in-place initializer for a default `SchedulerQueueState`, matching C++
    /// `SchedulerQueueState`'s member initializers.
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
        let mut ep = EffectiveProfile {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: EffectiveProfile::DIRTY_FLAG_CLEAN,
        };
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

// SubtreeInvariants layout assertions
zr::static_assert!(core::mem::size_of::<SubtreeInvariants>() == 16);
zr::static_assert!(core::mem::align_of::<SubtreeInvariants>() == 8);
zr::static_assert!(core::mem::offset_of!(SubtreeInvariants, min_finish_time) == 0);
zr::static_assert!(core::mem::offset_of!(SubtreeInvariants, min_weight) == 8);

// InheritedProfileValues layout assertions
zr::static_assert!(core::mem::size_of::<InheritedProfileValues>() == 32);
zr::static_assert!(core::mem::align_of::<InheritedProfileValues>() == 8);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, total_weight) == 0);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, uncapped_utilization) == 8);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, min_deadline) == 16);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, critical_count) == 24);

// EffectiveProfile layout assertions
zr::static_assert!(core::mem::size_of::<EffectiveProfile>() == 32);
zr::static_assert!(core::mem::align_of::<EffectiveProfile>() == 8);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, weight) == 0);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, capacity_ns) == 8);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, deadline_ns) == 12);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, utilization) == 16);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, critical) == 24);
#[cfg(scheduler_extra_invariant_validation)]
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, dirty_flags) == 28);

// SchedulerState layout assertions
zr::static_assert!(core::mem::size_of::<SchedulerState>() == 248);
zr::static_assert!(core::mem::align_of::<SchedulerState>() == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerState, start_time) == 0);
zr::static_assert!(core::mem::offset_of!(SchedulerState, finish_time) == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerState, activation_count) == 16);
zr::static_assert!(core::mem::offset_of!(SchedulerState, subtree_invariants) == 24);
zr::static_assert!(core::mem::offset_of!(SchedulerState, state) == 40);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_pending) == 41);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_target) == 42);
zr::static_assert!(core::mem::offset_of!(SchedulerState, variable_reservation_cpu) == 43);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_cpu) == 44);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_slot) == 45);
zr::static_assert!(core::mem::offset_of!(SchedulerState, base_profile) == 48);
zr::static_assert!(core::mem::offset_of!(SchedulerState, inherited_profile_values) == 80);
zr::static_assert!(core::mem::offset_of!(SchedulerState, effective_profile) == 112);
zr::static_assert!(core::mem::offset_of!(SchedulerState, time_slice_ns) == 144);
zr::static_assert!(core::mem::offset_of!(SchedulerState, time_slice_used_ns) == 152);
zr::static_assert!(core::mem::offset_of!(SchedulerState, runtime_ns) == 160);
zr::static_assert!(core::mem::offset_of!(SchedulerState, expected_runtime_ns) == 168);
zr::static_assert!(core::mem::offset_of!(SchedulerState, banked_runtime_ns) == 176);
zr::static_assert!(core::mem::offset_of!(SchedulerState, estimated_energy_consumption_nj) == 184);
zr::static_assert!(core::mem::offset_of!(SchedulerState, last_started_running) == 192);
zr::static_assert!(core::mem::offset_of!(SchedulerState, flow_id) == 200);
zr::static_assert!(core::mem::offset_of!(SchedulerState, curr_cpu) == 208);
zr::static_assert!(core::mem::offset_of!(SchedulerState, last_cpu) == 212);
zr::static_assert!(core::mem::offset_of!(SchedulerState, hard_affinity) == 216);
zr::static_assert!(core::mem::offset_of!(SchedulerState, soft_affinity) == 220);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_next_eval_time) == 224);
zr::static_assert!(core::mem::offset_of!(SchedulerState, variable_reservation_until) == 232);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_utilization) == 240);

// SchedulerQueueState layout assertions
zr::static_assert!(core::mem::size_of::<SchedulerQueueState>() == 40);
zr::static_assert!(core::mem::align_of::<SchedulerQueueState>() == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, run_queue_node) == 0);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, stolen_by) == 32);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, active) == 36);

// WaitQueueInheritedSchedulerState layout assertions
zr::static_assert!(core::mem::size_of::<WaitQueueInheritedSchedulerState>() == 64);
zr::static_assert!(core::mem::align_of::<WaitQueueInheritedSchedulerState>() == 8);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, ipvs) == 0);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, start_time) == 32);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, finish_time) == 40);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, time_slice_ns) == 48);
zr::static_assert!(
    core::mem::offset_of!(WaitQueueInheritedSchedulerState, time_slice_used_ns) == 56
);
