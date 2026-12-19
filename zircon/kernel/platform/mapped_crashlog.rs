// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::deadline::{Deadline, SlackMode, TimerSlack};
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::ksync_kernel::TrackedSpinlock;
use crate::persistent_debuglog_rs::persistent_dlog_get_recovered_log;
use crate::platform_rs::crashlog::Interface;
use crate::platform_rs::power::ZirconCrashReason;
use crate::platform_rs::ram_crashlog::{
    RamCrashlogV1, RecoveredRamCrashlog, ram_crashlog_recover, ram_crashlog_stow,
};
use crate::platform_rs::timer::{
    DurationMono, DurationUnknown, current_boot_time, current_mono_time, zx_msec, zx_sec,
};
use core::cmp::{max, min};
use core::convert::Infallible;
use core::ffi::{c_char, c_int, c_void};
use core::mem::size_of;
use core::pin::Pin;
use core::ptr::{NonNull, from_mut, from_ref, null_mut, slice_from_raw_parts_mut};
use core::sync::atomic::{AtomicBool, Ordering};
use kprint::{kformat, kprint};
use ksync::{KMutex, guarded};
use libc::stdio::FILE;
use phys_handoff::BootConstants;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zbi::HwRebootReason;
use zr::slice_from_raw_parts;
use zx_status::Status;
use zx_types::zx_instant_mono_t;

// This banner is load-bearing as it's used by Feedback to extract the serial log dump.
// Please notify //src/developer/forensics/OWNERS upon changing.
// LINT.IfChange
const SERIAL_LOG_DUMP_BEGIN: &[u8] = b"--- BEGIN SERIAL LOG DUMP ---";
const SERIAL_LOG_DUMP_END: &[u8] = b"--- END SERIAL LOG DUMP ---";
// LINT.ThenChange(//src/developer/forensics/feedback/reboot_log/reboot_log.cc)

/// Writes the recovered persistent debuglog `dlog`, if non-empty, through `write`.
///
/// Always wraps `dlog` in `SERIAL_LOG_DUMP_BEGIN` and `SERIAL_LOG_DUMP_END` so userspace feedback
/// extracts it into `log.serial.previous_boot.txt` without colliding with the crashlog's `DLOG`
/// dump.
fn write_recovered_dlog(write: &mut impl FnMut(&[u8]), dlog: &[u8]) {
    if dlog.is_empty() {
        return;
    }
    write(SERIAL_LOG_DUMP_BEGIN);
    write(b"\n");
    write(dlog);
    if !dlog.ends_with(b"\n") {
        write(b"\n");
    }
    write(SERIAL_LOG_DUMP_END);
    write(b"\n");
}

/// Writes the crashlog `payload` and recovered persistent debuglog `dlog` through `write`.
fn write_payload_and_recovered_dlog(write: &mut impl FnMut(&[u8]), payload: &[u8], dlog: &[u8]) {
    if !payload.is_empty() {
        write(payload);
        if !dlog.is_empty() && !payload.ends_with(b"\n") {
            write(b"\n");
        }
    }
    write_recovered_dlog(write, dlog);
}

/// # Safety
///
/// Always safe to call; only inspects `len`.
unsafe extern "C" fn null_file_write(_ptr: *mut c_void, _str: *const c_char, len: usize) -> c_int {
    debug_assert!(len <= c_int::MAX as usize);
    len as c_int
}

// SAFETY: `null_file_write` ignores `_ptr` and `_str` and only uses `len`.
const NULL_FILE: FILE = unsafe { FILE::new(Some(null_file_write), null_mut()) };

/// RAM-mapped crashlog implementation.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct MappedCrashlog {
    // Safety invariant: Either empty (null pointer, len 0), or pointing to a single allocated
    // object derived from `range: &'static mut [u8]` (created after architectural CPU/cache
    // feature initialization completed), 8-byte aligned, of `len <= isize::MAX` initialized bytes,
    // carrying active provenance valid for reads and writes and unaliased outside `self` (aside
    // from `render_target` and `recovered_log.payload`), whose outward data-cache-line-aligned
    // range does not wrap around `usize` and remains mapped for the lifetime of the kernel.
    crashlog_buffer: *mut [u8],
    // Safety invariant: Either empty (null pointer, len 0), or derived from `crashlog_buffer` at
    // `crashlog_buffer + size_of::<RamCrashlogV1>()` with length
    // `crashlog_buffer.len() - size_of::<RamCrashlogV1>()`.
    render_target: *mut [u8],

    recovered_log: RecoveredRamCrashlog,
    log_recovery_result: Result<(), Status>,

    #[mutex]
    uptime_updater_lock: KMutex<TrackedSpinlock>,
    // Safety invariant: Whenever `uptime_updater_lock` is held and `uptime_updater_enabled` is
    // `false`, `uptime_updater_timer` is idle (neither queued in any timer list nor active on any
    // CPU), and no `uptime_updater_callback` invocation is in flight or can start.
    #[guarded_by(uptime_updater_lock)]
    uptime_updater_enabled: bool,
    // Safety invariant: Structurally pinned for the lifetime of `Self` (`Self` is `!Unpin` and can
    // only be constructed via `PinInit`). Never accessed via `&mut Timer` or `Pin<&mut Timer>`
    // while armed or active. `Self::uptime_updater_callback` is the sole callback ever registered
    // on it, and `set_oneshot` / `set_oneshot_or_rearm` are never called on it. External
    // `set_deadline`/`cancel` calls are serialized by `uptime_updater_lock`, while
    // `uptime_updater_callback` re-arms it from within the callback without acquiring
    // `uptime_updater_lock`.
    #[pin]
    uptime_updater_timer: Timer,

    /// Make sure we print the crashlog status to the debuglog only once, no matter
    /// how many times [`Self::recover`] is called.
    status_printed_to_debuglog: AtomicBool,
    update_interval: DurationMono,
}

