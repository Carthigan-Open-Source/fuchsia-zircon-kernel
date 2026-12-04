// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BandwidthReservationEntry {
    pub finish_time: SchedTime,
    pub utilization: SchedUtilization,
    pub tid: zx_types::zx_koid_t,
}

impl BandwidthReservationEntry {
    /// Creates an empty, invalid reservation entry.
    #[inline]
    pub const fn new() -> Self {
        Self {
            finish_time: SchedTime::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            tid: zx_types::ZX_KOID_INVALID,
        }
    }

    /// Returns whether this entry currently holds a valid thread reservation.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.tid != zx_types::ZX_KOID_INVALID
    }

    /// Marks this entry as invalid.
    #[inline]
    pub fn reset(&mut self) {
        self.tid = zx_types::ZX_KOID_INVALID;
    }
}

impl Default for BandwidthReservationEntry {
    fn default() -> Self {
        Self::new()
    }
}

/// # Bandwidth Reservation Cache
///
/// Bandwidth Reservation Cache (BRC) is an approximation of the robust Bandwidth
/// Reservation (BR) algorithm that trades off temporary inaccuracy, compared to
/// BR, for increased efficiency and scalability when determining processor
/// execution rates from workload bandwidth demands.
///
/// ## Instantaneous vs. Reserved Demand
///
/// The execution rate R_{p,\omega} of processor p must be sufficient to meet the
/// bandwidth demand U_{p,A} of the set of active tasks A running on the
/// processor:
///
///   U_{p,A} = \sum_{i \in A} U_i \le R_{p,\omega}
///
/// Where the execution rate R_{p,\omega} is in the set of operating points
/// available to processor p:
///
///   R_{p,\omega} \in \{ R_{p,1}, R_{p,2}, ..., R_{p,n} \} : 0 \le R_{p,\omega} \le 1
///
/// While it is correct to raise the execution rate to the minimum viable
/// operating point when instantaneous demand on the processor increases, naively
/// decreasing the execution rate when instantaneous demand decreases can result
/// in missed deadlines. When task i blocks, the scheduler is still obligated to
/// complete the task's remaining work for its pending job J_{i,k} by its finish
/// time f_{i,k}. Reducing the execution rate prevents other tasks from getting
/// sufficiently ahead using the slack time created by the blocking task, which
/// could cause the other tasks to miss their deadlines if the blocking task
/// unblocks before its pending job expires.
///
/// Instead of immediately removing a blocking task's demand from the processor's
/// total demand, the task's demand removal is deferred. The demand is reserved
/// until it is certain that the commitment to the pending job has expired or
/// migrated to a different processor.
///
/// ## Bandwidth Reservation
///
/// The robust BR algorithm splits total processor demand into two demand pools:
///
///   U_{p,A}: The sum of demands for the set A of actively runnable tasks.
///   U_{p,D}: The sum of demands for the set D of recently blocked tasks whose
///   pending jobs have not yet expired or migrated to a different processor.
///
/// The required processing rate is then determined by the sum of both pools:
///
///   U_{p,A} + U_{p,D} \le R_{p,\omega}
///
/// Scheduling and power management operations are modified to manage the demand
/// pools:
///
/// ### On Task Block
///
/// Move the demand U_i of task i from the active pool to the deferred pool:
///
///   U_{p,A} = U_{p,A} - U_i
///   U_{p,D} = U_{p,D} + U_i
///
/// Because total demand is unchanged, the required processing rate is also
/// unchanged.
///
/// ### On Task Wakeup
///
/// If the task i still has a pending job (i.e. f_{i,k} has not expired), move
/// its demand from the deferred pool of the last processor p it ran on to the
/// active pool of the processor q it is currently assigned to, which may be the
/// same processor:
///
///   U_{p,D} = U_{p,D} - U_i
///   U_{q,A} = U_{q,A} + U_i
///
/// If the total demand of processor q increases, a higher processing rate may be
/// required.
///
/// ### On Finish Time Expiration
///
/// When blocked task i's finish time f_{i,k} passes, its reservation is no
/// longer needed and is removed from the deferred pool of the last processor p
/// it ran on:
///
///   U_{p,D} = U_{p,D} - U_i
///
/// Because the total demand decreases, a lower processing rate may be viable.
///
/// ### On Demand Change
///
/// If the demand of task i changes while it has a pending job, due to bandwidth
/// inheritance or a profile change, either the active demand pool or the
/// deferred demand pool of its assigned processor p must be updated:
///
///   \delta U_i = U_i' - U_i
///
///   Runnable: U_{p,A} = U_{p,A} + \delta U_i
///   Blocked:  U_{p,D} = U_{p,D} + \delta U_i
///
/// The total demand change may require a change in processing rate.
///
/// ## Challenges
///
/// The BR algorithm is robust in that it guarantees adequate processor bandwidth
/// is available to meet _viable_ workload demands only for as long as absolutely
/// necessary. However, its implementation can increase complexity and lock
/// contention.
///
/// Finish time expiration can be implemented using per-CPU deferred reservation
/// queues, which track all of the blocked tasks that most recently ran on a CPU
/// having pending finish times that have not expired. The deferred reservation
/// queue is similar to a run queue ordered by finish time, and needs to be
/// updated when each deferred reservation expires or when a task blocks,
/// unblocks, migrates, or changes demand. While the demand queue can reuse the
/// same metadata used for run queues, it complicates potential per-thread space
/// savings and increases the potential for cross-processor contention when
/// removing tasks from the deferral queue during the aforementioned thread
/// operations.
///
/// ## A Simplifying Local Approximation
///
/// The challenges of the BR algorithm can be mitigated using a processor-local
/// cache of demand reservations, hence the name Bandwidth Reservation Cache.
/// Like BR, BRC maintains active and deferred reservations that sum to determine
/// the required processing rate. The key difference with BRC is that deferred
/// demand is tracked locally in a limited size cache of recently blocked tasks
/// that is not updated when (most) cross-processor thread operations occur. This
/// can result in higher apparent bandwidth demand than is strictly necessary,
/// but for a limited amount of time.
///
/// BRC maintains an array of (i, f_{i,k}, U_i) entries tracking up to N deferred
/// bandwidth reservations. Updating the active and deferred bandwidth
/// reservations follows a similar process to BR when tasks block and unblock,
/// but avoids changing deferred bandwidth reservations for remote processors in
/// most cases.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BandwidthReservationCache<const N: usize> {
    pub entries: [BandwidthReservationEntry; N],
    /// The total utilization of the deferred reservations tracked by the cache.
    pub total_deferred_utilization: SchedUtilization,
}

