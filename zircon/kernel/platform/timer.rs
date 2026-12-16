// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/581987928): Remove `#![coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#![coverage(off)]

use core::cell::UnsafeCell;
use core::ops;
use core::sync::atomic::{AtomicI64, Ordering};

use crate::arch_rs::MAX_CACHE_LINE;
use crate::kernel::align::cpu_align_exclusive;
use affine::{Ratio, Round};
use debug::kernel_oops;
use kprint::kprintln;
use zx_types::{ZX_TIME_INFINITE, ZX_TIME_INFINITE_PAST, zx_ticks_t};

#[inline]
pub const fn zx_nsec(n: i64) -> i64 {
    n
}

#[inline]
pub const fn zx_usec(n: i64) -> i64 {
    n.saturating_mul(1_000)
}

#[inline]
pub const fn zx_msec(n: i64) -> i64 {
    n.saturating_mul(1_000_000)
}

#[inline]
pub const fn zx_sec(n: i64) -> i64 {
    n.saturating_mul(1_000_000_000)
}

#[inline]
pub const fn zx_min(n: i64) -> i64 {
    n.saturating_mul(60_000_000_000)
}

#[inline]
pub const fn zx_hour(n: i64) -> i64 {
    n.saturating_mul(3_600_000_000_000)
}

/// Monotonic timeline instant in nanoseconds.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantMono(pub i64);

impl core::ops::Add<i64> for InstantMono {
    type Output = Self;

    #[inline]
    fn add(self, rhs: i64) -> Self {
        Self(self.0.saturating_add(rhs))
    }
}

impl core::ops::Add<DurationMono> for InstantMono {
    type Output = Self;

    #[inline]
    fn add(self, rhs: DurationMono) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl core::ops::Sub<DurationMono> for InstantMono {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: DurationMono) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl core::ops::Sub<InstantMono> for InstantMono {
    type Output = DurationMono;

    #[inline]
    fn sub(self, rhs: InstantMono) -> DurationMono {
        DurationMono(self.0.saturating_sub(rhs.0))
    }
}

impl InstantMono {
    pub const ZERO: Self = Self(0);
    pub const INFINITE: Self = Self(ZX_TIME_INFINITE);
    pub const INFINITE_PAST: Self = Self(ZX_TIME_INFINITE_PAST);

    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    pub const fn into_nanos(self) -> i64 {
        self.0
    }
}

/// Monotonic timeline instant in ticks.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantMonoTicks(pub i64);

/// Boot timeline instant in nanoseconds.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantBoot(pub i64);

impl ops::Sub<InstantBoot> for InstantBoot {
    type Output = DurationBoot;

    #[inline]
    fn sub(self, rhs: InstantBoot) -> DurationBoot {
        DurationBoot(self.0.saturating_sub(rhs.0))
    }
}

/// Boot timeline instant in ticks.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantBootTicks(pub i64);

/// Monotonic timeline duration in nanoseconds.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurationMono(pub i64);

impl core::ops::Add<DurationMono> for DurationMono {
    type Output = Self;

    #[inline]
    fn add(self, rhs: DurationMono) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl core::ops::Sub<DurationMono> for DurationMono {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: DurationMono) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl core::ops::Mul<i64> for DurationMono {
    type Output = Self;

    #[inline]
    fn mul(self, rhs: i64) -> Self {
        Self(self.0.saturating_mul(rhs))
    }
}

impl DurationMono {
    pub const ZERO: Self = Self(0);
    pub const INFINITE: Self = Self(ZX_TIME_INFINITE);
    pub const INFINITE_PAST: Self = Self(ZX_TIME_INFINITE_PAST);

    /// Returns the number of nanoseconds contained by this `Duration`.
    pub const fn into_nanos(self) -> i64 {
        self.0
    }

    /// Returns the total number of whole microseconds contained by this `Duration`.
    pub const fn into_micros(self) -> i64 {
        self.0 / 1_000
    }

    /// Returns the total number of whole milliseconds contained by this `Duration`.
    pub const fn into_millis(self) -> i64 {
        self.into_micros() / 1_000
    }

    /// Returns the total number of whole seconds contained by this `Duration`.
    pub const fn into_seconds(self) -> i64 {
        self.into_millis() / 1_000
    }

    /// Returns the duration as a floating-point value in seconds.
    pub fn into_seconds_f64(self) -> f64 {
        self.into_nanos() as f64 / 1_000_000_000f64
    }

    /// Returns the total number of whole minutes contained by this `Duration`.
    pub const fn into_minutes(self) -> i64 {
        self.into_seconds() / 60
    }

    /// Returns the total number of whole hours contained by this `Duration`.
    pub const fn into_hours(self) -> i64 {
        self.into_minutes() / 60
    }

    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    pub const fn from_micros(micros: i64) -> Self {
        Self(micros.saturating_mul(1_000))
    }

    pub const fn from_millis(millis: i64) -> Self {
        Self::from_micros(millis.saturating_mul(1_000))
    }

    pub const fn from_seconds(secs: i64) -> Self {
        Self::from_millis(secs.saturating_mul(1_000))
    }

    pub const fn from_minutes(min: i64) -> Self {
        Self::from_seconds(min.saturating_mul(60))
    }

    pub const fn from_hours(hours: i64) -> Self {
        Self::from_minutes(hours.saturating_mul(60))
    }
}

/// Monotonic timeline duration in ticks.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurationMonoTicks(pub i64);

/// Boot timeline duration in nanoseconds.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurationBoot(pub i64);

/// Boot timeline duration in ticks.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurationBootTicks(pub i64);

// TODO(https://fxbug.dev/319935985): Not all locations are migrated to using specific timeline
// types, and some types (such as Deadline) are dangerously allowed to be instantiated on different
// timelines without capturing it in the type. For the moment we allow such behavior with these
// explicitly untyped types.

/// Instant in nanoseconds on an unknown timeline.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantUnknown(pub i64);

impl From<InstantMono> for InstantUnknown {
    #[inline]
    fn from(val: InstantMono) -> Self {
        Self(val.0)
    }
}

impl From<InstantBoot> for InstantUnknown {
    #[inline]
    fn from(val: InstantBoot) -> Self {
        Self(val.0)
    }
}

impl core::ops::Sub<InstantUnknown> for InstantUnknown {
    type Output = DurationUnknown;

    /// Saturating difference between two instants, matching `zx_time_sub_time`.
    #[inline]
    fn sub(self, rhs: InstantUnknown) -> DurationUnknown {
        DurationUnknown(self.0.saturating_sub(rhs.0))
    }
}

/// Duration in nanoseconds on an unknown timeline.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurationUnknown(pub i64);

impl From<DurationMono> for DurationUnknown {
    #[inline]
    fn from(val: DurationMono) -> Self {
        Self(val.0)
    }
}

impl From<DurationBoot> for DurationUnknown {
    #[inline]
    fn from(val: DurationBoot) -> Self {
        Self(val.0)
    }
}

/// CurrentTicksObservation contains a coherent read of the current ticks on both the monotonic and
/// boot timeline.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CurrentTicksObservation {
    pub mono_now: i64,
    pub boot_now: i64,
}

/// Monotonic and boot time representing the same instant in both timelines.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct InstantMonoAndBootTime {
    pub mono_time: InstantMono,
    pub boot_time: InstantBoot,
}

zr::static_assert_size_and_align!(InstantMonoAndBootTime, 16, 8);
zr::static_assert!(core::mem::offset_of!(InstantMonoAndBootTime, mono_time) == 0);
zr::static_assert!(core::mem::offset_of!(InstantMonoAndBootTime, boot_time) == 8);

/// Monotonic time and boot ticks representing same instant in both timelines.
/// This is primarily useful for lining up samples of monotonic time with
/// corresponding trace events, which use boot ticks, so that computed and
/// visualized intervals are accurate.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct InstantMonoTimeAndBootTicks {
    pub mono_time: InstantMono,
    pub boot_ticks: InstantBootTicks,
}

