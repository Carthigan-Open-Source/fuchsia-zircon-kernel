// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::profile::{EffectiveProfile, SchedDiscipline};
use super::{
    QueueLockBusy, QueueLockGuard, QueueLockIrqSaveGuard, RawFileWriter, SchedDuration, SchedTime,
    SchedUtilization, SchedWeight, Scheduler, cpu_stats_get, peek_is_idle, scheduler_get,
    thread_name,
};
use crate::kconcurrent::{
    ChainLockTransaction, DONE, NO_IRQ_SAVE_OPTION, TransactionResult, clt_tag,
};
use crate::kernel::percpu::PerCpu;
use crate::kernel::stats::CpuStats;
use crate::kernel::thread::Thread;
use crate::kernel::types::cpu_num_t as CpuNum;
use crate::platform_rs::timer::DurationBoot;
use core::fmt::Write;
use core::mem::MaybeUninit;
use fbl::NameArray;
use zx_types::ZX_MAX_NAME_LEN;
#[cfg(scheduler_extra_invariant_validation)]
use {
    super::thread_get_lock,
    crate::kconcurrent::{AllowFinalized, RecordBackoff},
};

/// Returns the CPU stats for the given CPU number, forward projected to account for idle or
/// normalized busy time elapsed since the last relevant state change.
pub fn get_projected_cpu_stats(cpu_num: CpuNum) -> CpuStats {
    assert!((cpu_num as usize) < PerCpu::processor_count());
    let mut stats = MaybeUninit::uninit();
    // SAFETY: `cpu_num` is bounds-checked to be in `0..PerCpu::processor_count()`, `queue_lock_`
    // is not held by this (safe, public) entry point, and `stats.as_mut_ptr()` is a valid stack
    // pointer to uninitialized storage that `project_cpu_stats` fully initializes.
    unsafe {
        Scheduler::project_cpu_stats(cpu_num, stats.as_mut_ptr());
        stats.assume_init()
    }
}