// SAFETY:
// - `crashlog_buffer`, `render_target`, and `recovered_log.payload` are either empty/null or point
//   to a `'static` backing buffer mapped for the lifetime of the kernel; all accesses to that
//   buffer are serialized by `uptime_updater_lock`, `Timer`'s synchronization/quiescence, and the
//   `Interface` `# Safety` contracts.
// - All other fields are `Send + Sync`: `recovered_log`'s scalar fields, `log_recovery_result`,
//   and `update_interval` are immutable after construction; `uptime_updater_lock` is a
//   `KMutex<TrackedSpinlock>`; `uptime_updater_enabled` is a `KCell<bool, _>` guarded by
//   `uptime_updater_lock`; `uptime_updater_timer` is `Timer: Send + Sync`; and
//   `status_printed_to_debuglog` is `AtomicBool`.
// - `PinnedDrop::drop` is thread-agnostic because it only calls
//   `enable_crashlog_uptime_updates(false)` and never deallocates the `'static` buffers.
unsafe impl Send for MappedCrashlog {}
// SAFETY: See `Send` safety comment above.
unsafe impl Sync for MappedCrashlog {}

impl MappedCrashlog {
    /// Default interval between periodic crashlog uptime updates.
    const DEFAULT_UPDATE_INTERVAL: DurationMono = DurationMono(zx_sec(1));

    /// Creates an in-place initializer for a [`MappedCrashlog`] backed by `range`.
    ///
    /// # Safety
    ///
    /// - If `range` is non-empty and 8-byte aligned, the caller must ensure that:
    ///   - Architectural CPU and cache feature initialization has completed before calling this
    ///     function.
    ///   - The outward range aligned to the architectural data cache line size covering
    ///     `[range.as_ptr(), range.as_ptr() + range.len())` does not wrap around `usize` and
    ///     remains a valid mapped kernel address range for the lifetime of the kernel (`'static`).
    /// - While uptime updates are enabled (from any call to
    ///   [`Interface::enable_crashlog_uptime_updates`] with `true` until a subsequent call with
    ///   `false` returns with no concurrent re-enabling), the initialized `MappedCrashlog` must
    ///   remain live and free of any `&mut MappedCrashlog` or `Pin<&mut MappedCrashlog>` aliases
    ///   (including entering `Drop`, e.g., by storing it in `'static` memory or disabling updates
    ///   before dropping it).
    pub unsafe fn new(range: &'static mut [u8]) -> impl PinInit<Self, Infallible> {
        // SAFETY: Forwards the caller's `# Safety` contract unchanged.
        unsafe { Self::new_internal(range, Self::DEFAULT_UPDATE_INTERVAL) }
    }

    /// Creates an in-place initializer for a [`MappedCrashlog`] backed by `range` using
    /// `update_interval` between periodic uptime updates.
    ///
    /// # Safety
    ///
    /// Same as [`Self::new`].
    unsafe fn new_internal(
        range: &'static mut [u8],
        update_interval: DurationMono,
    ) -> impl PinInit<Self, Infallible> {
        let crashlog_buffer: *mut [u8] =
            if range.is_empty() || !range.as_ptr().cast::<u64>().is_aligned() {
                slice_from_raw_parts_mut(null_mut(), 0)
            } else {
                from_mut(range)
            };
        let render_target: *mut [u8] = if crashlog_buffer.len() > size_of::<RamCrashlogV1>() {
            // SAFETY: `crashlog_buffer` has length `> size_of::<RamCrashlogV1>()`, so advancing by
            // `size_of::<RamCrashlogV1>()` stays within the same allocated object.
            unsafe {
                slice_from_raw_parts_mut(
                    crashlog_buffer.cast::<u8>().add(size_of::<RamCrashlogV1>()),
                    crashlog_buffer.len() - size_of::<RamCrashlogV1>(),
                )
            }
        } else {
            slice_from_raw_parts_mut(null_mut(), 0)
        };

        let mut recovered_log = RecoveredRamCrashlog::default();
        let mut log_recovery_result = Err(Status::INTERNAL);
        if !crashlog_buffer.is_empty() {
            // Go ahead and "recover" the log right now. All this will do is verify the
            // various CRCs and extract the results if everything checks out. We don't
            // want to do this more than once.
            // SAFETY: `crashlog_buffer` is derived from `range: &'static mut [u8]`, is non-empty
            // and 8-byte aligned, lies within a single allocated object of
            // `crashlog_buffer.len()` initialized bytes (`<= isize::MAX`), and is exclusively
            // accessible during construction.
            match unsafe {
                ram_crashlog_recover(
                    NonNull::new(crashlog_buffer.cast::<u8>()),
                    crashlog_buffer.len(),
                )
            } {
                Ok(log) => {
                    recovered_log = log;
                    log_recovery_result = Ok(());
                }
                Err(status) => {
                    log_recovery_result = Err(status);
                }
            }
        }

        pin_init!(Self {
            crashlog_buffer,
            render_target,
            recovered_log,
            log_recovery_result,
            uptime_updater_lock <- KMutex::init(),
            uptime_updater_enabled: false.into(),
            uptime_updater_timer <- Timer::init(ZX_CLOCK_MONOTONIC),
            status_printed_to_debuglog: AtomicBool::new(false),
            update_interval,
        })
    }

