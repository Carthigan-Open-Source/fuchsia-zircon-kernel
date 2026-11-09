// Copyright 2020 The Fuchsia Authors
// Copyright 2021 The Fuchsia Authors
// Copyright (c) 2008-2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Types and utilities for efficiently accumulating and aggregating task runtime stats.
//!
//! Runtime stats are maintained at three levels: thread, process, and job. Threads maintain and
//! update their runtime stats as threads change state. Terminating threads roll up to their owning
//! process, and terminating processes roll up to their owning job, however queries of process and
//! job stats require summing all of the currently running thread stats with the rolled up stats
//! for terminated threads.
//!
//! Per-thread stats are maintained by the C++ `ThreadRuntimeStats`, which provides a sequence
//! locked snapshot of the runtime stats with an affordance to compensate for unaccounted
//! run-time/queue-time when a thread is in a runnable state (i.e. ready or running).

use core::ffi::c_void;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::ops;

use affine::{Ratio, Round};
use object_constants_rs as object_constants;
use zx_types::{zx_duration_mono_ticks_t, zx_info_task_runtime_t, zx_instant_mono_ticks_t};

use super::scheduler_state::ThreadStateKind;
use crate::platform_rs::timer::timer_get_ticks_to_time_ratio;

/// Runtime stats of a thread, process, or job.
///
/// Not safe for concurrent use by multiple threads.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskRuntimeStats {
    /// The total duration (in ticks) spent running on a CPU.
    pub cpu_ticks: zx_duration_mono_ticks_t,

    /// The total duration (in ticks) spent ready to start running.
    pub queue_ticks: zx_duration_mono_ticks_t,

    /// The total duration (in ticks) spent handling page faults.
    pub page_fault_ticks: zx_duration_mono_ticks_t,

    /// The total duration (in ticks) spent contended on kernel locks.
    pub lock_contention_ticks: zx_duration_mono_ticks_t,
}

zr::static_assert_size_and_align!(TaskRuntimeStats, 32, 8);
zr::static_assert!(offset_of!(TaskRuntimeStats, cpu_ticks) == 0);
zr::static_assert!(offset_of!(TaskRuntimeStats, queue_ticks) == 8);
zr::static_assert!(offset_of!(TaskRuntimeStats, page_fault_ticks) == 16);
zr::static_assert!(offset_of!(TaskRuntimeStats, lock_contention_ticks) == 24);

impl ops::AddAssign<&TaskRuntimeStats> for TaskRuntimeStats {
    /// Adds another `TaskRuntimeStats` to this one, saturating each tick count at
    /// `ZX_TIME_INFINITE` / `ZX_TIME_INFINITE_PAST` on overflow (`zx_ticks_add_ticks`).
    fn add_assign(&mut self, other: &TaskRuntimeStats) {
        self.cpu_ticks = self.cpu_ticks.saturating_add(other.cpu_ticks);
        self.queue_ticks = self.queue_ticks.saturating_add(other.queue_ticks);
        self.page_fault_ticks = self.page_fault_ticks.saturating_add(other.page_fault_ticks);
        self.lock_contention_ticks =
            self.lock_contention_ticks.saturating_add(other.lock_contention_ticks);
    }
}

impl ops::AddAssign<TaskRuntimeStats> for TaskRuntimeStats {
    fn add_assign(&mut self, other: TaskRuntimeStats) {
        *self += &other;
    }
}

/// Conversion to [`zx_info_task_runtime_t`], scaling each tick count to nanoseconds.
impl From<TaskRuntimeStats> for zx_info_task_runtime_t {
    #[inline]
    fn from(stats: TaskRuntimeStats) -> Self {
        let ticks_to_time: Ratio = timer_get_ticks_to_time_ratio();
        Self {
            cpu_time: ticks_to_time.scale::<{ Round::DOWN }>(stats.cpu_ticks),
            queue_time: ticks_to_time.scale::<{ Round::DOWN }>(stats.queue_ticks),
            page_fault_time: ticks_to_time.scale::<{ Round::DOWN }>(stats.page_fault_ticks),
            lock_contention_time: ticks_to_time
                .scale::<{ Round::DOWN }>(stats.lock_contention_ticks),
        }
    }
}

/// Converts `stats` into a `zx_info_task_runtime_t` written to `out`.
///
/// # Safety
///
/// `stats` must be a valid reference, and `out` must point to valid writable storage for a
/// `zx_info_task_runtime_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_task_runtime_stats_to_info(
    stats: &TaskRuntimeStats,
    out: *mut zx_info_task_runtime_t,
) {
    let info = zx_info_task_runtime_t::from(*stats);
    // SAFETY: Caller guarantees `out` points to valid writable storage for a
    // `zx_info_task_runtime_t`.
    unsafe {
        out.write(info);
    }
}