impl Scheduler {
    /// Unconditionally perform an expensive check of as many scheduler invariants
    /// as we can. Usually, this is not called directly; the `validate_invariants`
    /// version (which is gated on a default-off build option) is preferred.
    ///
    /// # Safety
    /// The caller must ensure that `queue_lock_` is held and that a
    /// `ChainLockTransaction` is active on the current CPU (the C++ equivalent of
    /// holding the `chainlock_transaction_token` capability).
    pub unsafe fn validate_invariants_unconditional(&self) {
        let observe_fair_thread = |t: *const Thread| {
            // We are holding the scheduler's queue lock, and observing threads which
            // are either active, or members of our queues, so it is OK for us to
            // read a thread's effective profile discipline, even though we don't
            // explicitly hold the thread's lock. Other fields of the effective
            // profile (the dirty flags) may be written by a CPU holding only the
            // thread's lock, so no reference to the profile is formed here.
            //
            // SAFETY: `t` is a valid thread which is active in, or queued on, this
            // scheduler, and `queue_lock_` is held, which keeps its effective
            // profile weight stable.
            let discipline = unsafe {
                EffectiveProfile::discipline_raw(
                    &raw const (*Thread::scheduler_state_raw(t)).effective_profile,
                )
            };
            assert!(
                discipline == SchedDiscipline::Fair,
                "Fair thread {} has non-fair effective profile",
                // SAFETY: `t` is valid.
                unsafe { Thread::tid_ptr(t) }
            );

            // If we have dirty tracking enabled for effective profiles (only enabled in
            // builds with extra scheduler state validation enabled) we can try to make
            // some extra checks.
            //
            // 1) If we know that the current base profile is clean, we can assert that
            //    the base profile is fair.
            // 2) If we know that the current IPVs are clean, we can assert that the IPV
            //    utilization is zero.
            //
            // In order to safely observe these things, however, we need to be holding
            // the thread's lock. Threads can change their base profile or IPVs (and
            // the flags which indicate if they are dirty or nor) while only holding
            // their lock. They do not need to be holding the scheduler's queue lock if
            // the thread happens to be running or ready.
            //
            // So, _try_ to get the thread's lock if we don't already hold it, and if we
            // succeed, go ahead a perform our checks. If we fail to get the lock for
            // any reason, just skip the checks this time.
            #[cfg(scheduler_extra_invariant_validation)]
            {
                // Requires `t`'s lock to be held by the current CPU.
                let extra_checks = |t: *const Thread| {
                    // SAFETY: `t` is valid and its lock is held by the current CPU (it
                    // was either already held, or acquired below), so the base profile,
                    // inherited profile values, and dirty flags cannot change while this
                    // reference is live. The reference is formed only after the lock is
                    // held.
                    let ss = unsafe { &*Thread::scheduler_state_raw(t) };
                    let ep = &ss.effective_profile;
                    let bp = &ss.base_profile;
                    let ipv = &ss.inherited_profile_values;

                    if (ep.dirty_flags & EffectiveProfile::DIRTY_FLAG_BASE_DIRTY) == 0 {
                        assert!(
                            bp.is_fair(),
                            "Fair thread {} has clean, but non-fair, base profile",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) }
                        );
                    }
                    if (ep.dirty_flags & EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY) == 0 {
                        assert!(
                            ipv.uncapped_utilization == SchedUtilization::from_raw(0),
                            "Fair thread {} has clean IPV, but non-zero inherited utilization ({})",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) },
                            ipv.uncapped_utilization.raw_value()
                        );
                    }
                };

                // SAFETY: The caller guarantees that a `ChainLockTransaction` is active
                // on the current CPU.
                let token = unsafe { ChainLockTransaction::assert_active() };
                // SAFETY: `t` is valid, and cannot be destroyed while it is active in,
                // or queued on, this scheduler, whose `queue_lock_` we hold, so its
                // embedded lock outlives this reference.
                let lock = unsafe { &*thread_get_lock(t) };
                if lock.is_held(&token) {
                    extra_checks(t);
                } else if lock.try_acquire_with_options(
                    AllowFinalized::Yes,
                    RecordBackoff::Yes,
                    &token,
                ) {
                    extra_checks(t);
                    lock.release(&token);
                }
            }
        };

        let observe_deadline_thread = |t: *const Thread| {
            // See above for the locking rules for accessing the pieces of effective
            // profile.
            //
            // SAFETY: See `observe_fair_thread`.
            let discipline = unsafe {
                EffectiveProfile::discipline_raw(
                    &raw const (*Thread::scheduler_state_raw(t)).effective_profile,
                )
            };
            assert!(
                discipline == SchedDiscipline::Deadline,
                "Deadline thread {} has non-deadline effective profile",
                // SAFETY: `t` is valid.
                unsafe { Thread::tid_ptr(t) }
            );

            #[cfg(scheduler_extra_invariant_validation)]
            {
                // Requires `t`'s lock to be held by the current CPU.
                let extra_checks = |t: *const Thread| {
                    // SAFETY: See `observe_fair_thread`.
                    let ss = unsafe { &*Thread::scheduler_state_raw(t) };
                    let ep = &ss.effective_profile;
                    let bp = &ss.base_profile;
                    let ipv = &ss.inherited_profile_values;

                    if ep.dirty_flags == EffectiveProfile::DIRTY_FLAG_CLEAN {
                        assert!(
                            bp.is_deadline()
                                || (ipv.uncapped_utilization > SchedUtilization::from_raw(0)),
                            "Deadline thread {} has a clean effective profile, but neither a \
                             deadline base profile ({}), nor a non-zero inherited utilization ({})",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) },
                            if bp.is_fair() { "Fair" } else { "Deadline" },
                            ipv.uncapped_utilization.raw_value()
                        );
                    }
                };

                // SAFETY: See `observe_fair_thread`.
                let token = unsafe { ChainLockTransaction::assert_active() };
                // SAFETY: See `observe_fair_thread`.
                let lock = unsafe { &*thread_get_lock(t) };
                if lock.is_held(&token) {
                    extra_checks(t);
                } else if lock.try_acquire_with_options(
                    AllowFinalized::Yes,
                    RecordBackoff::Yes,
                    &token,
                ) {
                    extra_checks(t);
                    lock.release(&token);
                }
            }
        };

        // SAFETY: `queue_lock_` is held, so the run queues are stable while we
        // iterate them and the observers only read thread state.
        for t in unsafe { &*self.fair_run_queue() }.iter() {
            observe_fair_thread(t);
        }

        // SAFETY: As above.
        for t in unsafe { &*self.critical_deadline_queue() }.iter() {
            observe_deadline_thread(t);
        }

        // SAFETY: As above.
        for t in unsafe { &*self.deadline_queue() }.iter() {
            observe_deadline_thread(t);
        }

        // SAFETY: `queue_lock_` is held, synchronizing access to `active_thread`.
        let active_thread = unsafe { (*self.state.get()).active_thread };
        assert!(!active_thread.is_null());
        // SAFETY: `active_thread` is non-null and is active on this scheduler, so
        // reading its effective profile discipline under `queue_lock_` is safe (see
        // above).
        let active_discipline = unsafe {
            EffectiveProfile::discipline_raw(
                &raw const (*Thread::scheduler_state_raw(active_thread)).effective_profile,
            )
        };
        if active_discipline == SchedDiscipline::Fair {
            observe_fair_thread(active_thread);
        } else {
            assert!(active_discipline == SchedDiscipline::Deadline);
            observe_deadline_thread(active_thread);
        }
    }

    /// Performs an expensive check of scheduler invariants when the
    /// `scheduler_extra_invariant_validation` build option is enabled, and
    /// nothing otherwise.
    ///
    /// # Safety
    /// See `validate_invariants_unconditional`.
    #[inline]
    pub unsafe fn validate_invariants(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            // SAFETY: Forwarded from the caller.
            unsafe { self.validate_invariants_unconditional() };
        }
    }
}