zr::static_assert_size_and_align!(InstantMonoTimeAndBootTicks, 16, 8);
zr::static_assert!(core::mem::offset_of!(InstantMonoTimeAndBootTicks, mono_time) == 0);
zr::static_assert!(core::mem::offset_of!(InstantMonoTimeAndBootTicks, boot_ticks) == 8);

// TODO(https://fxbug.dev/540178114): Consolidate `BootInitCell` with `BootStatic`,
// `BootGlobal`, and `BootCell` into a shared `zr` type.
/// Static storage initialized to a default value at compile time, mutated at
/// most once during single-CPU boot in [`timer_set_ticks_to_time_ratio`] with
/// interrupts disabled before secondary CPUs are started, and read-only
/// thereafter.
///
/// Static default initialization is used instead of `LazyInit` because early
/// boot logging (`printf` / `dprintf!`) calls [`current_boot_time`] before
/// [`timer_set_ticks_to_time_ratio`] is invoked, requiring
/// `TimerGlobals::ticks_to_time` to start with a valid `1:1` ratio
/// (`Ratio::const_default()`).
#[repr(transparent)]
struct BootInitCell<T>(UnsafeCell<T>);

impl<T> BootInitCell<T> {
    const fn new(val: T) -> Self {
        Self(UnsafeCell::new(val))
    }

    #[inline]
    const fn as_ptr(&self) -> *mut T {
        self.0.get()
    }
}

// SAFETY: `BootInitCell<T>` is module-private and `as_ptr` only returns a raw pointer without
// dereferencing it, so safe code cannot perform unsynchronized reads or writes through
// `&BootInitCell<T>`. Every dereference in this module is either the single-CPU boot-time write
// (with interrupts disabled before secondary CPUs start) or a by-value read that cannot execute
// concurrently with that write. `T: Send + Sync` permits values written on the boot CPU to be
// moved/copied and shared across CPUs.
unsafe impl<T: Send + Sync> Sync for BootInitCell<T> {}

/// Read-mostly global timer state grouped into a single exclusive cache line.
///
/// Grouping these fields in `.data.cpu_align_exclusive` prevents cross-CPU false sharing with
/// unrelated write-heavy locks or allocators in `.data`/`.bss` and allows architectures with
/// PC-relative addressing to share a single base register when reading multiple timer fields.
#[repr(C)]
struct TimerGlobals {
    /// A modifier that converts a raw ticks counter value to a point on the monotonic ticks
    /// timeline. This modifier has three different modes of operation:
    ///
    /// 1. If the value is `ZX_TIME_INFINITE_PAST`, then the modifier is being updated and all
    ///    attempts to read it should be retried.
    /// 2. If the value is positive (`> 0`), the monotonic clock is paused and this variable
    ///    contains the value of the clock when it was paused.
    /// 3. If the value is non-positive (`<= 0`), the monotonic clock is ticking and this variable
    ///    contains the offset between the monotonic ticks and the raw ticks counter.
    mono_ticks_modifier: AtomicI64,

    /// Offset between the raw ticks counter and the boot ticks timeline.
    boot_ticks_offset: AtomicI64,

    /// The ratio that defines the relationship between the system's tick counter
    /// and the monotonic/boot nanosecond clocks.
    ticks_to_time: BootInitCell<Ratio>,

    /// High-precision timer ticks per second.
    ticks_per_second: BootInitCell<u64>,
}

zr::static_assert!(core::mem::size_of::<TimerGlobals>() <= MAX_CACHE_LINE);

cpu_align_exclusive! {
    static TIMER_GLOBALS: TimerGlobals = TimerGlobals {
        mono_ticks_modifier: AtomicI64::new(0),
        boot_ticks_offset: AtomicI64::new(0),
        ticks_to_time: BootInitCell::new(Ratio::const_default()),
        ticks_per_second: BootInitCell::new(0),
    };
}

/// This threshold detects when the initial ticks offset is set to a value that is "Very Close" to
/// setting bit 63. This would be a problem because modifying bit 63 would change the sign of the
/// offset value, which would then break our ability to use the sign as a sentinel that indicates
/// how `TimerGlobals::mono_ticks_modifier` should be interpreted (see the comment on that field
/// for more information on how that works).
///
/// "Very Close" in this case means a value that is within approximately 10 years of setting bit
/// 63, assuming a clock rate of 10GHz.
const TICKS_OOPS_THRESHOLD: u64 = 0x8000_0000_0000_0000
    - ((3_652_422 * 10 * 86_400 / 10_000) // 10 years of seconds
        * 10_000_000_000); // 10GHz

/// Synchronization flag bitmask selecting no extra memory ordering around a raw ticks read.
pub const GET_TICKS_SYNC_FLAG_NONE: u8 = 0;
/// Synchronization flag bit: order the tick observation after previous loads.
pub const GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS: u8 = 1 << 0;
/// Synchronization flag bit: order the tick observation after previous stores.
pub const GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES: u8 = 1 << 1;
/// Synchronization flag bit: order the tick observation before subsequent loads.
pub const GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS: u8 = 1 << 2;
/// Synchronization flag bit: order the tick observation before subsequent stores.
pub const GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES: u8 = 1 << 3;

/// Mask of all valid `GET_TICKS_SYNC_FLAG_*` bits.
const ALL_GET_TICKS_SYNC_FLAGS: u8 = GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS
    | GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES
    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS
    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES;

/// Reads a platform-specific ticks counter, synchronized with surrounding memory accesses
/// according to the `GET_TICKS_SYNC_FLAG_*` bitmask in `FLAGS`.
///
/// This function is required to return zero if it is invoked before the timer hardware is
/// initialized. Not doing so could violate the monotonicity of both the monotonic and boot
/// timelines.
///
/// This raw counter value is almost certainly not what you want; callers generally want to use the
/// monotonic ticks value provided by [`timer_current_mono_ticks`]. This ticks value is the raw
/// counter adjusted by a constant used to make the ticks timeline start ticking from 0 when the
/// system boots.
#[inline]
pub fn platform_current_raw_ticks_synchronized<const FLAGS: u8>() -> zx_ticks_t {
    const {
        assert!(FLAGS & !ALL_GET_TICKS_SYNC_FLAGS == 0, "Unsupported GET_TICKS_SYNC_FLAG bits");
    }
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm_generic_timer::platform_current_raw_ticks_synchronized::<FLAGS>()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::timer::platform_current_raw_ticks_synchronized::<FLAGS>()
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::timer::platform_current_raw_ticks_synchronized::<FLAGS>()
    }
}

/// Reads a platform-specific ticks counter without additional synchronization barriers.
#[inline]
pub fn platform_current_raw_ticks() -> zx_ticks_t {
    platform_current_raw_ticks_synchronized::<{ GET_TICKS_SYNC_FLAG_NONE }>()
}

#[inline]
fn pause_monotonic_with(mono_modifier: &AtomicI64, read_raw_ticks: impl FnOnce() -> zx_ticks_t) {
    // Read the current value of the modifier. We can do this without performing a sequential read
    // (`Relaxed` suffices) because pause/unpause calls are serialized and no other writer modifies
    // `mono_modifier` after timer initialization.
    let modifier: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
    debug_assert!(modifier != ZX_TIME_INFINITE_PAST);
    debug_assert!(modifier <= 0);

    // Set the modifier to `ZX_TIME_INFINITE_PAST` to signal to any concurrent calls to
    // `timer_current_mono_ticks` that the modifier is being updated and they should therefore
    // retry their read. `Relaxed` suffices because the synchronized raw ticks read below inserts
    // `AFTER_PREVIOUS_STORES` ordering before sampling the hardware counter.
    mono_modifier.store(ZX_TIME_INFINITE_PAST, Ordering::Relaxed);

    // Compute the current monotonic time. In production, `read_raw_ticks` loads the raw ticks with
    // synchronization barriers preventing reordering above the previous load and store so this
    // call cannot retrieve a raw ticks value from before we started the pause operation. We don't
    // need `GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES` because the store of `mono_modifier`
    // below has a data dependency on this call.
    let raw_ticks: zx_ticks_t = read_raw_ticks();

    // Finally, update `mono_modifier` to the paused ticks value. `Relaxed` suffices because the
    // store has a data dependency on `raw_ticks` and readers retry on value change.
    let paused_ticks: zx_ticks_t = raw_ticks.wrapping_add(modifier);
    mono_modifier.store(paused_ticks, Ordering::Relaxed);
}