    fn should_print_crashlog_status(&self) -> bool {
        // `Relaxed` ordering is sufficient because this flag only gates one-time diagnostic
        // logging and does not synchronize other memory accesses.
        self.status_printed_to_debuglog
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Timer callback invoked periodically to stow the current uptime and re-arm the updater
    /// timer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - This function is invoked as the [`Timer`] callback for `thiz.uptime_updater_timer` in
    ///   interrupt context with interrupts and preemption disabled, `TimerLock` not held, and no
    ///   `ChainLockTransaction` active.
    /// - `arg` is non-null, properly aligned for [`MappedCrashlog`], and points to a live,
    ///   initialized, pinned [`MappedCrashlog`] (`thiz`) with no active `&mut MappedCrashlog` or
    ///   `Pin<&mut MappedCrashlog>` aliases for the duration of this call and across any re-armed
    ///   invocations until `thiz.uptime_updater_timer.cancel()` called from outside this callback
    ///   returns.
    /// - No other code concurrently accesses `thiz.crashlog_buffer` (neither `recover`,
    ///   `finalize`, `get_render_target` writes, nor another `update_uptime` call) during this
    ///   call or during any callback re-armed by it until `thiz.uptime_updater_timer.cancel()`
    ///   called from outside this callback returns.
    ///
    /// If these preconditions hold, this callback keeps interrupts disabled throughout and upon
    /// return, leaves `TimerLock` unlocked and no `ChainLockTransaction` active, does not unwind,
    /// and does not create `&mut Timer`, mutate non-`UnsafeCell` bytes of `_timer`, or drop/move
    /// `_timer`.
    unsafe extern "C" fn uptime_updater_callback(
        _timer: *mut Timer,
        _now: zx_instant_mono_t,
        arg: *mut c_void,
    ) {
        // SAFETY: By this function's `# Safety` contract, `arg` is non-null, properly aligned for
        // `MappedCrashlog`, and points to a live, initialized `MappedCrashlog` with no active
        // mutable aliases for the duration of this call.
        let thiz = unsafe { &*arg.cast::<Self>() };
        // SAFETY: By this function's `# Safety` contract, this executes inside the callback for
        // `thiz.uptime_updater_timer`, `thiz` remains live, pinned, and free of
        // `&mut MappedCrashlog` / `Pin<&mut MappedCrashlog>` aliases until external `cancel()`
        // returns, and no concurrent access to `thiz.crashlog_buffer` occurs during this call or
        // any callback re-armed by it until external `cancel()` returns.
        unsafe {
            thiz.update_uptime();
        }
    }

    /// Stows the current uptime into the crashlog buffer and arms the next periodic update timer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Either:
    ///   - `self.uptime_updater_lock` is held with `uptime_updater_enabled == true` and
    ///     `self.uptime_updater_timer` idle (not queued in any timer list, not active on any CPU,
    ///     and not concurrently being set or canceled), or
    ///   - this call executes from within [`Self::uptime_updater_callback`] for
    ///     `self.uptime_updater_timer`.
    /// - `self` remains live, pinned, and free of any `&mut MappedCrashlog` or
    ///   `Pin<&mut MappedCrashlog>` aliases for the duration of this call and until
    ///   `self.uptime_updater_timer.cancel()` called from outside [`Self::uptime_updater_callback`]
    ///   returns.
    /// - No other access to `self.crashlog_buffer` (including another `update_uptime`, `recover`,
    ///   `finalize`, or writes through `get_render_target`) runs concurrently with this call or
    ///   with any callback armed or re-armed by it until that external `cancel()` returns.
    ///
    /// If these preconditions hold and this function is entered with interrupts disabled,
    /// `TimerLock` unlocked, and no active `ChainLockTransaction`, it keeps interrupts disabled
    /// throughout and upon return, leaves `TimerLock` unlocked and no `ChainLockTransaction`
    /// active, does not unwind, and does not create `&mut Timer`, mutate non-`UnsafeCell` bytes of
    /// `self.uptime_updater_timer`, or drop or move it.
    unsafe fn update_uptime(&self) {
        // SAFETY: By `self.crashlog_buffer`'s safety invariant, `self.crashlog_buffer` is either
        // empty (`None`) or a single 8-byte-aligned backing buffer of
        // `self.crashlog_buffer.len()` initialized bytes (`<= isize::MAX`) created after
        // architectural CPU/cache feature initialization completed, valid for reads and writes and
        // unaliased outside `self`, whose outward data-cache-line-aligned range does not wrap
        // around `usize` and remains mapped for the life of the kernel. By this function's
        // `# Safety` contract, no other access to `self.crashlog_buffer` occurs concurrently.
        let _ = unsafe {
            ram_crashlog_stow(
                NonNull::new(self.crashlog_buffer.cast::<u8>()),
                self.crashlog_buffer.len(),
                None,
                0,
                ZirconCrashReason::Unknown,
                current_boot_time().0,
                current_mono_time().0,
            )
        };

        let next_update_time = Deadline::after_mono(
            self.update_interval,
            TimerSlack::new(DurationUnknown(self.update_interval.0 / 2), SlackMode::Center),
        );
        // SAFETY: `MappedCrashlog` is `!Unpin`, has all private fields, and can only be
        // constructed via `PinInit` (`Self::new` or `Self::new_internal`), so `self` and its
        // structurally pinned `#[pin]` field `uptime_updater_timer` remain pinned in memory until
        // dropped.
        let timer = unsafe { Pin::new_unchecked(&self.uptime_updater_timer) };
        // SAFETY:
        // - `timer` (`Pin<&Timer>`) remains pinned, initialized, live, and free of `&mut Timer` /
        //   `Pin<&mut Timer>` aliases until `Timer::cancel` called from outside the callback
        //   returns, by this function's `# Safety` contract and `self.uptime_updater_timer`'s
        //   safety invariant.
        // - `(Self::uptime_updater_callback, from_ref(self))` satisfies `Timer::set_deadline`'s
        //   callback contract: `Timer::set_deadline`'s `# Safety` postconditions guarantee the
        //   callback is invoked for `self.uptime_updater_timer` in interrupt context with
        //   interrupts and preemption disabled, `TimerLock` not held, and no
        //   `ChainLockTransaction` active, with happens-before from this stow; because
        //   `Self::uptime_updater_callback` is the sole callback ever registered on
        //   `self.uptime_updater_timer` and its `# Safety` postconditions guarantee it keeps
        //   interrupts disabled throughout, no two callback invocations execute concurrently;
        //   `from_ref(self)` is non-null, aligned, initialized, live, pinned, and free of
        //   `&mut MappedCrashlog` / `Pin<&mut MappedCrashlog>` aliases until external `cancel()`
        //   returns, and this function's `# Safety` contract excludes all other `crashlog_buffer`
        //   accesses until external `cancel()` returns, discharging
        //   `Self::uptime_updater_callback`'s `# Safety` preconditions; and
        //   `Self::uptime_updater_callback`'s `# Safety` postconditions satisfy all callback
        //   obligations of `Timer::set_deadline`.
        // - By this function's `# Safety` contract together with `self.uptime_updater_timer`'s and
        //   `self.uptime_updater_enabled`'s safety invariants, external `set_deadline` and
        //   `cancel` calls are serialized by `self.uptime_updater_lock`, `set_oneshot` and
        //   `set_oneshot_or_rearm` are never called on `self.uptime_updater_timer`, no external
        //   `set_deadline` runs while `Self::uptime_updater_callback` is active, and an
        //   in-callback `set_deadline` is explicitly permitted concurrently with an external
        //   `cancel()`.
        unsafe {
            timer.set_deadline(
                &next_update_time,
                Self::uptime_updater_callback,
                from_ref(self).cast_mut().cast::<c_void>(),
            );
        }
    }
}

// SAFETY: `self.render_target` is either empty or points into `self.crashlog_buffer` (`'static`
// backing buffer), which is valid for writes and unaliased once `enable_crashlog_uptime_updates`
// is disabled during platform halt.
unsafe impl Interface for MappedCrashlog {
    fn get_render_target(&self) -> *mut [u8] {
        self.render_target
    }