/// Outcome of [`Scheduler::try_dump_with_active_thread_to`].
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryDumpResult {
    /// Acquired `queue_lock_` and wrote the run queue and active thread diagnostics.
    Dumped,
    /// The calling CPU already held `queue_lock_`, so acquisition failed immediately.
    SelfHeld,
    /// Another CPU (`< PerCpu::processor_count()`) held `queue_lock_` when the wait ended.
    HeldBy(CpuNum),
    /// Acquisition failed without observing a valid holder CPU (for example, `queue_lock_` was
    /// observed unlocked when reading the relaxed holder snapshot).
    HolderUnknown,
}

impl Scheduler {
    /// Dumps the state of the run queue to stdout.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are not disabled or if a `ChainLockTransaction` is already active on
    /// the calling CPU.
    ///
    /// # Safety
    ///
    /// `queue_lock_` must not be held on the calling CPU, and `stdout()` must be initialized.
    #[inline]
    pub unsafe fn dump(&self, queue_state_only: bool) {
        // SAFETY: The caller guarantees `queue_lock_` is not held and `stdout()` is initialized;
        // `stdout()` points to `gStdout`, whose `DLog` write callback defers signaling under the
        // active `ChainLockTransaction` established in `dump_to` without mutating `self`'s run
        // queues, releasing `queue_lock_`, or re-enabling interrupts.
        unsafe { self.dump_to(libc::stdio::stdout(), queue_state_only) };
    }
}