/// Pauses the monotonic clock.
///
/// This function is safe to call concurrently with [`timer_current_mono_ticks_synchronized`], as
/// that function will retry its read of the current ticks if the monotonic modifier is
/// `ZX_TIME_INFINITE_PAST`, which we set it to before our update, or if it notices that the value
/// has changed during its read.
///
/// The monotonic clock must not currently be paused (`!timer_is_monotonic_paused()`), and it is
/// NOT valid to call `timer_pause_monotonic` and [`timer_unpause_monotonic`] concurrently, nor to
/// call this function concurrently with itself.
#[inline]
pub fn timer_pause_monotonic() {
    pause_monotonic_with(
        &TIMER_GLOBALS.get().mono_ticks_modifier,
        platform_current_raw_ticks_synchronized::<
            {
                GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS | GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES
            },
        >,
    );
}

#[inline]
fn unpause_monotonic_with(mono_modifier: &AtomicI64, read_raw_ticks: impl FnOnce() -> zx_ticks_t) {
    // First, load the existing modifier and assert that it is actually a paused value by checking
    // that it is positive. `Relaxed` suffices because pause/unpause calls are externally
    // serialized and no other writer modifies `mono_modifier`.
    let paused_value: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
    debug_assert!(paused_value > 0);

    // Then, compute the new offset by subtracting the current raw ticks counter value from the
    // paused value. Assert the new offset is non-positive as expected.
    let raw_ticks: zx_ticks_t = read_raw_ticks();
    let new_offset: zx_ticks_t = paused_value.wrapping_sub(raw_ticks);
    debug_assert!(new_offset <= 0);

    // Finally, update the modifier value with the new offset. `Relaxed` suffices because readers
    // detect concurrent updates by comparing `mono_modifier` before and after reading raw ticks,
    // and no other non-atomic state is published through this store.
    mono_modifier.store(new_offset, Ordering::Relaxed);
}

/// Unpauses the monotonic clock.
///
/// This function is safe to call concurrently with [`timer_current_mono_ticks_synchronized`], as
/// that function will retry its read of the current ticks if it notices that the monotonic
/// modifier has changed during its read.
///
/// The monotonic clock must currently be paused (`timer_is_monotonic_paused()`), raw ticks must
/// not have regressed since the clock was paused, and it is NOT valid to call
/// [`timer_pause_monotonic`] and `timer_unpause_monotonic` concurrently, nor to call this function
/// concurrently with itself.
#[inline]
pub fn timer_unpause_monotonic() {
    unpause_monotonic_with(&TIMER_GLOBALS.get().mono_ticks_modifier, platform_current_raw_ticks);
}

#[inline]
fn is_monotonic_paused_with(mono_modifier: &AtomicI64) -> bool {
    // `Relaxed` suffices because this diagnostic predicate does not synchronize-with anything.
    mono_modifier.load(Ordering::Relaxed) > 0
}

/// Returns true iff the monotonic clock is paused.
///
/// Intended to be used in asserts. Does not synchronize-with anything.
#[inline]
pub fn timer_is_monotonic_paused() -> bool {
    is_monotonic_paused_with(&TIMER_GLOBALS.get().mono_ticks_modifier)
}

pub use crate::kernel::timer::timer_tick;

/// Returns the current monotonic time in ticks.
#[inline]
pub fn timer_current_mono_ticks() -> InstantMonoTicks {
    timer_current_mono_ticks_synchronized::<
        { GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS },
    >()
}

#[inline]
fn current_mono_ticks_with(
    mono_modifier: &AtomicI64,
    mut read_raw_ticks: impl FnMut() -> zx_ticks_t,
) -> InstantMonoTicks {
    loop {
        // `Relaxed` suffices because `read_raw_ticks` in production always invokes
        // `platform_current_raw_ticks_synchronized` with at least
        // `AFTER_PREVIOUS_LOADS | BEFORE_SUBSEQUENT_LOADS` to bracket `obs1` and `obs2` around
        // the counter read, and comparing `obs1 == obs2` detects any concurrent modifier update.
        let obs1: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
        let raw_ticks: zx_ticks_t = read_raw_ticks();
        // `Relaxed` suffices: re-reading detects whether `mono_modifier` changed across the raw
        // ticks read.
        let obs2: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
        if obs1 == obs2 && obs1 != ZX_TIME_INFINITE_PAST {
            // If the observation is positive, it's the value of the paused monotonic clock, so
            // return the observation directly. Otherwise, it's an offset, so return the sum of the
            // observation and the raw ticks counter.
            if obs1 > 0 {
                core::hint::cold_path();
                return InstantMonoTicks(obs1);
            }
            return InstantMonoTicks(raw_ticks.wrapping_add(obs1));
        } else {
            core::hint::cold_path();
        }
    }
}

/// A special version of [`current_mono_ticks`] which is explicitly synchronized with
/// memory loads/stores in an architecture/timer specific way. For example, when
/// using TSC as the ticks reference on an x64 system, there is nothing
/// explicitly preventing the actual read of the TSC finishing before or after
/// previous/subsequent loads/stores (unless we are talking about a subsequent
/// store which has a dependency on the TSC read).
///
/// Most of the time, this does not matter, but occasionally it can be an issue.
/// For example, some algorithms need to record a timestamp while inside of a
/// critical section (either shared or exclusive). While the implementation of
/// the synchronization object typically uses atomics and explicit memory
/// order annotations to be sure that (for example) stores to some payload done
/// by a thread with exclusive access to the payload "happen-before" any
/// subsequent loads from threads with shared access to the payload, accesses to
/// the ticks reference on a system is typically not constrained by such
/// dependencies.
///
/// Without special care, the time observed on the system timer can actually
/// occur before/after any loads or stores which are part of the entry/exit
/// into/out-of the critical section.
///
/// In such situations, `timer_current_mono_ticks_synchronized` can be used instead
/// in order to contain the timer observation. Users pass (via const generic `FLAGS`) a
/// bitmask of `GET_TICKS_SYNC_FLAG_*` flags which cause appropriate architecture specific barriers
/// to be inserted before/after the ticks reference observation in order to contain it.
/// Specifically, users can demand that the observation must take place:
///
///  + After any previous loads
///  + After any previous stores
///  + Before any subsequent loads
///  + Before any subsequent stores
///
/// or any combination of the above. Some timer/architecture combinations might
/// require even more strict synchronization than was requested, but all should
/// provide at least the minimum level of synchronization to satisfy the request.
#[inline]
pub fn timer_current_mono_ticks_synchronized<const FLAGS: u8>() -> InstantMonoTicks {
    const {
        assert!(FLAGS & !ALL_GET_TICKS_SYNC_FLAGS == 0, "Unsupported GET_TICKS_SYNC_FLAG bits");
    }
    const LOAD_SYNC: u8 =
        GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS;
    current_mono_ticks_with(&TIMER_GLOBALS.get().mono_ticks_modifier, || {
        match (
            (FLAGS & GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES) != 0,
            (FLAGS & GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES) != 0,
        ) {
            (false, false) => platform_current_raw_ticks_synchronized::<{ LOAD_SYNC }>(),
            (true, false) => platform_current_raw_ticks_synchronized::<
                { LOAD_SYNC | GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES },
            >(),
            (false, true) => platform_current_raw_ticks_synchronized::<
                { LOAD_SYNC | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES },
            >(),
            (true, true) => platform_current_raw_ticks_synchronized::<
                {
                    LOAD_SYNC
                        | GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES
                        | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES
                },
            >(),
        }
    })
}