    unsafe fn finalize(&self, reason: ZirconCrashReason, mut amt: usize) {
        // Whatever the user tells us, the amt of the crashlog render target which was
        // filled cannot exceed the amount that we originally reported, nor can it be
        // larger than what a u32 can hold.
        amt = min(amt, self.render_target.len());
        amt = min(amt, u32::MAX as usize);

        // The RAM crashlog module will gracefully handle a `None` buffer or 0 length here;
        // no need to explicitly check that they are valid.
        // SAFETY: By `self.crashlog_buffer`'s and `self.render_target`'s safety invariants,
        // `self.crashlog_buffer` is either empty (`None`) or a single 8-byte-aligned backing
        // buffer of `self.crashlog_buffer.len()` initialized bytes (`<= isize::MAX`) created after
        // architectural CPU/cache feature initialization completed, valid for reads and writes and
        // unaliased outside `self` (except by the in-place `self.render_target` at
        // `self.crashlog_buffer + size_of::<RamCrashlogV1>()`), whose outward
        // data-cache-line-aligned range does not wrap around `usize` and remains mapped for the
        // life of the kernel, and `amt <= self.render_target.len()`. The caller upholds
        // `Interface::finalize`'s `# Safety` contract (single-threaded halt access with uptime
        // updates disabled and no concurrent `recover` or render-target writes).
        let _ = unsafe {
            ram_crashlog_stow(
                NonNull::new(self.crashlog_buffer.cast::<u8>()),
                self.crashlog_buffer.len(),
                NonNull::new(self.render_target.cast::<u8>()),
                amt as u32,
                reason,
                current_boot_time().0,
                current_mono_time().0,
            )
        };
    }

    unsafe fn recover(&self, tgt: Option<&FILE>) -> usize {
        // If the user didn't supply a target FILE to render to, use the NULL_FILE
        // instead so that we compute a proper length for them as we go.
        let tgt: &FILE = tgt.unwrap_or(&NULL_FILE);

        // Create a string representation of the HW reboot reason.
        let hw_reason = BootConstants::get().hw_reboot_reason;
        let mut str_hw_reason_buf = [0u8; 16];
        let str_hw_reason: &[u8] = match hw_reason {
            HwRebootReason::UNDEFINED => b"UNKNOWN",
            HwRebootReason::COLD => b"COLD BOOT",
            HwRebootReason::WARM => b"WARM BOOT",
            HwRebootReason::BROWNOUT => b"BROWNOUT",
            HwRebootReason::WATCHDOG => b"HW WATCHDOG",
            HwRebootReason::USER_HARD_RESET => b"USER HARD RESET",
            _ => kformat!(&mut str_hw_reason_buf, "0x{:08x}", hw_reason.as_raw()),
        };

        if let Err(status) = self.log_recovery_result
            && self.should_print_crashlog_status()
        {
            kprint!(
                "Crashlog: Failed to recover crashlog.  Result {}, HW Reboot Reason \"{:s}\"\n",
                status.into_raw(),
                str_hw_reason
            );
        }

        // Persistent debuglog recovery runs independently of the crashlog header, so a recovered
        // persistent debuglog may exist even when no valid crashlog header is present.
        let dlog = persistent_dlog_get_recovered_log().unwrap_or(&[]);

        // If we failed to recover any crashlog or persistent dlog and there is no HW reboot
        // reason, simply report the size as 0.
        if self.log_recovery_result.is_err()
            && hw_reason == HwRebootReason::UNDEFINED
            && dlog.is_empty()
        {
            return 0;
        }

        // From then on, we always return something, starting with the HW reboot reason.
        let mut fmt_buf = [0u8; 80];
        let mut written: usize = 0;
        let mut write = |bytes: &[u8]| {
            written = written.wrapping_add(max(tgt.write(bytes), 0) as usize);
        };
        write(kformat!(&mut fmt_buf, "HW REBOOT REASON ({:s})\n\n", str_hw_reason));

        if self.log_recovery_result.is_err() {
            write(
                b"WARNING - Could not recover crashlog from RAM. \
Only HW reboot reason is available.\n",
            );
            write_recovered_dlog(&mut write, dlog);
            return written;
        }

        // OK, we have a log. Currently, the log is expected to be nothing but text,
        // so we need to take the structured information we have access to and put it
        // into string form. This includes:
        //
        // 1) The uptime estimate
        // 2) The runtime estimate
        // 3) The "software" reboot reason.
        // 4) The payload damage indicator (only if there was potential damage to the
        //    payload)
        //
        // The first few lines of text need to be structured so that they can be
        // understood by the crash-log harvester up in userland. Right now, this is
        // just a loose convention. Someday, it would be good to pass this data in a
        // much more structured form.
        let rlog = &self.recovered_log;
        let str_reason: &[u8] = match ZirconCrashReason::try_from(rlog.reason) {
            Ok(ZirconCrashReason::Unknown) => b"UNKNOWN",
            Ok(ZirconCrashReason::Oom) => b"OOM",
            Ok(ZirconCrashReason::Panic) => b"KERNEL PANIC",
            Ok(ZirconCrashReason::SoftwareWatchdog) => b"SW WATCHDOG",
            Ok(ZirconCrashReason::NoCrash) => b"NO CRASH",
            Ok(ZirconCrashReason::UserspaceRootJobTermination) => b"USERSPACE ROOT JOB TERMINATION",
            Ok(ZirconCrashReason::Invalid) | Err(_) => b"<null>",
        };

        if self.should_print_crashlog_status() {
            // Provide some basic details about the crashlog we recovered in the kernel
            // log. This can assist in debugging failure in CI/CQ where we might have
            // access to serial logs, but nothing else.
            let uptime_msec = rlog.uptime / zx_msec(1);
            if ZirconCrashReason::try_from(rlog.reason) == Ok(ZirconCrashReason::NoCrash) {
                kprint!(
                    "Crashlog: Clean reboot. Uptime ({}.{:03} sec) HW Reason \"{:s}\"\n",
                    uptime_msec / 1000,
                    uptime_msec % 1000,
                    str_hw_reason
                );
            } else {
                kprint!(
                    "Crashlog: Uptime ({}.{:03} sec) SW Reason \"{:s}\" HW Reason \"{:s}\" \
Payload {:s} PLen {}\n",
                    uptime_msec / 1000,
                    uptime_msec % 1000,
                    str_reason,
                    str_hw_reason,
                    if rlog.payload_valid { "valid" } else { "invalid" },
                    rlog.payload_len
                );
            }
        }

        // Second line must give the Zircon reboot reason, and be followed by two newlines.
        write(kformat!(&mut fmt_buf, "ZIRCON REBOOT REASON ({:s})\n\n", str_reason));

        // Uptime estimate comes next with a newline between the tag and the actual number
        write(kformat!(&mut fmt_buf, "UPTIME (ms)\n{}\n", rlog.uptime / zx_msec(1)));

        // Runtime estimate comes next with a newline between the tag and the actual number.
        write(kformat!(&mut fmt_buf, "RUNTIME (ms)\n{}\n", rlog.runtime / zx_msec(1)));

        if !rlog.payload_valid {
            write(
                b"WARNING - The following crashlog payload failed length/CRC sanity checks \
and may contain errors!\n",
            );
        }

        let payload: &[u8] = if let Some(payload_ptr) = rlog.payload
            && rlog.payload_len != 0
        {
            // SAFETY: By `ram_crashlog_recover`'s safety-usable invariant, `payload_ptr` points to
            // `rlog.payload_len` initialized bytes within `self.crashlog_buffer` (`<= isize::MAX`),
            // and `recover` is called before `enable_crashlog_uptime_updates(true)` or `finalize`
            // modifies the buffer.
            unsafe {
                slice_from_raw_parts(payload_ptr.as_ptr().cast_const(), rlog.payload_len as usize)
            }
        } else {
            &[]
        };
        write_payload_and_recovered_dlog(&mut write, payload, dlog);

        // Report the total length.
        written
    }