impl Scheduler {
    /// Writes the CPU stats for the given CPU number to `out_stats`, forward
    /// projected to account for idle or normalized busy time elapsed since the
    /// last relevant state change.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cpu_num` is a valid CPU number, that `out_stats`
    /// points to valid memory for a `CpuStats` structure, and that the target CPU's
    /// `queue_lock_` is not already held.
    unsafe fn project_cpu_stats(cpu_num: CpuNum, out_stats: *mut CpuStats) {
        debug_assert!((cpu_num as usize) < PerCpu::processor_count());

        // SAFETY: `cpu_num` is a valid CPU number, so `scheduler_get` and
        // `cpu_stats_get` return valid pointers.
        let (scheduler, percpu_stats_ptr) =
            unsafe { (scheduler_get(cpu_num), cpu_stats_get(cpu_num)) };

        // SAFETY: `scheduler` is valid and `queue_lock_` is not already held.
        let _guard = unsafe { QueueLockIrqSaveGuard::acquire(scheduler) };

        // Some CPU stats values are synchronized by the queue lock, while others are
        // updated via unsynchronized relaxed atomic writes. Copy word-by-word with
        // relaxed atomic loads to avoid formal data races on the unsynchronized
        // members, matching `concurrent::WellDefinedCopyFrom`.
        const WORD_COUNT: usize = {
            assert!(core::mem::size_of::<CpuStats>().is_multiple_of(core::mem::size_of::<u64>()));
            core::mem::size_of::<CpuStats>() / core::mem::size_of::<u64>()
        };
        let src_words = percpu_stats_ptr.cast::<core::sync::atomic::AtomicU64>();
        let dst_words = out_stats.cast::<u64>();
        for i in 0..WORD_COUNT {
            // SAFETY: Both `percpu_stats_ptr` and `out_stats` point to valid,
            // 8-byte-aligned `CpuStats` structs (`17 * 8 == 136` bytes).
            unsafe {
                let val = (*src_words.add(i)).load(core::sync::atomic::Ordering::Relaxed);
                dst_words.add(i).write(val);
            }
        }

        let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
        // SAFETY: `out_stats` was initialized above and is exclusively owned by this call.
        let last_updated_instant = unsafe { (*out_stats).last_updated_instant };
        let duration_since_last_update_ns = now - SchedTime::from_raw(last_updated_instant);
        debug_assert!(
            duration_since_last_update_ns.raw_value() >= 0,
            "now={} last_updated_instant={} duration_since_last_update_ns={}",
            now.raw_value(),
            last_updated_instant,
            duration_since_last_update_ns.raw_value()
        );

        if peek_is_idle(cpu_num) {
            // SAFETY: `out_stats` is valid and exclusively owned by this call.
            unsafe {
                (*out_stats).idle_time += duration_since_last_update_ns.raw_value();
            }
        } else {
            // SAFETY: `scheduler` is valid and its `queue_lock_` is held by `_guard`.
            let rate = unsafe { (*scheduler).processing_rate() };
            let scaled = SchedDuration::from(duration_since_last_update_ns * rate).raw_value();
            // SAFETY: `out_stats` is valid and exclusively owned by this call.
            unsafe {
                (*out_stats).normalized_busy_time += scaled;
            }
        }
    }
}

impl Scheduler {
    /// Writes the diagnostic header for this scheduler's queue state to `output_target`.
    ///
    /// Kept out of line so that its formatting temporaries are not live on the
    /// caller's frame while the run queues are walked under `queue_lock_`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `output_target` must point to a valid `FILE` for
    /// the duration of the call.
    #[inline(never)]
    unsafe fn dump_header(&self, output_target: *mut libc::stdio::FILE) {
        let state = self.state.get();
        let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to the run queues,
        // queued threads' `SchedulerState` fields, and `RustSchedulerState`.
        let (
            variable_now,
            min_weight,
            variable_eligible_time,
            monotonic_eligible_time,
            weight_total,
            min_utilization,
            norm_deadline_util,
            fair_period_raw,
            runnable_task_count,
            total_expected_runtime_raw,
            mono_ref_raw,
            var_ref_raw,
            slope,
        ) = unsafe {
            let variable_now = self.monotonic_to_variable(now);
            let mut min_weight = SchedWeight::from_raw(0);
            let mut variable_eligible_time = SchedTime::max();
            if !(*state).fair_run_queue.is_empty() {
                let root = (*state).fair_run_queue.root_cursor().as_raw_ptr();
                self.assert_in_scheduler(root);
                let root_state = Thread::scheduler_state_raw(root);
                min_weight = core::cmp::min(
                    (*state).active_thread_weight,
                    (*root_state).subtree_invariants.min_weight,
                );

                let front: &Thread = (*state).fair_run_queue.front().unwrap();
                self.assert_in_scheduler(front);
                let front_state = Thread::scheduler_state_raw(front);
                variable_eligible_time = (*front_state).start_time;
            }
            let monotonic_eligible_time = self.variable_to_monotonic(variable_eligible_time);
            let weight_total = (*state).weight_total;
            let min_utilization = if weight_total != SchedWeight::from_raw(0) {
                SchedUtilization::from(min_weight / weight_total)
            } else {
                SchedUtilization::from_raw(0)
            };
            let norm_deadline_util = self.normalized_utilization();
            (
                variable_now,
                min_weight,
                variable_eligible_time,
                monotonic_eligible_time,
                weight_total,
                min_utilization,
                norm_deadline_util,
                (*state).fair_period.raw_value(),
                (*state).runnable_task_count,
                (*state).total_expected_runtime_ns.raw_value(),
                (*state).fair_affine_transform.monotonic_reference_time.raw_value(),
                (*state).fair_affine_transform.variable_reference_time.raw_value(),
                (*state).fair_affine_transform.slope,
            )
        };
        // Fixed-point values are formatted through their `Display` impls so that the
        // formatting buffers live in the formatter's frame rather than here.
        let mut writer = RawFileWriter(output_target);
        let _ = write!(
            writer,
            "\tw_sum={} w_min={} T_v={} count={} ema_sum={}\n\
             \tU_{{c,sum}}={} U_{{v,min}}={}\n\
             \tnow={} vnow={} eligible={} veligible={}\n\
             \tmono_ref={} var_ref={} slope={}\n",
            weight_total,
            min_weight,
            fair_period_raw,
            runnable_task_count,
            total_expected_runtime_raw,
            norm_deadline_util,
            min_utilization,
            now.raw_value(),
            variable_now.raw_value(),
            monotonic_eligible_time.raw_value(),
            variable_eligible_time.raw_value(),
            mono_ref_raw,
            var_ref_raw,
            slope,
        );
    }