/// High-precision timer ticks per second.
#[inline]
pub fn ticks_per_second() -> i64 {
    // SAFETY: `TIMER_GLOBALS.get().ticks_per_second.as_ptr()` points to the initialized, aligned
    // `u64` inside the static `BootInitCell`. It is written at most once in
    // `timer_set_ticks_to_time_ratio` on the boot CPU with interrupts disabled before secondary
    // CPUs start, so no interrupt handler or other CPU can run this read concurrently with that
    // write.
    unsafe { *TIMER_GLOBALS.get().ticks_per_second.as_ptr() as i64 }
}

#[inline]
fn current_boot_ticks_with(
    boot_offset: &AtomicI64,
    mut read_raw_ticks: impl FnMut() -> zx_ticks_t,
) -> InstantBootTicks {
    loop {
        // `Relaxed` suffices because `boot_ticks_offset` is written only once during single-CPU
        // early boot with interrupts disabled before secondary CPUs start. The `off1 == off2`
        // check only brackets the raw ticks read when callers supply load-sync flags; under
        // `GET_TICKS_SYNC_FLAG_NONE`, soundness relies on boot-only initialization.
        let off1: zx_ticks_t = boot_offset.load(Ordering::Relaxed);
        let raw_ticks: zx_ticks_t = read_raw_ticks();
        // `Relaxed` suffices for the same single-CPU boot-only initialization reason above;
        // re-reading also confirms `boot_offset` did not change across synchronized reads.
        let off2: zx_ticks_t = boot_offset.load(Ordering::Relaxed);
        if off1 == off2 {
            return InstantBootTicks(raw_ticks.wrapping_add(off1));
        } else {
            core::hint::cold_path();
        }
    }
}

/// Returns the current boot time in ticks, synchronized with surrounding memory accesses according
/// to the `GET_TICKS_SYNC_FLAG_*` bitmask in `FLAGS`.
#[inline]
pub fn timer_current_boot_ticks_synchronized<const FLAGS: u8>() -> InstantBootTicks {
    const {
        assert!(FLAGS & !ALL_GET_TICKS_SYNC_FLAGS == 0, "Unsupported GET_TICKS_SYNC_FLAG bits");
    }
    current_boot_ticks_with(
        &TIMER_GLOBALS.get().boot_ticks_offset,
        platform_current_raw_ticks_synchronized::<FLAGS>,
    )
}

/// Returns the current boot time in ticks.
#[inline]
pub fn timer_current_boot_ticks() -> InstantBootTicks {
    timer_current_boot_ticks_synchronized::<{ GET_TICKS_SYNC_FLAG_NONE }>()
}

/// The current monotonic time in ticks.
#[inline]
pub fn current_mono_ticks() -> InstantMonoTicks {
    timer_current_mono_ticks()
}

/// The current boot time in ticks.
#[inline]
pub fn current_boot_ticks() -> InstantBootTicks {
    timer_current_boot_ticks()
}

/// Current monotonic time in nanoseconds.
#[inline]
pub fn current_mono_time() -> InstantMono {
    let ticks = current_mono_ticks().0;
    InstantMono(timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(ticks))
}

/// Current boot time in nanoseconds.
#[inline]
pub fn current_boot_time() -> InstantBoot {
    let ticks = current_boot_ticks().0;
    InstantBoot(timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(ticks))
}

/// Current monotonic and boot time in nanoseconds, derived from a coherent
/// observation of the offsets and raw ticks.
#[inline]
pub fn current_mono_and_boot_time() -> InstantMonoAndBootTime {
    let observation = timer_current_mono_and_boot_ticks();
    let ticks_to_time = timer_get_ticks_to_time_ratio();
    InstantMonoAndBootTime {
        mono_time: InstantMono(ticks_to_time.scale::<{ Round::DOWN }>(observation.mono_now)),
        boot_time: InstantBoot(ticks_to_time.scale::<{ Round::DOWN }>(observation.boot_now)),
    }
}

/// Current monotonic time in nanoseconds and boot ticks, derived from a coherent
/// observation of the offsets and raw ticks.
#[inline]
pub fn current_mono_time_and_boot_ticks() -> InstantMonoTimeAndBootTicks {
    let observation = timer_current_mono_and_boot_ticks();
    InstantMonoTimeAndBootTicks {
        mono_time: InstantMono(
            timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(observation.mono_now),
        ),
        boot_ticks: InstantBootTicks(observation.boot_now),
    }
}

/// Setter/getter pair for the ratio which defines the relationship between the
/// system's tick counter, and the current_time/clock_monotonic clock.  This gets
/// set once by architecture specific platform code, after an appropriate ticks
/// source has been selected and characterized.
#[inline]
pub fn timer_get_ticks_to_time_ratio() -> Ratio {
    // SAFETY: `TIMER_GLOBALS.get().ticks_to_time.as_ptr()` points to the initialized, aligned
    // `Ratio` inside the static `BootInitCell`. It is written at most once in
    // `timer_set_ticks_to_time_ratio` on the boot CPU with interrupts disabled before secondary
    // CPUs start, so no interrupt handler or other CPU can run this read concurrently with that
    // write.
    unsafe { *TIMER_GLOBALS.get().ticks_to_time.as_ptr() }
}

/// Access the platform specific offset from the raw ticks timeline to the monotonic ticks
/// timeline. The only current legit uses for this function are when initializing the RO data for
/// the VDSO, and when fixing up timer values during vmexit on ARM (see
/// `arch/arm64/hypervisor/vmexit.rs`).
#[inline]
pub fn timer_get_mono_ticks_offset() -> i64 {
    // `Relaxed` suffices because callers only read this standalone offset while the monotonic
    // clock is not being paused/unpaused concurrently.
    let offset: zx_ticks_t = TIMER_GLOBALS.get().mono_ticks_modifier.load(Ordering::Relaxed);
    debug_assert!(offset <= 0);
    offset
}

/// Access the offset from the raw ticks timeline to the boot ticks timeline.
#[inline]
pub fn timer_get_boot_ticks_offset() -> i64 {
    // `Relaxed` suffices because `boot_ticks_offset` is written once during single-CPU boot and
    // is read-only thereafter.
    TIMER_GLOBALS.get().boot_ticks_offset.load(Ordering::Relaxed)
}

#[inline]
fn current_mono_and_boot_ticks_with(
    boot_offset: &AtomicI64,
    mono_modifier: &AtomicI64,
    mut read_raw_ticks: impl FnMut() -> zx_ticks_t,
) -> CurrentTicksObservation {
    loop {
        // `Relaxed` suffices because `read_raw_ticks` in production invokes
        // `platform_current_raw_ticks_synchronized` with load barriers around the counter read and
        // comparing the before/after observations detects any concurrent update.
        let boot_off1: zx_ticks_t = boot_offset.load(Ordering::Relaxed);
        let mono_obs1: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
        let raw_ticks: zx_ticks_t = read_raw_ticks();
        // `Relaxed` suffices: re-reading confirms neither offset/modifier changed across the raw
        // ticks read.
        let boot_off2: zx_ticks_t = boot_offset.load(Ordering::Relaxed);
        let mono_obs2: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
        if boot_off1 == boot_off2 && mono_obs1 == mono_obs2 && mono_obs1 != ZX_TIME_INFINITE_PAST {
            // If our monotonic modifier observation was positive, the clock is paused and the
            // observation is the current monotonic ticks value.
            let mono_now = if mono_obs1 > 0 {
                core::hint::cold_path();
                mono_obs1
            } else {
                raw_ticks.wrapping_add(mono_obs1)
            };
            let boot_now = raw_ticks.wrapping_add(boot_off1);
            return CurrentTicksObservation { mono_now, boot_now };
        } else {
            core::hint::cold_path();
        }
    }
}

