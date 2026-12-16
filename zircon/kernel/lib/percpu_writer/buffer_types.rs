// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Dropped-record tracking and FXT event layout types for `percpu_writer`.

use core::mem::{align_of, size_of};

#[cfg(ktest)]
use zerocopy::FromBytes;
use zerocopy::{Immutable, IntoBytes, KnownLayout};
use zx_types::zx_instant_boot_ticks_t;

/// Tracks the duration, count, and byte size of trace records dropped while a per-CPU buffer is
/// full.
///
/// These statistics are emitted to the trace buffer as a [`DroppedRecordDurationEvent`] as soon as
/// space becomes available, at which point the fields are reset.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct DroppedRecordStats {
    /// Boot-ticks timestamp of the first dropped record in the current run.
    pub(super) first_dropped: zx_instant_boot_ticks_t,
    /// Boot-ticks timestamp of the most recent dropped record in the current run.
    pub(super) last_dropped: zx_instant_boot_ticks_t,
    /// Number of records dropped in the current run (stored as `u32` so it fits inline in a single
    /// 64-bit FXT argument word). Saturated on overflow so `num_dropped != 0` always indicates at
    /// least one dropped record since the last reset.
    pub(super) num_dropped: u32,
    /// Total bytes dropped in the current run (stored as `u32` so it fits inline in a single
    /// 64-bit FXT argument word).
    pub(super) bytes_dropped: u32,
}

zr::static_assert!(size_of::<DroppedRecordStats>() == 24);
zr::static_assert!(align_of::<DroppedRecordStats>() == 8);

impl DroppedRecordStats {
    /// Creates a zero-initialized `DroppedRecordStats`.
    #[inline]
    pub(super) const fn new() -> Self {
        Self { first_dropped: 0, last_dropped: 0, num_dropped: 0, bytes_dropped: 0 }
    }

    /// Resets the dropped record statistics to their initial values.
    #[inline]
    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }

    /// Records a dropped trace record of `size` bytes at timestamp `now`.
    #[inline]
    pub(super) fn track(&mut self, now: zx_instant_boot_ticks_t, size: u32) {
        if !self.has_dropped() {
            self.first_dropped = now;
        }
        self.last_dropped = now;
        self.num_dropped = self.num_dropped.saturating_add(1);
        self.bytes_dropped = self.bytes_dropped.saturating_add(size);
    }

    /// Returns true if any records have been dropped since the last reset.
    #[inline]
    pub(super) const fn has_dropped(&self) -> bool {
        self.num_dropped != 0
    }
}

/// Binary layout of the FXT duration complete event emitted for dropped-record statistics.
///
/// Serialization is performed manually into an [`spsc_buffer::Reservation`] matching
/// `/docs/reference/tracing/trace-format.md#event-record` to avoid re-entering
/// [`Buffer::reserve`](super::Buffer::reserve) when space recovers.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, IntoBytes, Immutable, KnownLayout)]
#[cfg_attr(ktest, derive(FromBytes))]
pub struct DroppedRecordDurationEvent {
    /// FXT event record header (`EventType::DurationComplete`, 2 arguments, inline thread).
    pub header: u64,
    /// Start timestamp (`first_dropped` boot ticks).
    pub start: zx_instant_boot_ticks_t,
    /// Inline process KOID for the owning CPU context.
    pub process_id: u64,
    /// Inline thread KOID for the owning CPU context.
    pub thread_id: u64,
    /// First 64-bit inline `Uint32` FXT argument (`"num_records"`).
    pub num_dropped_arg: u64,
    /// Second 64-bit inline `Uint32` FXT argument (`"num_bytes"`).
    pub bytes_dropped_arg: u64,
    /// End timestamp (`last_dropped` boot ticks).
    pub end: zx_instant_boot_ticks_t,
}

zr::static_assert!(size_of::<DroppedRecordDurationEvent>() == 56);
zr::static_assert!(align_of::<DroppedRecordDurationEvent>() == 8);