/// Sequence-locked per-thread scheduling state snapshot (`ThreadRuntimeStats::ThreadStats`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadStats {
    /// Accumulated ticks spent in `ThreadStateKind::Running`.
    pub total_running_ticks: zx_duration_mono_ticks_t,
    /// Accumulated ticks spent in `ThreadStateKind::Ready`.
    pub total_ready_ticks: zx_duration_mono_ticks_t,
    /// Timestamp (in ticks) when the thread entered `current_state`.
    pub state_change_ticks: zx_duration_mono_ticks_t,
    /// Current scheduling state of the thread.
    pub current_state: ThreadStateKind,
}

zr::static_assert!(size_of::<ThreadStats>() == 32);
zr::static_assert!(align_of::<ThreadStats>() == 8);
zr::static_assert!(offset_of!(ThreadStats, total_running_ticks) == 0);
zr::static_assert!(offset_of!(ThreadStats, total_ready_ticks) == 8);
zr::static_assert!(offset_of!(ThreadStats, state_change_ticks) == 16);
zr::static_assert!(offset_of!(ThreadStats, current_state) == 24);

/// Coherent snapshot returned by [`ThreadRuntimeStatsStorage::read`]
/// (`ThreadRuntimeStats::ReadResult`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadResult {
    /// Snapshot of the thread's runtime state.
    pub stats: ThreadStats,
    /// Synchronized monotonic ticks sampled inside the seqlock read transaction.
    pub now: zx_instant_mono_ticks_t,
}

zr::static_assert!(size_of::<ReadResult>() == 40);
zr::static_assert!(align_of::<ReadResult>() == 8);
zr::static_assert!(offset_of!(ReadResult, stats) == 0);
zr::static_assert!(offset_of!(ReadResult, now) == 32);