/// Performs a coherent read of both the mono and boot timelines and returns a tuple with the
/// current value of both timelines.
#[inline]
pub fn timer_current_mono_and_boot_ticks() -> CurrentTicksObservation {
    let globals = TIMER_GLOBALS.get();
    current_mono_and_boot_ticks_with(
        &globals.boot_ticks_offset,
        &globals.mono_ticks_modifier,
        platform_current_raw_ticks_synchronized::<
            {
                GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS
                    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS
            },
        >,
    )
}

/// Setter/getter pair for the ratio which defines the relationship between the
/// system's tick counter, and the current_time/clock_monotonic clock.  This gets
/// set once by architecture specific platform code, after an appropriate ticks
/// source has been selected and characterized.
///
/// # Safety
///
/// Must be called at most once, on the boot CPU with interrupts disabled,
/// before secondary CPUs are started. No other CPU or interrupt handler may
/// access the ticks-to-time ratio or `ticks_per_second` concurrently with this
/// call.
#[inline]
pub unsafe fn timer_set_ticks_to_time_ratio(ticks_to_time: Ratio) {
    let globals = TIMER_GLOBALS.get();
    // ASSERT that we are not calling this function twice.  Once set, this ratio
    // may not change.
    // SAFETY: `globals.ticks_to_time.as_ptr()` and `globals.ticks_per_second.as_ptr()` point to
    // initialized, aligned fields inside the static `TIMER_GLOBALS`. The caller upholds the
    // at-most-once, single-CPU contract with interrupts disabled before secondary CPUs are
    // started, and ensures no concurrent reader (including interrupt handlers) accesses these
    // fields during this call.
    unsafe {
        debug_assert!(*globals.ticks_per_second.as_ptr() == 0);
        debug_assert!(ticks_to_time.numerator() != 0);
        debug_assert!(ticks_to_time.denominator() != 0);
        *globals.ticks_to_time.as_ptr() = ticks_to_time;
        *globals.ticks_per_second.as_ptr() =
            (*globals.ticks_to_time.as_ptr()).inverse().scale::<{ Round::DOWN }>(zx_sec(1)) as u64;
    }
}

/// C++ FFI entry point for [`current_mono_time`].
// SAFETY: Symbol name is unique across the kernel link unit and matches the C++ declaration in
// `zircon/kernel/include/platform/timer.h`; `InstantMono` is `#[repr(transparent)]` over `i64`,
// matching `zx_instant_mono_t` (`int64_t`).
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_current_mono_time() -> InstantMono {
    current_mono_time()
}

/// C++ FFI entry point for [`current_boot_time`].
// SAFETY: Symbol name is unique across the kernel link unit and matches the C++ declaration in
// `zircon/kernel/include/platform/timer.h`; `InstantBoot` is `#[repr(transparent)]` over `i64`,
// matching `zx_instant_boot_t` (`int64_t`).
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_current_boot_time() -> InstantBoot {
    current_boot_time()
}

/// C++ FFI entry point for [`current_mono_ticks`].
// SAFETY: Symbol name is unique across the kernel link unit and matches the C++ declaration in
// `zircon/kernel/include/platform/timer.h`; `InstantMonoTicks` is `#[repr(transparent)]` over
// `i64`, matching `zx_instant_mono_ticks_t` (`int64_t`).
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_current_mono_ticks() -> InstantMonoTicks {
    current_mono_ticks()
}

/// C++ FFI entry point for [`current_boot_ticks`].
// SAFETY: Symbol name is unique across the kernel link unit and matches the C++ declaration in
// `zircon/kernel/include/platform/timer.h`; `InstantBootTicks` is `#[repr(transparent)]` over
// `i64`, matching `zx_instant_boot_ticks_t` (`int64_t`).
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_current_boot_ticks() -> InstantBootTicks {
    current_boot_ticks()
}

/// C++ FFI entry point for [`ticks_per_second`].
// SAFETY: Symbol name is unique across the kernel link unit and matches the C++ declaration in
// `zircon/kernel/include/platform/timer.h`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_ticks_per_second() -> zx_ticks_t {
    ticks_per_second()
}

/// Sets the initial ticks value using the underlying hardware register value. This value is used to
/// ensure that both the boot and monotonic timelines start at 0.
///
/// Must be called with interrupts disabled, before secondary CPUs are booted.
pub fn timer_set_initial_ticks(ticks: u64) {
    // Verify that the offset is not "dangerously close" to setting bit 63. If it is, emit a KERNEL
    // OOPS.
    if ticks > TICKS_OOPS_THRESHOLD {
        kernel_oops!("initial ticks value {} is very close to setting bit 63\n", ticks);
    }

    // Negate the value to yield a signed offset that later be added to an observed counter register
    // value.
    let offset: zx_ticks_t = (ticks as zx_ticks_t).wrapping_neg();
    let globals = TIMER_GLOBALS.get();
    // `Relaxed` suffices because this runs on the boot CPU with interrupts disabled before
    // secondary CPUs start; secondary CPU startup synchronizes visibility.
    globals.mono_ticks_modifier.store(offset, Ordering::Relaxed);
    // `Relaxed` suffices for the same single-CPU boot-time reason as `mono_ticks_modifier`.
    globals.boot_ticks_offset.store(offset, Ordering::Relaxed);

    // Because `boot_ticks_offset` is used to compute the current time, defer printing until after
    // it has been set to ensure the resulting log message timestamp makes sense.
    kprintln!("timer: initial offset is {}", offset);
}

#[inline]
fn convert_mono_to_raw_ticks_with(
    mono_modifier: &AtomicI64,
    mono_ticks: InstantMonoTicks,
) -> Option<i64> {
    // `Relaxed` suffices because callers only need the current modifier snapshot (no associated
    // non-atomic state is synchronized through `mono_modifier`).
    let modifier: zx_ticks_t = mono_modifier.load(Ordering::Relaxed);
    if modifier > 0 {
        core::hint::cold_path();
        return None;
    }
    Some(mono_ticks.0.saturating_sub(modifier))
}

/// Converts a ticks value on the monotonic timeline to a raw hardware ticks value.
///
/// Returns the raw ticks value if the monotonic clock is not paused, and `None` if it is.
#[inline]
pub fn timer_convert_mono_to_raw_ticks(mono_ticks: InstantMonoTicks) -> Option<i64> {
    convert_mono_to_raw_ticks_with(&TIMER_GLOBALS.get().mono_ticks_modifier, mono_ticks)
}

/// Sets the calling CPU's hardware oneshot timer, which is responsible for calling `timer_tick()`
/// when it fires, to the raw ticks value `deadline`.
#[inline]
pub fn platform_set_oneshot_timer(deadline: i64) -> Result<(), zx_status::Status> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm_generic_timer::platform_set_oneshot_timer(deadline)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::timer::platform_set_oneshot_timer(deadline)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::timer::platform_set_oneshot_timer(deadline)
    }
}

/// Clears the calling CPU's hardware oneshot timer.
#[inline]
pub fn platform_stop_timer() {
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm_generic_timer::platform_stop_timer();
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::timer::platform_stop_timer();
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::timer::platform_stop_timer();
    }
}

/// Shuts down the calling CPU's platform timer.
#[inline]
pub fn platform_shutdown_timer() {
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm_generic_timer::platform_shutdown_timer();
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::timer::platform_shutdown_timer();
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::timer::platform_shutdown_timer();
    }
}

/// Convert a sample taken early on to a proper `zx_ticks_t`, if possible.
/// This returns 0 if early samples are not convertible.
#[inline]
pub fn platform_convert_early_ticks(sample: libarch::EarlyTicks) -> zx_types::zx_ticks_t {
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm_generic_timer::platform_convert_early_ticks(sample)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::timer::platform_convert_early_ticks(sample)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::timer::platform_convert_early_ticks(sample)
    }
}