    /// Writes a single diagnostic line for `thread` to `output_target`.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with this scheduler,
    /// `output_target` must point to a valid `FILE` for the duration of the call,
    /// and the caller must hold `queue_lock_`.
    unsafe fn dump_thread(
        &self,
        output_target: *mut libc::stdio::FILE,
        thread: *const Thread,
        is_active: bool,
    ) {
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held.
        // We project fields through raw pointers rather than forming `&SchedulerState`
        // or `&EffectiveProfile` because `dirty_flags` and profile inputs may be
        // written concurrently under `thread`'s lock alone.
        let (
            discipline,
            weight,
            raw_start_time,
            raw_finish_time,
            time_slice_ns,
            remaining_time_slice_ns,
            expected_runtime_ns,
            effective_period,
        ) = unsafe {
            let state = Thread::scheduler_state_raw(thread);
            let ep = &raw const (*state).effective_profile;
            let raw_start_time = (*state).start_time;
            let raw_finish_time = (*state).finish_time;
            let time_slice_ns = (*state).time_slice_ns;
            let time_slice_used_ns = (*state).time_slice_used_ns;
            (
                EffectiveProfile::discipline_raw(ep),
                (*ep).weight,
                raw_start_time,
                raw_finish_time,
                time_slice_ns,
                time_slice_ns - time_slice_used_ns,
                (*state).expected_runtime_ns,
                raw_finish_time - raw_start_time,
            )
        };
        // Copied into its own local (not through the tuple above) so the name buffer
        // is materialized once on this frame.
        // SAFETY: `thread` is a valid `Thread`.
        let name = unsafe { thread_name(thread) };
        let prefix = if is_active { "->" } else { "  " };
        let mut writer = RawFileWriter(output_target);
        if discipline == SchedDiscipline::Fair {
            // A fair thread that is the active thread has start and finish
            // times on the monotonic timeline. All fair threads in run queues
            // have start and finish times on the variable timeline. Display all
            // start and finish times on the monotonic timeline for consistent
            // presentation.
            let start_time = if is_active {
                raw_start_time
            } else {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.variable_to_monotonic(raw_start_time) }
            };
            let finish_time = if is_active {
                raw_finish_time
            } else {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.variable_to_monotonic(raw_finish_time) }
            };
            let _ = writeln!(
                writer,
                "\t{} name={} weight={} start={} finish={} ts={} ema={} T_e={}",
                prefix,
                name,
                weight,
                start_time.raw_value(),
                finish_time.raw_value(),
                remaining_time_slice_ns.raw_value(),
                expected_runtime_ns.raw_value(),
                effective_period.raw_value(),
            );
        } else {
            // SAFETY: `thread` is a valid deadline thread associated with this scheduler
            // and `queue_lock_` is held.
            let (deadline, is_critical) = unsafe {
                let state = Thread::scheduler_state_raw(thread);
                let ep = &raw const (*state).effective_profile;
                (EffectiveProfile::deadline_raw(ep), self.is_critical_deadline_thread(thread))
            };
            let critical_str = if is_critical { "critical" } else { "" };
            let _ = writeln!(
                writer,
                "\t{} name={} deadline=({}, {}) start= {} finish= {} ts= {} ema= {} T_e= {} {}",
                prefix,
                name,
                deadline.capacity_ns.raw_value(),
                deadline.deadline_ns.raw_value(),
                raw_start_time.raw_value(),
                raw_finish_time.raw_value(),
                time_slice_ns.raw_value(),
                expected_runtime_ns.raw_value(),
                effective_period.raw_value(),
                critical_str,
            );
        }
    }
}