    /// Enables or disables periodic uptime updates. See
    /// [`Interface::enable_crashlog_uptime_updates`].
    ///
    /// # Safety-usable invariant
    ///
    /// When called with `enabled == false` from outside `MappedCrashlog::uptime_updater_callback`
    /// and with no subsequent or concurrent call with `enabled == true`, upon return periodic
    /// uptime updates are disabled (`uptime_updater_timer` is neither queued nor active on any
    /// CPU), no further `uptime_updater_callback` invocation will start, and all crashlog buffer
    /// writes performed by prior uptime updates happen-before return.
    fn enable_crashlog_uptime_updates(&self, enabled: bool) {
        ksync::lock!(let mut guard = self.lock_uptime_updater_lock());

        if *guard.uptime_updater_enabled() == enabled {
            return;
        }

        if enabled {
            *guard.as_mut().uptime_updater_enabled_mut() = true;
            // SAFETY:
            // - `uptime_updater_lock` is held, `uptime_updater_enabled` was `false` (so by
            //   `uptime_updater_enabled`'s safety invariant `uptime_updater_timer` is idle), and
            //   `uptime_updater_enabled` is now `true`.
            // - By `MappedCrashlog::new`'s `# Safety` contract and `self`'s `PinInit`
            //   construction, `self` remains live, pinned, and free of `&mut MappedCrashlog` /
            //   `Pin<&mut MappedCrashlog>` aliases until a subsequent
            //   `enable_crashlog_uptime_updates(false)` returns with no concurrent re-enabling (or
            //   forever if never called). The `else` branch below calls external
            //   `self.uptime_updater_timer.cancel()` under `uptime_updater_lock` before storing
            //   `false` and returning, and `uptime_updater_callback` never calls
            //   `enable_crashlog_uptime_updates`.
            // - `Interface::recover`, `Interface::finalize`, and `Interface`'s render-target
            //   `# Safety` contracts forbid concurrent buffer accesses while uptime updates are
            //   enabled, and `uptime_updater_lock` prevents another
            //   `enable_crashlog_uptime_updates(true)` until `cancel()` completes.
            unsafe {
                self.update_uptime();
            }
        } else {
            // `uptime_updater_callback` is the sole callback ever registered on
            // `uptime_updater_timer`, never acquires `uptime_updater_lock`, and keeps interrupts
            // disabled throughout, so waiting inside `Timer::cancel()` for an in-flight callback
            // on another CPU cannot deadlock. Holding `uptime_updater_lock` across `cancel()`
            // serializes concurrent external calls (`set_oneshot` and `set_oneshot_or_rearm` are
            // never called on `uptime_updater_timer`), and canceling before storing `false`
            // preserves `uptime_updater_enabled`'s safety invariant at every statement (per
            // `Timer::cancel`'s `# Safety-usable invariant`).
            self.uptime_updater_timer.cancel();
            *guard.as_mut().uptime_updater_enabled_mut() = false;
        }
    }
}

#[pinned_drop]
impl PinnedDrop for MappedCrashlog {
    fn drop(self: Pin<&mut Self>) {
        // Callers must disable uptime updates before dropping `MappedCrashlog` (per
        // `MappedCrashlog::new`'s `# Safety` contract); assert in debug builds and cancel here as
        // defense-in-depth.
        #[cfg(debug_assertions)]
        {
            ksync::lock!(let guard = self.lock_uptime_updater_lock());
            debug_assert!(!*guard.uptime_updater_enabled());
        }
        self.enable_crashlog_uptime_updates(false);
    }
}

/// MappedCrashlog tests.
#[cfg(ktest)]
#[unittest::suite(name = "mapped_crashlog")]
mod tests {
    use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
    use crate::kernel::scheduler::peek_active_mask;
    use crate::kernel::thread::{self, ThreadPtr};
    use crate::kernel::types::{cpu_num_t, remove_cpu_from_mask};
    use core::marker::PhantomData;
    use core::mem::DropGuard;
    use kalloc::Box;
    use kalloc::prelude::*;
    use libc::stdio::StringFile;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_gt, assert_ok, assert_true, expect_eq, expect_gt, expect_ok, expect_true, unwrap_ok,
        unwrap_some,
    };
    use zerocopy::IntoBytes;