/// Platform timer tests.
#[cfg(ktest)]
#[unittest::suite(name = "platform_timer")]
mod tests {
    use super::{
        AtomicI64, DurationMono, GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS,
        GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES, GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS,
        GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES, GET_TICKS_SYNC_FLAG_NONE, InstantBoot,
        InstantMono, InstantMonoTicks, Ordering, Round, TICKS_OOPS_THRESHOLD, TIMER_GLOBALS,
        ZX_TIME_INFINITE, ZX_TIME_INFINITE_PAST, convert_mono_to_raw_ticks_with,
        current_boot_ticks, current_boot_ticks_with, current_boot_time,
        current_mono_and_boot_ticks_with, current_mono_and_boot_time, current_mono_ticks,
        current_mono_ticks_with, current_mono_time, current_mono_time_and_boot_ticks,
        is_monotonic_paused_with, pause_monotonic_with, platform_current_raw_ticks,
        rust_current_boot_ticks, rust_current_boot_time, rust_current_mono_ticks,
        rust_current_mono_time, rust_ticks_per_second, ticks_per_second,
        timer_convert_mono_to_raw_ticks, timer_current_boot_ticks_synchronized,
        timer_current_mono_and_boot_ticks, timer_current_mono_ticks_synchronized,
        timer_get_boot_ticks_offset, timer_get_mono_ticks_offset, timer_get_ticks_to_time_ratio,
        timer_is_monotonic_paused, unpause_monotonic_with, zx_sec,
    };
    use crate::kernel::align::is_in_cpu_align_exclusive;
    use core::sync::atomic::compiler_fence;
    use unittest::{
        assert_eq, assert_false, assert_ge, assert_gt, assert_le, assert_true, unwrap_some,
    };

    /// Test that global timer state occupies an exclusive cache line.
    #[test]
    fn test_timer_globals_cache_line_exclusive() {
        assert_true!(is_in_cpu_align_exclusive(&raw const TIMER_GLOBALS));
    }

    /// Orders barrier-free hardware counter reads against surrounding tick observations on all
    /// architectures (`dsb sy` + `isb` on ARM64, `fence iorw, iorw` + `fence.i` on RISC-V, and
    /// `mfence` + `cpuid` on x86_64).
    fn timer_read_barrier() {
        libarch::device_memory_barrier();
        libarch::serialize_instructions();
        compiler_fence(Ordering::SeqCst);
    }

    /// Test time ordering and equality.
    #[test]
    fn test_time_ordering_and_equality() {
        assert_true!(DurationMono(10) < DurationMono(20));
        assert_true!(DurationMono(15) == DurationMono(15));
        assert_true!(InstantMono(100) < InstantMono(200));
        assert_true!(InstantMono(100) + 50 == InstantMono(150));
        assert_true!(InstantMono(100) + DurationMono(50) == InstantMono(150));
    }

