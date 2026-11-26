// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Thread-safe rate limiter for periodic actions.

use crate::platform_rs::timer::{InstantMono, current_mono_time};
use core::sync::atomic::{AtomicI64, Ordering};
use zx_types::{zx_duration_mono_t, zx_instant_mono_t};

/// An `EventLimiter` allows an action to only be taken every `DURATION` nanoseconds in a
/// thread-safe manner.
///
/// Use as follows:
///
/// ```ignore
/// static LIMITER: EventLimiter<{ DurationMono::from_seconds(1).into_nanos() }> =
///     EventLimiter::new();
/// while ... {
///     if LIMITER.ready() {
///         kprintln!("...");
///     }
///     // ...
/// }
/// ```
#[repr(transparent)]
pub struct EventLimiter<const DURATION: zx_duration_mono_t> {
    last_event: AtomicI64,
}

impl<const DURATION: zx_duration_mono_t> EventLimiter<DURATION> {
    /// Creates a new `EventLimiter` with no prior event recorded.
    pub const fn new() -> Self {
        Self { last_event: AtomicI64::new(0) }
    }

    /// Returns `true` if at least `DURATION` nanoseconds have elapsed since the last ready event
    /// and this caller won the race to record the new timestamp.
    pub fn ready(&self) -> bool {
        self.ready_at(current_mono_time())
    }

    /// Evaluates [`EventLimiter::ready`] at an explicit monotonic timestamp `now`.
    #[inline]
    fn ready_at(&self, now: InstantMono) -> bool {
        let now: zx_instant_mono_t = now.into_nanos();

        // If we have recently taken action, we don't need to do it again.
        let last_event = self.last_event.load(Ordering::Relaxed);
        if last_event != 0 && now < last_event.saturating_add(DURATION) {
            return false;
        }

        // Otherwise, record that we have acted. If we race with another thread, assume it has
        // taken action and we don't need to.
        self.last_event
            .compare_exchange(last_event, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

impl<const DURATION: zx_duration_mono_t> Default for EventLimiter<DURATION> {
    fn default() -> Self {
        Self::new()
    }
}

/// Unit tests for [`EventLimiter`].
#[cfg(ktest)]
#[unittest::suite(name = "event_limiter_rust")]
mod tests {
    use super::EventLimiter;
    use crate::kernel::thread::sleep_relative;
    use crate::platform_rs::timer::{DurationMono, InstantMono};
    use unittest::{expect_false, expect_ok, expect_true};
    use zx_types::zx_duration_mono_t;

    /// Verifies that a zero-duration `EventLimiter` is always ready.
    #[test]
    fn zero_duration_always_ready() {
        let limiter: EventLimiter<0> = EventLimiter::new();
        expect_true!(limiter.ready_at(InstantMono::from_nanos(100)));
        expect_true!(limiter.ready_at(InstantMono::from_nanos(100)));
        expect_true!(limiter.ready_at(InstantMono::from_nanos(101)));

        let real_clock_limiter: EventLimiter<0> = EventLimiter::new();
        expect_true!(real_clock_limiter.ready());
        expect_true!(real_clock_limiter.ready());
        expect_true!(real_clock_limiter.ready());
    }

    /// Verifies exact throttling, expiry, and saturating-addition boundaries.
    #[test]
    fn ready_at_boundaries() {
        const DURATION: zx_duration_mono_t = 1_000;

        // First call is always ready, even when `now < DURATION`.
        let limiter: EventLimiter<DURATION> = EventLimiter::new();
        expect_true!(limiter.ready_at(InstantMono::from_nanos(500)));

        // Throttled for the entire `[last, last + DURATION)` interval.
        expect_false!(limiter.ready_at(InstantMono::from_nanos(500)));
        expect_false!(limiter.ready_at(InstantMono::from_nanos(1_000)));
        expect_false!(limiter.ready_at(InstantMono::from_nanos(1_499)));

        // Ready again at the exact boundary `last + DURATION`, which becomes the new baseline.
        expect_true!(limiter.ready_at(InstantMono::from_nanos(1_500)));
        expect_false!(limiter.ready_at(InstantMono::from_nanos(2_499)));
        expect_true!(limiter.ready_at(InstantMono::from_nanos(2_500)));

        // Calling past the boundary sets the next baseline to `now`, not the prior deadline.
        expect_true!(limiter.ready_at(InstantMono::from_nanos(3_750)));
        expect_false!(limiter.ready_at(InstantMono::from_nanos(4_749)));
        expect_true!(limiter.ready_at(InstantMono::from_nanos(4_750)));

        // Overflow in `last_event + DURATION` stays throttled rather than wrapping.
        let saturating: EventLimiter<DURATION> = EventLimiter::new();
        expect_true!(saturating.ready_at(InstantMono::from_nanos(i64::MAX - 500)));
        expect_false!(saturating.ready_at(InstantMono::from_nanos(i64::MAX - 1)));

        let infinite: EventLimiter<{ DurationMono::INFINITE.into_nanos() }> =
            EventLimiter::default();
        expect_true!(infinite.ready_at(InstantMono::from_nanos(1)));
        expect_false!(infinite.ready_at(InstantMono::from_nanos(i64::MAX - 1)));
    }

    /// Verifies that `ready()` uses the monotonic clock to throttle and then expire.
    #[test]
    fn throttles_until_duration_elapses() {
        let long_limiter: EventLimiter<{ DurationMono::INFINITE.into_nanos() }> =
            EventLimiter::default();
        expect_true!(long_limiter.ready());
        expect_false!(long_limiter.ready());

        // Do not assert throttling on a short real-clock window, since timer interrupts or
        // emulator jitter can advance the monotonic clock past `DURATION` between two calls.
        let short_limiter: EventLimiter<{ DurationMono::from_millis(1).into_nanos() }> =
            EventLimiter::new();
        expect_true!(short_limiter.ready());
        expect_ok!(sleep_relative(DurationMono::from_millis(2)));
        expect_true!(short_limiter.ready());
    }
}