    const CRASHLOG_BUFFER_SIZE: usize = 256;
    zr::static_assert!(CRASHLOG_BUFFER_SIZE.is_multiple_of(size_of::<u64>()));
    const TEST_INTERVAL: DurationMono = DurationMono::from_micros(100);
    const TEST_PAYLOAD: &[u8] = b"test panic payload\n";

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        needle.is_empty() || haystack.windows(needle.len()).any(|window| window == needle)
    }

    struct TestBuf {
        buf: [u8; 512],
        len: usize,
    }

    impl TestBuf {
        fn new() -> Self {
            Self { buf: [0; 512], len: 0 }
        }

        fn push(&mut self, bytes: &[u8]) {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }

        fn as_bytes(&self) -> &[u8] {
            &self.buf[..self.len]
        }
    }

    /// Verify recovered crashlog length matches written bytes without trailing NULs.
    #[test]
    fn recover_length_and_payload_test() {
        let crashlog_range = unwrap_some!(alloc_leaked_crashlog_range());
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed. By `alloc_leaked_crashlog_range`'s `# Safety-usable invariant`,
        // `crashlog_range` is an exclusively owned, 8-byte-aligned kernel heap allocation of
        // `CRASHLOG_BUFFER_SIZE` initialized bytes (`<= isize::MAX`) whose outward
        // data-cache-line-aligned range lies within mapped kernel heap pages without wrapping
        // `usize`, and `TEST_PAYLOAD` is a disjoint slice valid for reads of `TEST_PAYLOAD.len()`
        // bytes (`<= isize::MAX`).
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(crashlog_range.as_mut_ptr()),
                CRASHLOG_BUFFER_SIZE,
                Some(NonNull::from_ref(TEST_PAYLOAD).cast::<u8>()),
                TEST_PAYLOAD.len() as u32,
                ZirconCrashReason::Panic,
                0,
                0,
            )
        };
        assert_ok!(res);

        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed; `alloc_leaked_crashlog_range`'s `# Safety-usable invariant` guarantees
        // `crashlog_range` is a leaked 8-byte-aligned kernel heap allocation whose outward
        // data-cache-line-aligned range does not wrap `usize` and remains mapped for `'static`;
        // and uptime updates are never enabled on this test instance.
        let crashlog_init = unsafe { MappedCrashlog::new(crashlog_range) };
        stack_pin_init!(let crashlog = crashlog_init);

        // First pass: measure the recovered crashlog length with `tgt = None`, as
        // `crashlog_to_vmo` does when sizing `/boot/log/last-panic.txt`.
        // SAFETY: `recover` is called before `enable_crashlog_uptime_updates(true)` or `finalize`.
        let measured_len = unsafe { crashlog.recover(None) };
        assert_gt!(measured_len, TEST_PAYLOAD.len());

        // Allocate an output buffer large enough to hold the entire crashlog even if the bug
        // inflated `measured_len` by `TEST_PAYLOAD.len()`, plus one byte reserved by `StringFile`
        // for a trailing NUL terminator.
        let mut output_buffer = unwrap_some!(
            Box::<[u8]>::try_new_zeroed_init_slice(measured_len + TEST_PAYLOAD.len() + 1).ok()
        );
        let mut string_file = StringFile::new(&mut output_buffer);
        let written_len = string_file.with_file(|scoped_file| {
            // SAFETY: `scoped_file.as_mut_ptr()` points to a valid `FILE` for the duration of the
            // closure, and `recover` preconditions hold as above.
            unsafe { crashlog.recover(Some(&*scoped_file.as_mut_ptr())) }
        });

        expect_eq!(measured_len, written_len);
        expect_eq!(written_len, string_file.as_bytes().len());
        expect_true!(contains(string_file.as_bytes(), b"ZIRCON REBOOT REASON (KERNEL PANIC)\n\n"));
        expect_true!(contains(string_file.as_bytes(), TEST_PAYLOAD));
    }

    /// Returns two distinct online, scheduler-active CPUs if at least two exist, or `None`.
    fn two_active_cpus() -> Option<(cpu_num_t, cpu_num_t)> {
        let mut mask = get_online_mask() & peek_active_mask();
        if mask.count_ones() < 2 {
            return None;
        }
        let cpu_a = remove_cpu_from_mask(&mut mask);
        let cpu_b = remove_cpu_from_mask(&mut mask);
        Some((cpu_a, cpu_b))
    }

    /// Allocates and intentionally leaks an 8-byte-aligned zeroed crashlog buffer for `'static`
    /// use in [`MappedCrashlog::new`] or [`MappedCrashlog::new_internal`].
    ///
    /// # Safety-usable invariant
    ///
    /// When returning `Some(range)`, `range` is a non-empty, 8-byte-aligned, exclusively owned
    /// leaked kernel heap allocation of `CRASHLOG_BUFFER_SIZE` initialized bytes (`<= isize::MAX`)
    /// whose outward data-cache-line-aligned range lies within mapped kernel heap pages without
    /// wrapping `usize` and remains mapped for `'static`.
    fn alloc_leaked_crashlog_range() -> Option<&'static mut [u8]> {
        let storage =
            Box::<[u64]>::try_new_zeroed_init_slice(CRASHLOG_BUFFER_SIZE / size_of::<u64>())
                .ok()?;
        let raw_words = Box::into_raw(storage);
        // SAFETY: `raw_words` comes from `Box::into_raw` on a non-empty, zero-initialized `[u64]`
        // heap allocation, so it is non-null, aligned for `u64`, points to a single live
        // allocation of initialized elements, and is exclusively owned and intentionally leaked
        // for `'static` with no other aliases.
        let words: &'static mut [u64] = unsafe { &mut *raw_words };
        Some(words.as_mut_bytes())
    }

    /// Pins the current thread to `cpu` and returns its [`ThreadPtr`] alongside a `!Send + !Sync`
    /// guard that restores the previous affinity on drop.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is called after `LK_INIT_LEVEL_THREADING` on a live thread, with
    /// `cpu` online and scheduler-active, and with no lock on the current thread, no scheduler
    /// queue lock, and no `ChainLockTransaction` active on entry or when the guard drops on this
    /// same thread.
    ///
    /// On return, the returned [`ThreadPtr`] refers to the calling thread and remains valid while
    /// the calling thread is live.
    unsafe fn pin_current_to_cpu(cpu: cpu_num_t) -> (ThreadPtr, DropGuard<(), impl FnOnce(())>) {
        // SAFETY: Caller guarantees post-threading context.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the live current thread, `cpu` is online and scheduler-active, and
        // caller guarantees no lock on `current`, no scheduler queue lock, and no
        // `ChainLockTransaction` is active.
        let previous_affinity = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu)) };
        let not_send_sync: PhantomData<*mut ()> = PhantomData;
        let guard = DropGuard::new((), move |()| {
            let _not_send_sync = not_send_sync;
            // SAFETY: The guard is `!Send + !Sync` (the closure captures `not_send_sync`) and
            // captures `current` and `previous_affinity` immutably, so safe code cannot replace
            // them through `DropGuard`'s `DerefMut` (`Target = ()`) or move the guard across
            // threads. Drop therefore runs on this same live thread, and the caller guarantees no
            // lock on `current`, no scheduler queue lock, and no `ChainLockTransaction` is active.
            let _ = unsafe { current.set_cpu_affinity(previous_affinity) };
        });
        (current, guard)
    }

    /// Recovers the crashlog header from `crashlog` while periodic uptime updates are quiesced.
    ///
    /// # Safety
    ///
    /// `crashlog` must be backed by `alloc_leaked_crashlog_range`, periodic uptime updates must be
    /// disabled (`enable_crashlog_uptime_updates(false)` returned with no concurrent re-enabling),
    /// and all prior writes to `crashlog.crashlog_buffer` must happen-before this call with no
    /// concurrent accesses for its duration.
    unsafe fn recover_idle_crashlog(
        crashlog: &MappedCrashlog,
    ) -> Result<RecoveredRamCrashlog, Status> {
        // SAFETY: By `crashlog.crashlog_buffer`'s safety invariant (backed by
        // `alloc_leaked_crashlog_range`), the pointer is either empty (`None`, rejected without
        // dereferencing) or a single 8-byte-aligned allocation valid for reads of
        // `crashlog.crashlog_buffer.len()` initialized bytes (`<= isize::MAX`, non-wrapping). By
        // this function's `# Safety` contract (and `MappedCrashlog::enable_crashlog_uptime_updates`
        // when recovering after disable), prior writes happen-before this call and the buffer is
        // unmodified for its duration.
        unsafe {
            ram_crashlog_recover(
                NonNull::new(crashlog.crashlog_buffer.cast::<u8>()),
                crashlog.crashlog_buffer.len(),
            )
        }
    }

    /// Stows a zero-payload marker with `reason`, sleeps briefly, and recovers the header to check
    /// that no stray timer callback overwrote the buffer.
    ///
    /// # Safety
    ///
    /// Same as [`recover_idle_crashlog`]; additionally, no concurrent accesses to
    /// `crashlog.crashlog_buffer` or `crashlog.render_target` may occur across this call (and the
    /// caller must be in blockable thread context).
    unsafe fn stow_and_recover_after_quiescence(
        crashlog: &MappedCrashlog,
        reason: ZirconCrashReason,
    ) -> Result<RecoveredRamCrashlog, Status> {
        // SAFETY: By `crashlog.crashlog_buffer`'s safety invariant (backed by
        // `alloc_leaked_crashlog_range`), the buffer is either empty (`None`) or a single
        // 8-byte-aligned allocation of `len()` initialized bytes (`<= isize::MAX`) created after
        // CPU/cache feature init, valid for reads and writes, non-wrapping outward to cache-line
        // boundaries, and unaliased outside `crashlog`. By this function's `# Safety` contract,
        // updates are quiesced and no concurrent access occurs during this call.
        unsafe {
            ram_crashlog_stow(
                NonNull::new(crashlog.crashlog_buffer.cast::<u8>()),
                crashlog.crashlog_buffer.len(),
                None,
                0,
                reason,
                current_boot_time().0,
                current_mono_time().0,
            )?;
        }
        thread::sleep_relative(DurationMono::from_millis(5))?;
        // SAFETY: The `ram_crashlog_stow` above completed synchronously on this thread, and by
        // this function's `# Safety` contract updates remain quiesced with no concurrent accesses.
        unsafe { recover_idle_crashlog(crashlog) }
    }

    /// Verifies disabling uptime updates from a remote CPU while the callback fires does not hang.
    #[test]
    fn uptime_updates_disable_races_with_callback_test() {
        const ITERATIONS: usize = 400;

        let crashlog_range = unwrap_some!(alloc_leaked_crashlog_range());
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed; `alloc_leaked_crashlog_range`'s `# Safety-usable invariant` guarantees
        // `crashlog_range` is a leaked 8-byte-aligned kernel heap allocation whose outward
        // data-cache-line-aligned range does not wrap `usize` and stays mapped for `'static`;
        // `crashlog.into_ref()` below eliminates all `Pin<&mut MappedCrashlog>` aliases before
        // enabling updates; and `_disable` invokes `enable_crashlog_uptime_updates(false)` (whose
        // `# Safety-usable invariant` guarantees quiescence) before `crashlog` drops.
        let crashlog_init = unsafe { MappedCrashlog::new_internal(crashlog_range, TEST_INTERVAL) };
        stack_pin_init!(let crashlog = crashlog_init);
        let crashlog = crashlog.into_ref();
        let _disable = DropGuard::new(crashlog, |crashlog| {
            crashlog.enable_crashlog_uptime_updates(false);
        });

        let cpu_pair = two_active_cpus();
        let pin = cpu_pair.map(|(cpu_a, _)| {
            // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING`,
            // `cpu_a` is online and scheduler-active, and no lock on the current thread, scheduler
            // queue lock, or `ChainLockTransaction` is active here or when `pin` drops.
            unsafe { pin_current_to_cpu(cpu_a) }
        });
        for i in 0..ITERATIONS {
            if let (Some((current, _)), Some((cpu_a, _))) = (&pin, cpu_pair) {
                // SAFETY: `current` is the live current thread (per `pin_current_to_cpu`'s
                // `# Safety` postcondition), `cpu_a` is online and scheduler-active, and no lock
                // on `current`, scheduler queue lock, or `ChainLockTransaction` is active.
                let _ = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu_a)) };
            }
            crashlog.enable_crashlog_uptime_updates(true);

            if let (Some((current, _)), Some((_, cpu_b))) = (&pin, cpu_pair) {
                // SAFETY: `current` is the live current thread (per `pin_current_to_cpu`'s
                // `# Safety` postcondition), `cpu_b` is online and scheduler-active, and no lock
                // on `current`, scheduler queue lock, or `ChainLockTransaction` is active.
                let _ = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu_b)) };
            }
            // Sweep delays across multiple timer periods so `enable(false)` collides with the
            // periodic callback firing on `cpu_a`.
            let spin_until =
                current_mono_time() + DurationMono::from_micros(((i % 200) + 1) as i64);
            while current_mono_time() < spin_until {
                libarch::r#yield();
            }
            crashlog.enable_crashlog_uptime_updates(false);
        }

        // Verify periodic timer callbacks actually execute while enabled by checking that the
        // stowed runtime advances past a timestamp taken after `enable(true)` returns.
        crashlog.enable_crashlog_uptime_updates(true);
        let after_enable = current_mono_time();
        expect_ok!(thread::sleep_relative(DurationMono::from_millis(5)));
        crashlog.enable_crashlog_uptime_updates(false);
        // SAFETY: `crashlog` was built from `alloc_leaked_crashlog_range`, is test-local, and
        // `enable_crashlog_uptime_updates(false)` returned above (guaranteeing quiescence and
        // happens-before per its `# Safety-usable invariant`).
        let periodic = unwrap_ok!(unsafe { recover_idle_crashlog(&crashlog) });
        expect_eq!(periodic.reason, ZirconCrashReason::Unknown as u32);
        expect_gt!(periodic.runtime, after_enable.0);

        // Verify no stray callback fires or overwrites the finalized crashlog after disabling.
        // SAFETY: Same as above, and kernel unit tests run in blockable thread context.
        let recovered = unwrap_ok!(unsafe {
            stow_and_recover_after_quiescence(&crashlog, ZirconCrashReason::Panic)
        });
        expect_eq!(recovered.reason, ZirconCrashReason::Panic as u32);
    }

    /// Tests that a disabled-dlog placeholder stays intact alongside a recovered serial log.
    #[test]
    fn disabled_dlog_stub_preserved_with_recovered_dlog_test() {
        const PAYLOAD: &[u8] = b"panic buffer: empty\n\n\
--- BEGIN DLOG DUMP ---\n\
DLOG -> Crashlog disabled\n\n\
--- END DLOG DUMP ---\n";
        const DLOG: &[u8] = b"==== WEDGE DUMP ====\nline 2\n";

        let mut out = TestBuf::new();
        write_payload_and_recovered_dlog(&mut |b| out.push(b), PAYLOAD, DLOG);
        assert_true!(
            out.as_bytes()
                == b"panic buffer: empty\n\n\
--- BEGIN DLOG DUMP ---\n\
DLOG -> Crashlog disabled\n\n\
--- END DLOG DUMP ---\n\
--- BEGIN SERIAL LOG DUMP ---\n\
==== WEDGE DUMP ====\n\
line 2\n\
--- END SERIAL LOG DUMP ---\n"
        );
    }

    /// Tests that a disabled-dlog placeholder stays intact when no log was recovered.
    #[test]
    fn disabled_dlog_stub_preserved_when_recovered_dlog_empty_test() {
        const PAYLOAD: &[u8] = b"panic buffer: empty\n\n\
--- BEGIN DLOG DUMP ---\n\
DLOG -> Crashlog disabled\n\n\
--- END DLOG DUMP ---\n";

        let mut out = TestBuf::new();
        write_payload_and_recovered_dlog(&mut |b| out.push(b), PAYLOAD, b"");
        assert_true!(out.as_bytes() == PAYLOAD);
    }

    /// Tests that a real debuglog dump stays intact alongside a recovered persistent log.
    #[test]
    fn real_dlog_dump_preserved_with_recovered_dlog_test() {
        const PAYLOAD: &[u8] = b"panic buffer: empty\n\n\
--- BEGIN DLOG DUMP ---\n\
crashlog dlog\n\
--- END DLOG DUMP ---\n";
        const DLOG: &[u8] = b"persistent dlog\n";

        let mut out = TestBuf::new();
        write_payload_and_recovered_dlog(&mut |b| out.push(b), PAYLOAD, DLOG);
        assert_true!(
            out.as_bytes()
                == b"panic buffer: empty\n\n\
--- BEGIN DLOG DUMP ---\n\
crashlog dlog\n\
--- END DLOG DUMP ---\n\
--- BEGIN SERIAL LOG DUMP ---\n\
persistent dlog\n\
--- END SERIAL LOG DUMP ---\n"
        );
    }

    /// Tests that a recovered persistent log uses SERIAL LOG DUMP markers on an empty payload.
    #[test]
    fn empty_payload_with_recovered_dlog_test() {
        const DLOG: &[u8] = b"watchdog bite";

        let mut out = TestBuf::new();
        write_payload_and_recovered_dlog(&mut |b| out.push(b), b"", DLOG);
        assert_true!(
            out.as_bytes()
                == b"--- BEGIN SERIAL LOG DUMP ---\n\
watchdog bite\n\
--- END SERIAL LOG DUMP ---\n"
        );
    }

    /// Tests that a missing trailing newline in payload is inserted before the serial log header.
    #[test]
    fn payload_without_trailing_newline_with_recovered_dlog_test() {
        const PAYLOAD: &[u8] = b"truncated payload";
        const DLOG: &[u8] = b"serial line\n";

        let mut out = TestBuf::new();
        write_payload_and_recovered_dlog(&mut |b| out.push(b), PAYLOAD, DLOG);
        assert_true!(
            out.as_bytes()
                == b"truncated payload\n\
--- BEGIN SERIAL LOG DUMP ---\n\
serial line\n\
--- END SERIAL LOG DUMP ---\n"
        );
    }
}