    /// Test saturating addition overflow on DurationMono.
    #[test]
    fn test_duration_mono_add_overflow() {
        assert_true!(DurationMono::INFINITE + DurationMono(1) == DurationMono::INFINITE);
        assert_true!(DurationMono(i64::MAX - 10) + DurationMono(20) == DurationMono::INFINITE);
        assert_true!(DurationMono(i64::MAX - 1) + DurationMono(1) == DurationMono::INFINITE);

        assert_true!(DurationMono::INFINITE_PAST + DurationMono(-1) == DurationMono::INFINITE_PAST);
        assert_true!(
            DurationMono(i64::MIN + 10) + DurationMono(-20) == DurationMono::INFINITE_PAST
        );
        assert_true!(DurationMono(i64::MIN + 1) + DurationMono(-1) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating subtraction overflow on DurationMono.
    #[test]
    fn test_duration_mono_sub_overflow() {
        assert_true!(DurationMono::INFINITE - DurationMono(-1) == DurationMono::INFINITE);
        assert_true!(DurationMono(i64::MAX - 10) - DurationMono(-20) == DurationMono::INFINITE);
        assert_true!(DurationMono(i64::MAX - 1) - DurationMono(-1) == DurationMono::INFINITE);

        assert_true!(DurationMono::INFINITE_PAST - DurationMono(1) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono(i64::MIN + 10) - DurationMono(20) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono(i64::MIN + 1) - DurationMono(1) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating multiplication overflow on DurationMono.
    #[test]
    fn test_duration_mono_mul_overflow() {
        // Positive * positive overflow
        assert_true!(DurationMono::INFINITE * 2 == DurationMono::INFINITE);
        assert_true!(DurationMono(i64::MAX / 2 + 1) * 2 == DurationMono::INFINITE);

        // Negative * negative overflow
        assert_true!(DurationMono::INFINITE_PAST * -1 == DurationMono::INFINITE);
        assert_true!(DurationMono::INFINITE_PAST * -2 == DurationMono::INFINITE);

        // Positive * negative underflow
        assert_true!(DurationMono::INFINITE * -2 == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono(i64::MAX / 2 + 2) * -2 == DurationMono::INFINITE_PAST);

        // Negative * positive underflow
        assert_true!(DurationMono::INFINITE_PAST * 2 == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono(i64::MIN / 2 - 1) * 2 == DurationMono::INFINITE_PAST);
    }

    /// Test saturating conversion from microseconds.
    #[test]
    fn test_duration_mono_from_micros_overflow() {
        let max_valid = i64::MAX / 1_000;
        assert_true!(DurationMono::from_micros(max_valid) == DurationMono(max_valid * 1_000));
        assert_true!(DurationMono::from_micros(max_valid + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_micros(i64::MAX) == DurationMono::INFINITE);

        let min_valid = i64::MIN / 1_000;
        assert_true!(DurationMono::from_micros(min_valid) == DurationMono(min_valid * 1_000));
        assert_true!(DurationMono::from_micros(min_valid - 1) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono::from_micros(i64::MIN) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating conversion from milliseconds.
    #[test]
    fn test_duration_mono_from_millis_overflow() {
        let max_valid = i64::MAX / 1_000_000;
        assert_true!(DurationMono::from_millis(max_valid) == DurationMono(max_valid * 1_000_000));
        assert_true!(DurationMono::from_millis(max_valid + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_millis(i64::MAX / 1_000 + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_millis(i64::MAX) == DurationMono::INFINITE);

        let min_valid = i64::MIN / 1_000_000;
        assert_true!(DurationMono::from_millis(min_valid) == DurationMono(min_valid * 1_000_000));
        assert_true!(DurationMono::from_millis(min_valid - 1) == DurationMono::INFINITE_PAST);
        assert_true!(
            DurationMono::from_millis(i64::MIN / 1_000 - 1) == DurationMono::INFINITE_PAST
        );
        assert_true!(DurationMono::from_millis(i64::MIN) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating conversion from seconds.
    #[test]
    fn test_duration_mono_from_seconds_overflow() {
        let max_valid = i64::MAX / 1_000_000_000;
        assert_true!(
            DurationMono::from_seconds(max_valid) == DurationMono(max_valid * 1_000_000_000)
        );
        assert_true!(DurationMono::from_seconds(max_valid + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_seconds(i64::MAX) == DurationMono::INFINITE);

        let min_valid = i64::MIN / 1_000_000_000;
        assert_true!(
            DurationMono::from_seconds(min_valid) == DurationMono(min_valid * 1_000_000_000)
        );
        assert_true!(DurationMono::from_seconds(min_valid - 1) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono::from_seconds(i64::MIN) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating conversion from minutes.
    #[test]
    fn test_duration_mono_from_minutes_overflow() {
        const NANOS_PER_MIN: i64 = 60_000_000_000;
        let max_valid = i64::MAX / NANOS_PER_MIN;
        assert_true!(
            DurationMono::from_minutes(max_valid) == DurationMono(max_valid * NANOS_PER_MIN)
        );
        assert_true!(DurationMono::from_minutes(max_valid + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_minutes(i64::MAX) == DurationMono::INFINITE);

        let min_valid = i64::MIN / NANOS_PER_MIN;
        assert_true!(
            DurationMono::from_minutes(min_valid) == DurationMono(min_valid * NANOS_PER_MIN)
        );
        assert_true!(DurationMono::from_minutes(min_valid - 1) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono::from_minutes(i64::MIN) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating conversion from hours.
    #[test]
    fn test_duration_mono_from_hours_overflow() {
        const NANOS_PER_HOUR: i64 = 3_600_000_000_000;
        let max_valid = i64::MAX / NANOS_PER_HOUR;
        assert_true!(
            DurationMono::from_hours(max_valid) == DurationMono(max_valid * NANOS_PER_HOUR)
        );
        assert_true!(DurationMono::from_hours(max_valid + 1) == DurationMono::INFINITE);
        assert_true!(DurationMono::from_hours(i64::MAX) == DurationMono::INFINITE);

        let min_valid = i64::MIN / NANOS_PER_HOUR;
        assert_true!(
            DurationMono::from_hours(min_valid) == DurationMono(min_valid * NANOS_PER_HOUR)
        );
        assert_true!(DurationMono::from_hours(min_valid - 1) == DurationMono::INFINITE_PAST);
        assert_true!(DurationMono::from_hours(i64::MIN) == DurationMono::INFINITE_PAST);
    }

    /// Test saturating arithmetic on InstantMono with DurationMono and InstantMono.
    #[test]
    fn test_instant_mono_overflow() {
        // InstantMono + i64
        assert_true!(InstantMono::INFINITE + 1 == InstantMono::INFINITE);
        assert_true!(InstantMono::INFINITE_PAST + (-1) == InstantMono::INFINITE_PAST);

        // InstantMono + DurationMono
        assert_true!(InstantMono::INFINITE + DurationMono(1) == InstantMono::INFINITE);
        assert_true!(InstantMono::INFINITE_PAST + DurationMono(-1) == InstantMono::INFINITE_PAST);

        // InstantMono - DurationMono
        assert_true!(InstantMono::INFINITE - DurationMono(-1) == InstantMono::INFINITE);
        assert_true!(InstantMono::INFINITE_PAST - DurationMono(1) == InstantMono::INFINITE_PAST);

        // InstantMono - InstantMono -> DurationMono
        assert_true!(InstantMono::INFINITE - InstantMono(-1) == DurationMono::INFINITE);
        assert_true!(InstantMono::INFINITE_PAST - InstantMono(1) == DurationMono::INFINITE_PAST);
    }

    /// Test ticks-to-time ratio, `ticks_per_second`, current time conversions, and FFI shims.
    #[test]
    fn test_ticks_to_time_and_current_time() {
        let ratio = timer_get_ticks_to_time_ratio();
        assert_gt!(ratio.numerator(), 0);
        assert_gt!(ratio.denominator(), 0);

        let tps = ticks_per_second();
        assert_gt!(tps, 0);
        assert_eq!(tps, rust_ticks_per_second());
        assert_eq!(tps, ratio.inverse().scale::<{ Round::DOWN }>(zx_sec(1)));

        let obs_start = timer_current_mono_and_boot_ticks();
        let mono_ticks_1 = current_mono_ticks();
        timer_read_barrier();
        let boot_ticks_1 = current_boot_ticks();
        timer_read_barrier();
        let mono_time_1 = current_mono_time();
        let ffi_mono_time = rust_current_mono_time();
        timer_read_barrier();
        let boot_time_1 = current_boot_time();
        timer_read_barrier();
        let ffi_boot_time = rust_current_boot_time();
        timer_read_barrier();
        let both_time = current_mono_and_boot_time();
        let mixed = current_mono_time_and_boot_ticks();
        let obs_end = timer_current_mono_and_boot_ticks();

        let expected_start_mono = InstantMono(ratio.scale::<{ Round::DOWN }>(obs_start.mono_now));
        let expected_end_mono = InstantMono(ratio.scale::<{ Round::DOWN }>(obs_end.mono_now));
        let expected_start_boot = InstantBoot(ratio.scale::<{ Round::DOWN }>(obs_start.boot_now));
        let expected_end_boot = InstantBoot(ratio.scale::<{ Round::DOWN }>(obs_end.boot_now));

        assert_ge!(mono_ticks_1.0, obs_start.mono_now);
        assert_le!(mono_ticks_1.0, obs_end.mono_now);
        assert_ge!(boot_ticks_1.0, obs_start.boot_now);
        assert_le!(boot_ticks_1.0, obs_end.boot_now);

        assert_ge!(mono_time_1.0, expected_start_mono.0);
        assert_le!(mono_time_1.0, ffi_mono_time.0);
        assert_le!(ffi_mono_time.0, both_time.mono_time.0);
        assert_le!(both_time.mono_time.0, mixed.mono_time.0);
        assert_le!(mixed.mono_time.0, expected_end_mono.0);

        assert_ge!(boot_time_1.0, expected_start_boot.0);
        assert_le!(boot_time_1.0, ffi_boot_time.0);
        assert_le!(ffi_boot_time.0, both_time.boot_time.0);
        assert_le!(both_time.boot_time.0, ratio.scale::<{ Round::DOWN }>(mixed.boot_ticks.0));
        assert_le!(mixed.boot_ticks.0, obs_end.boot_now);
        assert_le!(ratio.scale::<{ Round::DOWN }>(mixed.boot_ticks.0), expected_end_boot.0);
    }

    /// Test tick offset/pause accessors, synchronized tick reads, raw ticks, and FFI tick shims.
    #[test]
    fn test_ticks_offsets_and_synchronized_reads() {
        // Exact value of 2^63 - (floor(365.2422 * 10 * 86400) * 10_000_000_000).
        assert_eq!(TICKS_OOPS_THRESHOLD, 6_067_679_436_854_775_808);
        assert_eq!(TICKS_OOPS_THRESHOLD, 0x5434_ba4c_c4ab_d000);

        assert_false!(timer_is_monotonic_paused());

        let mono_offset = timer_get_mono_ticks_offset();
        let boot_offset = timer_get_boot_ticks_offset();
        assert_le!(mono_offset, 0);
        assert_le!(boot_offset, 0);

        let obs_start = timer_current_mono_and_boot_ticks();
        timer_read_barrier();
        let raw_ticks = platform_current_raw_ticks();
        timer_read_barrier();
        let mono_none_sync =
            timer_current_mono_ticks_synchronized::<{ GET_TICKS_SYNC_FLAG_NONE }>();
        let mono_load_sync = timer_current_mono_ticks_synchronized::<
            {
                GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS
                    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS
            },
        >();
        let mono_after_stores = timer_current_mono_ticks_synchronized::<
            { GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES },
        >();
        let mono_before_stores = timer_current_mono_ticks_synchronized::<
            { GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES },
        >();
        let mono_store_sync = timer_current_mono_ticks_synchronized::<
            {
                GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_STORES
                    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_STORES
            },
        >();
        let ffi_mono_ticks = rust_current_mono_ticks();
        timer_read_barrier();
        let boot_none_sync =
            timer_current_boot_ticks_synchronized::<{ GET_TICKS_SYNC_FLAG_NONE }>();
        timer_read_barrier();
        let boot_load_sync = timer_current_boot_ticks_synchronized::<
            {
                GET_TICKS_SYNC_FLAG_AFTER_PREVIOUS_LOADS
                    | GET_TICKS_SYNC_FLAG_BEFORE_SUBSEQUENT_LOADS
            },
        >();
        timer_read_barrier();
        let ffi_boot_ticks = rust_current_boot_ticks();
        timer_read_barrier();
        let obs_end = timer_current_mono_and_boot_ticks();

        assert_ge!(raw_ticks.wrapping_add(boot_offset), obs_start.boot_now);
        assert_le!(raw_ticks.wrapping_add(boot_offset), obs_end.boot_now);

        assert_ge!(mono_none_sync.0, obs_start.mono_now);
        assert_le!(mono_none_sync.0, mono_load_sync.0);
        assert_le!(mono_load_sync.0, mono_after_stores.0);
        assert_le!(mono_after_stores.0, mono_before_stores.0);
        assert_le!(mono_before_stores.0, mono_store_sync.0);
        assert_le!(mono_store_sync.0, ffi_mono_ticks.0);
        assert_le!(ffi_mono_ticks.0, obs_end.mono_now);

        assert_ge!(boot_none_sync.0, obs_start.boot_now);
        assert_le!(boot_none_sync.0, boot_load_sync.0);
        assert_le!(boot_load_sync.0, ffi_boot_ticks.0);
        assert_le!(ffi_boot_ticks.0, obs_end.boot_now);

        assert_eq!(
            unwrap_some!(timer_convert_mono_to_raw_ticks(mono_load_sync)),
            mono_load_sync.0.saturating_sub(mono_offset)
        );
        assert_eq!(
            unwrap_some!(timer_convert_mono_to_raw_ticks(InstantMonoTicks(ZX_TIME_INFINITE))),
            ZX_TIME_INFINITE
        );
    }

    /// Test monotonic pause, unpause, and conversion helpers over isolated atomic state.
    #[test]
    fn test_monotonic_pause_unpause_and_conversion() {
        let mono_modifier = AtomicI64::new(-200);
        let boot_offset = AtomicI64::new(-200);

        // Unpaused initial state.
        assert_false!(is_monotonic_paused_with(&mono_modifier));
        assert_eq!(current_mono_ticks_with(&mono_modifier, || 1_000).0, 800);
        assert_eq!(
            unwrap_some!(convert_mono_to_raw_ticks_with(&mono_modifier, InstantMonoTicks(800))),
            1_000
        );
        assert_eq!(
            unwrap_some!(convert_mono_to_raw_ticks_with(
                &mono_modifier,
                InstantMonoTicks(ZX_TIME_INFINITE)
            )),
            ZX_TIME_INFINITE
        );
        let obs = current_mono_and_boot_ticks_with(&boot_offset, &mono_modifier, || 1_000);
        assert_eq!(obs.mono_now, 800);
        assert_eq!(obs.boot_now, 800);

        // Pause at raw_ticks = 1_500 -> paused monotonic ticks = 1_300.
        let mut sentinel_during_pause = 0;
        pause_monotonic_with(&mono_modifier, || {
            sentinel_during_pause = mono_modifier.load(Ordering::Relaxed);
            1_500
        });
        assert_eq!(sentinel_during_pause, ZX_TIME_INFINITE_PAST);
        assert_true!(is_monotonic_paused_with(&mono_modifier));
        assert_eq!(mono_modifier.load(Ordering::Relaxed), 1_300);

        // While paused, raw ticks advance to 4_000, mono stays frozen at 1_300, boot advances,
        // and mono-to-raw conversion returns None.
        assert_true!(
            convert_mono_to_raw_ticks_with(&mono_modifier, InstantMonoTicks(1_300)).is_none()
        );
        assert_eq!(current_mono_ticks_with(&mono_modifier, || 4_000).0, 1_300);
        let paused_obs = current_mono_and_boot_ticks_with(&boot_offset, &mono_modifier, || 4_000);
        assert_eq!(paused_obs.mono_now, 1_300);
        assert_eq!(paused_obs.boot_now, 3_800);

        // Unpause at raw_ticks = 4_000 -> new offset = 1_300 - 4_000 = -2_700.
        unpause_monotonic_with(&mono_modifier, || 4_000);
        assert_false!(is_monotonic_paused_with(&mono_modifier));
        assert_eq!(mono_modifier.load(Ordering::Relaxed), -2_700);

        // After unpause, mono resumes from 1_300 as raw ticks advance to 4_250.
        assert_eq!(current_mono_ticks_with(&mono_modifier, || 4_250).0, 1_550);
        assert_eq!(
            unwrap_some!(convert_mono_to_raw_ticks_with(&mono_modifier, InstantMonoTicks(1_550))),
            4_250
        );
        let resumed_obs = current_mono_and_boot_ticks_with(&boot_offset, &mono_modifier, || 4_250);
        assert_eq!(resumed_obs.mono_now, 1_550);
        assert_eq!(resumed_obs.boot_now, 4_050);

        // Non-positive boundary states are treated as unpaused.
        mono_modifier.store(0, Ordering::Relaxed);
        assert_false!(is_monotonic_paused_with(&mono_modifier));
        assert_eq!(
            unwrap_some!(convert_mono_to_raw_ticks_with(&mono_modifier, InstantMonoTicks(42))),
            42
        );
        mono_modifier.store(ZX_TIME_INFINITE_PAST, Ordering::Relaxed);
        assert_false!(is_monotonic_paused_with(&mono_modifier));
    }

    /// Test seqlock retry loops on sentinel and concurrent-update observations.
    #[test]
    fn test_ticks_seqlock_retries() {
        // Retry on ZX_TIME_INFINITE_PAST and obs1 != obs2 while transitioning to paused.
        let mono_modifier = AtomicI64::new(ZX_TIME_INFINITE_PAST);
        let mut attempts = 0usize;
        let mono_paused = current_mono_ticks_with(&mono_modifier, || {
            attempts += 1;
            match attempts {
                1 => 100, // obs1 == obs2 == ZX_TIME_INFINITE_PAST -> retry
                2 => {
                    mono_modifier.store(500, Ordering::Relaxed);
                    200 // obs1 != obs2 -> retry
                }
                _ => 300, // steady paused state
            }
        });
        assert_eq!(attempts, 3);
        assert_eq!(mono_paused.0, 500);

        // Retry on obs1 != obs2 when neither observation is ZX_TIME_INFINITE_PAST (unpause).
        attempts = 0;
        let mono_resumed = current_mono_ticks_with(&mono_modifier, || {
            attempts += 1;
            if attempts == 1 {
                mono_modifier.store(-300, Ordering::Relaxed);
                1_000
            } else {
                1_050
            }
        });
        assert_eq!(attempts, 2);
        assert_eq!(mono_resumed.0, 750);

        // Retry on boot offset mismatch.
        let boot_offset = AtomicI64::new(-10);
        attempts = 0;
        let boot = current_boot_ticks_with(&boot_offset, || {
            attempts += 1;
            if attempts == 1 {
                boot_offset.store(-25, Ordering::Relaxed);
                100
            } else {
                120
            }
        });
        assert_eq!(attempts, 2);
        assert_eq!(boot.0, 95);

        // Combined reader retries on boot mismatch, mono mismatch, and ZX_TIME_INFINITE_PAST.
        boot_offset.store(-10, Ordering::Relaxed);
        mono_modifier.store(-50, Ordering::Relaxed);
        attempts = 0;
        let obs = current_mono_and_boot_ticks_with(&boot_offset, &mono_modifier, || {
            attempts += 1;
            match attempts {
                1 => {
                    boot_offset.store(-20, Ordering::Relaxed);
                    1_000 // boot_off1 != boot_off2 -> retry
                }
                2 => {
                    mono_modifier.store(ZX_TIME_INFINITE_PAST, Ordering::Relaxed);
                    1_100 // mono_obs1 != mono_obs2 -> retry
                }
                3 => 1_200, // mono_obs1 == mono_obs2 == ZX_TIME_INFINITE_PAST -> retry
                4 => {
                    mono_modifier.store(900, Ordering::Relaxed);
                    1_300 // mono_obs1 != mono_obs2 -> retry
                }
                _ => 1_500, // steady paused mono + updated boot offset
            }
        });
        assert_eq!(attempts, 5);
        assert_eq!(obs.mono_now, 900);
        assert_eq!(obs.boot_now, 1_480);
    }
}