impl<const N: usize> Default for BandwidthReservationCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BandwidthReservationCache<N> {
    /// Creates an empty `BandwidthReservationCache` with no active reservations.
    #[inline]
    pub const fn new() -> Self {
        const { assert!(N > 0) };
        Self {
            entries: [BandwidthReservationEntry::new(); N],
            total_deferred_utilization: SchedUtilization::from_raw(0),
        }
    }

    /// Returns the total utilization of the deferred reservations tracked by the cache.
    #[inline]
    pub const fn total_deferred_utilization(&self) -> SchedUtilization {
        self.total_deferred_utilization
    }

    /// Adds the given thread, finish time, and utilization to the cache. If the
    /// given `tid` is already in the cache, the entry is updated and the previous
    /// utilization is returned.
    ///
    /// Returns the utilization of the reservation that was replaced or evicted
    /// from the cache, if any. This quantity should be removed from the total
    /// effective utilization bookkeeping.
    pub fn add(
        &mut self,
        tid: zx_types::zx_koid_t,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> SchedUtilization {
        self.add_with_slot(tid, finish_time, utilization).0
    }

    /// Like `add`, also returning the slot the reservation occupies, or `None` if the cache
    /// was full of reservations with earlier finish times and the new one was not added.
    pub fn add_with_slot(
        &mut self,
        tid: zx_types::zx_koid_t,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> (SchedUtilization, Option<usize>) {
        const { assert!(N > 0) };
        debug_assert!(tid != zx_types::ZX_KOID_INVALID);
        debug_assert!(utilization >= SchedUtilization::from_raw(0));

        // If there is an existing entry for the tid replace it, otherwise find the
        // first empty element.
        let mut empty_index: Option<usize> = None;
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if entry.tid == tid {
                let utilization_to_remove = entry.utilization;
                self.total_deferred_utilization += utilization - utilization_to_remove;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.finish_time = finish_time;
                entry.utilization = utilization;
                return (utilization_to_remove, Some(i));
            }
            if empty_index.is_none() && !entry.is_valid() {
                empty_index = Some(i);
            }
        }

        // If there is an empty element, add the new entry there.
        if let Some(idx) = empty_index {
            self.entries[idx] = BandwidthReservationEntry { finish_time, utilization, tid };
            self.total_deferred_utilization += utilization;
            debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));
            return (SchedUtilization::from_raw(0), Some(idx));
        }