impl Scheduler {
    /// Dumps the scheduler header and, unless `queue_state_only` is true, the active and queued
    /// threads to `output_target`.
    ///
    /// # Safety
    ///
    /// - The caller must hold `self`'s `queue_lock_` with interrupts disabled.
    /// - `output_target` must satisfy `libc::stdio::FILE::write_raw` (non-null, properly aligned,
    ///   pointing to an initialized `FILE` whose `write` and `ptr` fields experience no concurrent
    ///   writes for the duration of the call), and its `write` callback must be sound to invoke
    ///   with `(ptr, data, len)` while interrupts are disabled and `queue_lock_` is held, without
    ///   mutating or forming conflicting `&mut` aliases to `self`'s `queue_lock_`-guarded state,
    ///   invalidating `active_thread` or queued threads, releasing `queue_lock_`, or re-enabling
    ///   interrupts (for `stdout()` / `DLog`, an active `ChainLockTransaction` on the calling
    ///   CPU).
    unsafe fn dump_to_locked(&self, output_target: *mut libc::stdio::FILE, queue_state_only: bool) {
        // SAFETY: The caller holds `queue_lock_` and guarantees `output_target` is a valid `FILE`
        // whose `write` callback is sound in this locked context.
        unsafe {
            self.dump_header(output_target);
        }

        if !queue_state_only {
            // SAFETY:
            // - The caller holds `queue_lock_`, synchronizing access to `active_thread` and
            //   the three run queues (`critical_deadline_run_queue`, `deadline_run_queue`,
            //   and `fair_run_queue`) and ensuring no `&mut RunQueue` exists during the
            //   iteration.
            // - `self.state.get()` and `&*run_queue`: `self.state` holds initialized
            //   `RunQueue` fields, so `&*run_queue` forms a valid shared reference for
            //   `front_cursor()`.
            // - `assert_in_scheduler` and `dump_thread`: `active_thread` (if non-null) and
            //   each `thread` yielded by `front_cursor()` are valid `Thread`s belonging to
            //   `self`; by caller contract on `output_target`'s `write` callback, neither call
            //   mutates `self`'s run queues, releases `queue_lock_`, or re-enables interrupts.
            unsafe {
                let state = self.state.get();
                let active_thread = (*state).active_thread;
                if !active_thread.is_null() {
                    self.assert_in_scheduler(active_thread);
                    self.dump_thread(output_target, active_thread, true);
                }
                for run_queue in [
                    &raw const (*state).critical_deadline_run_queue,
                    &raw const (*state).deadline_run_queue,
                    &raw const (*state).fair_run_queue,
                ] {
                    let mut cursor = (&*run_queue).front_cursor();
                    while cursor.is_valid() {
                        let thread = cursor.as_raw_ptr();
                        self.assert_in_scheduler(thread);
                        self.dump_thread(output_target, thread, false);
                        cursor.move_next();
                    }
                }
            }
        }
    }