unsafe extern "C" {
    /// Initializes the given opaque `ThreadRuntimeStats` storage.
    ///
    /// # Safety
    ///
    /// `storage` must point to suitably aligned and sized uninitialized storage for
    /// `ThreadRuntimeStats`.
    fn cpp_thread_runtime_stats_init(storage: *mut c_void);

    /// Updates the thread runtime stats with the new thread state (`NoIrqSave`).
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`, and interrupts must be
    /// disabled.
    fn cpp_thread_runtime_stats_update(storage: *mut c_void, new_state: ThreadStateKind);

    /// Updates the thread runtime stats with the new thread state (`IrqSave`).
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`.
    fn cpp_thread_runtime_stats_update_irq_save(storage: *mut c_void, new_state: ThreadStateKind);

    /// Adds page fault ticks to runtime stats.
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`.
    fn cpp_thread_runtime_stats_add_page_fault_ticks(
        storage: *mut c_void,
        ticks: zx_duration_mono_ticks_t,
    );

    /// Adds lock contention ticks to runtime stats.
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`.
    fn cpp_thread_runtime_stats_add_lock_contention_ticks(
        storage: *mut c_void,
        ticks: zx_duration_mono_ticks_t,
    );

    /// Reads a coherent snapshot of the `ThreadStats` state.
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`, and `out_result` must point to
    /// valid uninitialized memory for `ReadResult`.
    fn cpp_thread_runtime_stats_read(
        storage: *const c_void,
        out_result: *mut MaybeUninit<ReadResult>,
    );

    /// Gets compensated runtime stats in ticks.
    ///
    /// # Safety
    ///
    /// `storage` must point to an initialized `ThreadRuntimeStats`, and `out_stats` must point to
    /// valid uninitialized memory for `TaskRuntimeStats`.
    fn cpp_thread_runtime_stats_get_compensated_ticks(
        storage: *const c_void,
        out_stats: *mut MaybeUninit<TaskRuntimeStats>,
    );
}

zr::define_opaque_storage_ffi! {
    /// Opaque storage wrapper for `ThreadRuntimeStats`.
    pub struct ThreadRuntimeStatsStorage(
        object_constants::kThreadRuntimeStatsStorageSize,
        object_constants::kThreadRuntimeStatsStorageAlign,
        8,
        cpp_thread_runtime_stats_init,
    );
}

impl ThreadRuntimeStatsStorage {
    /// Returns an in-place pin-initializer for a default `ThreadRuntimeStats`.
    pub fn new() -> impl pin_init::PinInit<Self> {
        // SAFETY: `PinInit` guarantees the destination slot is valid and properly aligned for
        // `ThreadRuntimeStats`.
        unsafe { Self::init() }
    }

    /// Updates the `ThreadStats` state with the given thread state (`NoIrqSave`).
    ///
    /// # Safety
    ///
    /// Interrupts must be disabled.
    #[inline]
    pub unsafe fn update(&self, new_state: ThreadStateKind) {
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime, and the
        // caller guarantees interrupts are disabled, which the shim asserts.
        unsafe {
            cpp_thread_runtime_stats_update(self.as_void_ptr(), new_state);
        }
    }

    /// Updates the `ThreadStats` state with `IrqSave` seqlock synchronization.
    #[inline]
    pub fn update_irq_save(&self, new_state: ThreadStateKind) {
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime.
        unsafe {
            cpp_thread_runtime_stats_update_irq_save(self.as_void_ptr(), new_state);
        }
    }

    /// Updates the page fault ticks with the given delta. These values do not require relative
    /// coherence with other state.
    #[inline]
    pub fn add_page_fault_ticks(&self, delta: zx_duration_mono_ticks_t) {
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime.
        unsafe {
            cpp_thread_runtime_stats_add_page_fault_ticks(self.as_void_ptr(), delta);
        }
    }

    /// Updates the lock contention ticks with the given delta. These values do not require
    /// relative coherence with other state.
    #[inline]
    pub fn add_lock_contention_ticks(&self, delta: zx_duration_mono_ticks_t) {
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime.
        unsafe {
            cpp_thread_runtime_stats_add_lock_contention_ticks(self.as_void_ptr(), delta);
        }
    }

    /// Returns a coherent snapshot of the `ThreadStats` state.
    #[inline]
    pub fn read(&self) -> ReadResult {
        let mut out = MaybeUninit::<ReadResult>::uninit();
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime, and `out` is
        // valid uninitialized storage that the callee fills in.
        unsafe {
            cpp_thread_runtime_stats_read(self.as_void_ptr().cast_const(), &raw mut out);
            out.assume_init()
        }
    }

    /// Returns the instantaneous runtime stats for the thread, including the time the thread has
    /// spent in its current state (if that state is either `Ready` or `Running`).
    #[inline]
    pub fn get_compensated_task_runtime_stats(&self) -> TaskRuntimeStats {
        let mut stats = MaybeUninit::<TaskRuntimeStats>::uninit();
        // SAFETY: `self` holds an initialized `ThreadRuntimeStats` for its lifetime, and `stats`
        // is valid uninitialized storage that the callee fills in.
        unsafe {
            cpp_thread_runtime_stats_get_compensated_ticks(
                self.as_void_ptr().cast_const(),
                &raw mut stats,
            );
            stats.assume_init()
        }
    }
}

/// In-tree kernel unit tests for `TaskRuntimeStats`.
#[cfg(ktest)]
#[unittest::suite(name = "task_runtime_stats_rust")]
mod tests {
    use super::TaskRuntimeStats;
    use unittest::expect_eq;
    use zx_types::{ZX_TIME_INFINITE, ZX_TIME_INFINITE_PAST};

    /// Accumulation adds each field independently and saturates instead of wrapping.
    #[test]
    fn test_add_assign_accumulates_and_saturates() {
        let mut stats = TaskRuntimeStats {
            cpu_ticks: 1,
            queue_ticks: 2,
            page_fault_ticks: 3,
            lock_contention_ticks: 4,
        };
        stats += TaskRuntimeStats {
            cpu_ticks: 10,
            queue_ticks: 20,
            page_fault_ticks: 30,
            lock_contention_ticks: 40,
        };
        expect_eq!(stats.cpu_ticks, 11);
        expect_eq!(stats.queue_ticks, 22);
        expect_eq!(stats.page_fault_ticks, 33);
        expect_eq!(stats.lock_contention_ticks, 44);

        // Positive overflow pins at ZX_TIME_INFINITE, negative overflow at ZX_TIME_INFINITE_PAST,
        // and fields that do not overflow are unaffected.
        stats += TaskRuntimeStats {
            cpu_ticks: ZX_TIME_INFINITE,
            queue_ticks: 0,
            page_fault_ticks: ZX_TIME_INFINITE_PAST,
            lock_contention_ticks: 0,
        };
        expect_eq!(stats.cpu_ticks, ZX_TIME_INFINITE);
        expect_eq!(stats.queue_ticks, 22);
        expect_eq!(stats.page_fault_ticks, ZX_TIME_INFINITE_PAST + 33);
        expect_eq!(stats.lock_contention_ticks, 44);
        stats += TaskRuntimeStats { page_fault_ticks: -34, ..TaskRuntimeStats::default() };
        expect_eq!(stats.page_fault_ticks, ZX_TIME_INFINITE_PAST);
    }

    /// Conversion to `zx_info_task_runtime_t` maps zero ticks to zero and keeps fields apart.
    #[test]
    fn test_into_info_zero_and_field_mapping() {
        let info: zx_types::zx_info_task_runtime_t = TaskRuntimeStats::default().into();
        expect_eq!(info.cpu_time, 0);
        expect_eq!(info.queue_time, 0);
        expect_eq!(info.page_fault_time, 0);
        expect_eq!(info.lock_contention_time, 0);

        // Only the cpu field is populated, so only cpu_time may be non-zero afterwards.
        let info: zx_types::zx_info_task_runtime_t =
            TaskRuntimeStats { cpu_ticks: 1 << 20, ..TaskRuntimeStats::default() }.into();
        expect_eq!(info.queue_time, 0);
        expect_eq!(info.page_fault_time, 0);
        expect_eq!(info.lock_contention_time, 0);
        unittest::expect_true!(info.cpu_time > 0);
    }
}