        // Replace the max finish time when the cache is full. Since N > 0 there will
        // always be at least one element with the max finish time.
        let mut max_idx = 0;
        for i in 1..N {
            if self.entries[i].finish_time > self.entries[max_idx].finish_time {
                max_idx = i;
            }
        }

        if self.entries[max_idx].finish_time > finish_time {
            let utilization_to_remove = self.entries[max_idx].utilization;
            self.total_deferred_utilization += utilization - utilization_to_remove;
            debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

            self.entries[max_idx] = BandwidthReservationEntry { finish_time, utilization, tid };
            return (utilization_to_remove, Some(max_idx));
        }

        (utilization, None)
    }

    /// Like `add`, for reservations that all share the same horizon (variable demand: one fair
    /// period from `now`): entries that have expired at `now` are reclaimed first, and when the
    /// cache is still full the entry expiring soonest is evicted rather than the new entry being
    /// dropped, since the new reservation has the most of its period left.
    ///
    /// Returns true if the reservation was added.
    pub fn add_evicting_expired(
        &mut self,
        tid: zx_types::zx_koid_t,
        now: SchedTime,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> bool {
        const { assert!(N > 0) };
        self.prune(now);
        let mut empty_or_self: Option<usize> = None;
        let mut earliest_idx = 0;
        for (i, entry) in self.entries.iter().enumerate() {
            if entry.tid == tid || (!entry.is_valid() && empty_or_self.is_none()) {
                empty_or_self = Some(i);
                if entry.tid == tid {
                    break;
                }
            }
            if entry.finish_time < self.entries[earliest_idx].finish_time {
                earliest_idx = i;
            }
        }
        let idx = empty_or_self.unwrap_or(earliest_idx);
        let replaced = self.entries[idx];
        if replaced.is_valid() {
            self.total_deferred_utilization -= replaced.utilization;
        }
        self.entries[idx] = BandwidthReservationEntry { finish_time, utilization, tid };
        self.total_deferred_utilization += utilization;
        debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));
        true
    }

    /// Removes the given `tid` from the cache, if present.
    ///
    /// Returns the utilization of the reservation that was removed from the cache,
    /// if any.
    pub fn remove(&mut self, tid: zx_types::zx_koid_t) -> SchedUtilization {
        for entry in self.entries.iter_mut() {
            if entry.tid == tid {
                let utilization_to_remove = entry.utilization;
                self.total_deferred_utilization -= utilization_to_remove;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.reset();
                return utilization_to_remove;
            }
        }
        SchedUtilization::from_raw(0)
    }

    /// Removes any expired entries with finish times that are less than or equal
    /// to the given time.
    ///
    /// Returns the total utilization of the reservations that were pruned from the
    /// cache, if any.
    pub fn prune(&mut self, now: SchedTime) -> SchedUtilization {
        let mut utilization_to_remove = SchedUtilization::from_raw(0);
        for entry in self.entries.iter_mut() {
            if entry.is_valid() && entry.finish_time <= now {
                utilization_to_remove += entry.utilization;
                self.total_deferred_utilization -= entry.utilization;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.reset();
            }
        }
        utilization_to_remove
    }

    /// Clears all entries in the cache.
    ///
    /// Returns the total utilization of reservations that were cleared from the
    /// cache, if any.
    pub fn clear(&mut self) -> SchedUtilization {
        let utilization_to_remove = self.total_deferred_utilization;
        self.total_deferred_utilization = SchedUtilization::from_raw(0);
        for entry in self.entries.iter_mut() {
            entry.reset();
        }
        utilization_to_remove
    }

    /// Returns the minimum of the given time and the minimum finish time of any
    /// active entry in the cache.
    pub fn clamp_to_next_finish_time(&self, mut time: SchedTime) -> SchedTime {
        // Find the minimum valid finish time.
        for entry in self.entries.iter() {
            if entry.is_valid() && entry.finish_time < time {
                time = entry.finish_time;
            }
        }
        time
    }
}