    /// Dumps info about the currently active thread (if any) to `output_target`.
    ///
    /// # Safety
    ///
    /// - The caller must hold `self`'s `queue_lock_` with interrupts disabled.
    /// - `output_target` must satisfy `libc::stdio::FILE::write_raw` (non-null, properly aligned,
    ///   pointing to an initialized `FILE` whose `write` and `ptr` fields experience no concurrent
    ///   writes for the duration of the call), and its `write` callback must be sound to invoke
    ///   with `(ptr, data, len)` while interrupts are disabled and `queue_lock_` is held, without
    ///   mutating or forming conflicting `&mut` aliases to `self`'s `queue_lock_`-guarded state,
    ///   invalidating `active_thread` or queued threads, releasing `queue_lock_`, or re-enabling
    ///   interrupts (for `stdout()` / `DLog`, an active `ChainLockTransaction` on the calling
    ///   CPU).
    unsafe fn dump_active_thread_locked(&self, output_target: *mut libc::stdio::FILE) {
        // SAFETY:
        // - `(*self.state.get()).active_thread`: `queue_lock_` is held, synchronizing reads of
        //   `self.state` and keeping `active_thread` (when non-null) live and valid across the
        //   writes below (by caller contract on `output_target`'s `write` callback).
        // - `assert_in_scheduler`, `Thread::pid_ptr`, `Thread::tid_ptr`, and
        //   `Thread::user_thread_ptr`: `active_thread` is non-null, valid, and belongs to `self`.
        // - `*ut`: `active_thread` is already scheduled, so `set_usermode_thread` + `resume()`
        //   under the thread lock happened-before the relaxed load in `Thread::user_thread_ptr`,
        //   and `Thread::user_thread` holds a strong `RefPtr<ThreadDispatcher>` for `Thread`'s
        //   lifetime (kept live under `queue_lock_`), so `ut` points to a valid `ThreadDispatcher`
        //   and `ProcessDispatcher`.
        // - `RawFileWriter(output_target)`: `output_target` satisfies the caller's `# Safety`
        //   contract.
        unsafe {
            let active_thread = (*self.state.get()).active_thread;
            if !active_thread.is_null() {
                self.assert_in_scheduler(active_thread);
                let mut writer = RawFileWriter(output_target);
                let _ = writeln!(
                    writer,
                    "thread: pid={} tid={}",
                    Thread::pid_ptr(active_thread),
                    Thread::tid_ptr(active_thread),
                );
                let ut = Thread::user_thread_ptr(active_thread);
                if !ut.is_null() {
                    let name = NameArray::<ZX_MAX_NAME_LEN>::from_fill(|name| {
                        let status = (*ut).process().get_name(name);
                        debug_assert!(status.is_ok());
                    });
                    let _ = writeln!(writer, "process: name={}", name);
                }
            }
        }
    }

    /// Dumps the state of the run queue to `output_target`.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are not disabled or if a `ChainLockTransaction` is already active on
    /// the calling CPU.
    ///
    /// # Safety
    ///
    /// `queue_lock_` must not be held on the calling CPU, and `output_target` must satisfy
    /// `libc::stdio::FILE::write_raw` (non-null, properly aligned, pointing to an initialized
    /// `FILE` whose `write` and `ptr` fields experience no concurrent writes for the duration of
    /// the call), with a `write` callback sound to invoke with interrupts disabled, `queue_lock_`
    /// held, and an active `ChainLockTransaction` without mutating or forming conflicting `&mut`
    /// aliases to `self`'s `queue_lock_`-guarded state, invalidating `active_thread` or queued
    /// threads, releasing `queue_lock_`, or re-enabling interrupts.
    unsafe fn dump_to(&self, output_target: *mut libc::stdio::FILE, queue_state_only: bool) {
        // We're about to acquire the `queue_lock` and write some things.
        // Depending on the output target, writing may end up calling `DLog::write`,
        // which may call `Event::Signal`, which may re-enter the Scheduler. If that
        // happens while we're holding the `queue_lock` that would be bad.
        // `DLog::write` has a hack that allows it to defer the Signal operation when
        // there's an active chain lock transaction. So even though we don't *need* a
        // chain lock transaction, we establish one anyway in order to leverage the
        // deferred Signal behavior and avoid a re-entrancy issue.
        //
        // TODO(https://fxbug.dev/331847876): Remove this hack once we have a better
        // solution to scheduler re-entrancy issues.
        ChainLockTransaction::until_done(
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Scheduler::Dump"),
            |_token| {
                let sched = core::ptr::from_ref(self).cast_mut();
                // SAFETY: `self` is valid, `NO_IRQ_SAVE_OPTION` asserted `ints_disabled()` above,
                // and `queue_lock_` is not already held by caller contract.
                let _guard = unsafe { QueueLockGuard::acquire(sched) };
                // SAFETY: `_guard` holds `queue_lock_`, a `ChainLockTransaction` is active, and
                // `output_target` satisfies the caller's `# Safety` contract.
                unsafe { self.dump_to_locked(output_target, queue_state_only) };
                DONE
            },
        );
    }