// BandwidthReservationCache layout assertions
zr::static_assert!(core::mem::size_of::<BandwidthReservationEntry>() == 24);
zr::static_assert!(core::mem::align_of::<BandwidthReservationEntry>() == 8);
zr::static_assert!(
    core::mem::size_of::<BandwidthReservationCache<MAX_BANDWIDTH_RESERVATIONS>>() == 200
);
zr::static_assert!(
    core::mem::align_of::<BandwidthReservationCache<MAX_BANDWIDTH_RESERVATIONS>>() == 8
);
zr::static_assert!(core::mem::size_of::<BandwidthReservationCache<4>>() == 104);
zr::static_assert!(core::mem::align_of::<BandwidthReservationCache<4>>() == 8);

impl Scheduler {
    /// Removes the given `tid` from this scheduler's bandwidth reservation cache.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub(super) unsafe fn bandwidth_reservation_cache_remove(&self, tid: u64) -> SchedUtilization {
        // SAFETY: `queue_lock_` is held by the caller, serializing mutable access
        // to `bandwidth_reservation_cache`.
        let removed = unsafe { (*self.state.get()).bandwidth_reservation_cache.remove(tid) };
        if removed > SchedUtilization::from_raw(0) {
            // SAFETY: As above.
            unsafe { self.export_reservation_tids() };
        }
        removed
    }

    /// Adds or updates `tid` in this scheduler's bandwidth reservation cache. Returns the
    /// utilization to withdraw from the total and the slot the reservation occupies, or
    /// `None` if it was not added.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub(super) unsafe fn bandwidth_reservation_cache_add(
        &self,
        tid: u64,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> (SchedUtilization, Option<usize>) {
        // SAFETY: `queue_lock_` is held by the caller, serializing mutable access
        // to `bandwidth_reservation_cache`.
        let result = unsafe {
            (*self.state.get()).bandwidth_reservation_cache.add_with_slot(
                tid,
                finish_time,
                utilization,
            )
        };
        // SAFETY: As above.
        unsafe { self.export_reservation_tids() };
        result
    }

    /// Publishes the tid held by each slot of `bandwidth_reservation_cache` for cross-CPU
    /// readers (see `RustSchedulerState::exported_reservation_tids`).
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub(super) unsafe fn export_reservation_tids(&self) {
        // SAFETY: `queue_lock_` is held by the caller; the exported slots are relaxed atomics.
        unsafe {
            let state = self.state.get();
            for (slot, entry) in (*state).bandwidth_reservation_cache.entries.iter().enumerate() {
                (*state).exported_reservation_tids[slot].store(entry.tid);
            }
        }
    }

    /// Returns true if `tid` currently holds `slot` of this scheduler's bandwidth reservation
    /// cache, as published by `export_reservation_tids`. May be called from any CPU without
    /// `queue_lock_`; the answer may be stale by one update, in which case the caller counts
    /// the reservation's demand twice, which is the conservative direction.
    pub(super) fn reservation_slot_holds(&self, slot: u8, tid: u64) -> bool {
        // SAFETY: `exported_reservation_tids` are relaxed atomics readable without the lock.
        let tids = unsafe { &(*self.state.get()).exported_reservation_tids };
        tid != zx_types::ZX_KOID_INVALID
            && (slot as usize) < tids.len()
            && tids[slot as usize].load() == tid
    }
}