    /// Dumps the run queue state and active thread info to `output_target` in a single
    /// `queue_lock_` acquisition, waiting at most `timeout` on the boot timeline before giving up.
    /// Always tries once first; if that fails, returns immediately without waiting when the
    /// calling CPU already holds `queue_lock_` or `timeout <= 0`.
    ///
    /// Intended for diagnostic paths such as `lockup_detector`, where the target CPU (or another
    /// wedged CPU) may be hung while holding `queue_lock_`.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are not disabled or if a `ChainLockTransaction` is already active on
    /// the calling CPU.
    ///
    /// # Safety
    ///
    /// `output_target` must satisfy `libc::stdio::FILE::write_raw` (non-null, properly aligned,
    /// pointing to an initialized `FILE` whose `write` and `ptr` fields experience no concurrent
    /// writes for the duration of the call), with a `write` callback sound to invoke with
    /// interrupts disabled, `queue_lock_` held, and an active `ChainLockTransaction` without
    /// mutating or forming conflicting `&mut` aliases to `self`'s `queue_lock_`-guarded state,
    /// invalidating `active_thread` or queued threads, releasing `queue_lock_`, or re-enabling
    /// interrupts.
    ///
    /// # Correctness
    ///
    /// The calling CPU must not hold any *other* scheduler's `queue_lock_` (which would violate
    /// `Scheduler::queue_lock_`'s non-nesting rule). Holding `self`'s own `queue_lock_` is
    /// permitted only to return [`TryDumpResult::SelfHeld`] immediately (e.g., in tests or
    /// bounded self-held checks).
    pub unsafe fn try_dump_with_active_thread_to(
        &self,
        output_target: *mut libc::stdio::FILE,
        timeout: DurationBoot,
    ) -> TryDumpResult {
        // See comment in `dump_to`.
        //
        // TODO(https://fxbug.dev/331847876): Remove this hack once we have a better
        // solution to scheduler re-entrancy issues.
        ChainLockTransaction::until_done(
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Scheduler::TryDump"),
            |_token| {
                let sched = core::ptr::from_ref(self).cast_mut();
                // SAFETY:
                // - `self` is a valid, initialized `Scheduler` with no conflicting `&mut`
                //   aliasing, and remains live for the duration of this call (`_guard` is dropped
                //   before returning).
                // - `NO_IRQ_SAVE_OPTION` unconditionally asserted `ints_disabled()` above, and
                //   interrupts remain disabled until `_guard` drops (`dump_to_locked` and
                //   `dump_active_thread_locked` do not re-enable interrupts or manually release
                //   `queue_lock_`).
                let _guard = match unsafe {
                    QueueLockGuard::try_acquire_with_timeout(sched, timeout, ksync::source_tag!())
                } {
                    Ok(guard) => guard,
                    Err(QueueLockBusy::SelfHeld) => {
                        return TransactionResult::Value(TryDumpResult::SelfHeld);
                    }
                    Err(QueueLockBusy::HeldBy(holder)) => {
                        return TransactionResult::Value(TryDumpResult::HeldBy(holder));
                    }
                    Err(QueueLockBusy::HolderUnknown) => {
                        return TransactionResult::Value(TryDumpResult::HolderUnknown);
                    }
                };
                // SAFETY: `_guard` holds `queue_lock_` with interrupts disabled, a
                // `ChainLockTransaction` is active on this CPU, and `output_target` satisfies the
                // caller's `# Safety` contract.
                unsafe {
                    self.dump_to_locked(output_target, false);
                    self.dump_active_thread_locked(output_target);
                }
                TransactionResult::Value(TryDumpResult::Dumped)
            },
        )
    }
}
