// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::Thread;
use super::current::current_get;
use crate::kernel::relaxed_atomic::{RelaxedAtomicI64, RelaxedAtomicU32};
use crate::kernel::types::cpu_mask_t;
use crate::platform_rs::timer::{DurationMono, InstantMono};
use core::marker::PhantomData;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use thread_layout_bindings as layout;
use zr::static_assert;
use zx_types::zx_instant_mono_t;

/// Per-thread preemption state.
#[repr(C)]
pub struct PreemptionState {
    /// `state` contains three fields:
    ///
    ///  * a 15-bit preempt disable counter (bits 0-14)
    ///  * a 15-bit eager resched disable counter (bits 15-29)
    ///  * a 2-bit for TimesliceExtensionFlags (bits 30-31)
    ///
    /// This is a single field so that both counters and the flags can be compared
    /// against zero with a single memory access and comparison.
    ///
    /// `state`'s counts are modified by interrupt handlers, but the counts are
    /// always restored to their original value before the interrupt handler
    /// returns, so modifications are not visible to the interrupted thread.
    state: RelaxedAtomicU32,

    /// `preempts_pending` tracks pending reschedules to both local and remote CPUs
    /// due to activity in the context of the current thread.
    ///
    /// This value can be changed asynchronously by an interrupt handler.
    ///
    /// `preempts_pending` should only be non-zero:
    ///  * if `preempt_disable_count()` or `eager_resched_disable_count()` are non-zero, or
    ///  * after `preempt_disable_count()` or `eager_resched_disable_count()` have been
    ///    decremented, while `preempts_pending` is being checked.
    pub(super) preempts_pending: RelaxedAtomicU32,

    /// The maximum duration of the thread's timeslice extension.
    ///
    /// This field is only valid when `state`'s
    /// `TIMESLICE_EXTENSION_PRESENT` flag is set.
    ///
    /// This field may only be accessed by its owning thread or in an interrupt
    /// context of the owning thread.  When reading this field, be sure to issue a
    /// `compiler_fence` (Rust's `atomic_signal_fence`; a compiler barrier) with acquire semantics
    /// after observing the Present flag.  Likewise, when writing this field, use a
    /// `compiler_fence` with release semantics prior to setting the Present
    /// flag.  By using these fences, we ensure the flag and field value remain in
    /// sync.
    timeslice_extension: RelaxedAtomicI64,

    /// The deadline at which the thread timeslice extension expires.
    ///
    /// This field is only valid when `TIMESLICE_EXTENSION_ACTIVE` flag is
    /// set.
    ///
    /// This field may only be accessed by its owning thread or in an interrupt
    /// context of the owning thread.  When reading this field, be sure to issue a
    /// `compiler_fence` (Rust's `atomic_signal_fence`; a compiler barrier) with acquire semantics
    /// after observing the Active flag.  Likewise, when writing this field, use a
    /// `compiler_fence` with release semantics prior to setting the Active
    /// flag.  By using these fences, we ensure the flag and field value remain in
    /// sync.
    timeslice_extension_deadline: RelaxedAtomicI64,
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Flush: u32 {
        const LOCAL = 0x1;
        const REMOTE = 0x2;
        const ALL = Self::LOCAL.bits() | Self::REMOTE.bits();
    }
}

// counts the number of times a thread's timeslice extension was activated (see
// `PreemptionState::set_timeslice_extension`).
crate::counters::define_kcounter!(THREAD_TIMESLICE_EXTENDED, "thread.timeslice_extended", Sum);

impl PreemptionState {
    /// Creates a new zero-initialized [`PreemptionState`].
    #[inline]
    pub const fn new() -> Self {
        Self {
            state: RelaxedAtomicU32::new(0),
            preempts_pending: RelaxedAtomicU32::new(0),
            timeslice_extension: RelaxedAtomicI64::new(0),
            timeslice_extension_deadline: RelaxedAtomicI64::new(0),
        }
    }

    /// Counters contained in state_ are limited to 15 bits.
    const MAX_COUNT_VALUE: u32 = 0x7fff;
    /// The preempt disable count is in the lowest 15 bits.
    const PREEMPT_DISABLE_MASK: u32 = Self::MAX_COUNT_VALUE;
    /// The eager resched disable count is in the next highest 15 bits.
    const EAGER_RESCHED_DISABLE_SHIFT: u32 = 15;
    /// Mask selecting the eager resched disable count.
    const EAGER_RESCHED_DISABLE_MASK: u32 =
        Self::MAX_COUNT_VALUE << Self::EAGER_RESCHED_DISABLE_SHIFT;
    /// Finally, the timeslice extension flags are the highest 2 bits.
    const TIMESLICE_EXTENSION_FLAGS_SHIFT: u32 = 30;
    /// Mask selecting the timeslice extension flags.
    const TIMESLICE_EXTENSION_FLAGS_MASK: u32 =
        !(Self::PREEMPT_DISABLE_MASK | Self::EAGER_RESCHED_DISABLE_MASK);
    /// Thread has a timeslice extension that may or may not be Active.
    const TIMESLICE_EXTENSION_PRESENT: u32 = 0b01 << Self::TIMESLICE_EXTENSION_FLAGS_SHIFT;
    /// Thread has an Active (in use) timeslice extension.
    const TIMESLICE_EXTENSION_ACTIVE: u32 = 0b10 << Self::TIMESLICE_EXTENSION_FLAGS_SHIFT;

    /// Returns true if preemption is enabled for this thread: both counts are zero and there is
    /// no runtime extension.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    pub fn preempt_is_enabled(&self) -> bool {
        let state = self.state.load();
        state == 0
    }

    /// Returns the thread's preempt disable count.
    #[inline]
    pub fn preempt_disable_count(&self) -> u32 {
        Self::preempt_disable_count_of(self.state.load())
    }

    /// Returns the thread's eager resched disable count.
    #[inline]
    pub fn eager_resched_disable_count(&self) -> u32 {
        Self::eager_resched_disable_count_of(self.state.load())
    }

    /// Returns `true` if local preemption is unconditionally disabled by a non-zero preempt-disable
    /// or eager-resched-disable count (ignoring expiring timeslice extensions).
    ///
    /// # Safety-usable invariant
    ///
    /// If this returns `true`, either `self.preempt_disable_count() != 0` or
    /// `self.eager_resched_disable_count() != 0` (and therefore `!self.preempt_is_enabled()`).
    #[inline]
    pub(super) fn preempt_is_hard_disabled(&self) -> bool {
        (self.state.load() & (Self::PREEMPT_DISABLE_MASK | Self::EAGER_RESCHED_DISABLE_MASK)) != 0
    }

    /// Returns the thread's pending preemptions mask.
    #[inline]
    pub fn preempts_pending(&self) -> cpu_mask_t {
        self.preempts_pending.load()
    }

    /// Clears the thread's pending preemptions mask.
    #[inline]
    pub fn preempts_pending_clear(&self) {
        self.preempts_pending.store(0);
    }

    /// Adds `mask` to the thread's pending preemptions mask.
    #[inline]
    pub fn preempts_pending_add(&self, mask: cpu_mask_t) {
        self.preempts_pending.fetch_or(mask);
    }

    // `<kernel/thread.h>` duplicates these inline fast paths for C++ callers; keep them in sync.
    // LINT.IfChange(PreemptionStateFastPaths)
    /// PreemptDisable() increments the preempt disable counter for the current
    /// thread. While preempt disable is non-zero, preemption of the thread is
    /// disabled, including preemption from interrupt handlers. During this time,
    /// any call to Reschedule() will only record that a reschedule is pending, and
    /// won't do a context switch.
    ///
    /// Note that this does not disallow blocking operations (e.g.
    /// mutex.Acquire()). Disabling preemption does not prevent switching away from
    /// the current thread if it blocks.
    ///
    /// A call to `preempt_disable()` must be matched by a later call to
    /// `preempt_reenable()` to decrement the preempt disable counter.
    #[inline]
    pub fn preempt_disable(&self) {
        let old_state = self.state.fetch_add(1);
        assert!(
            Self::preempt_disable_count_of(old_state) < Self::MAX_COUNT_VALUE,
            "preempt disable count overflow: old_state: {old_state:#x}"
        );
    }

    /// PreemptReenable() decrements the preempt disable counter and flushes any
    /// pending local preemption operation.  Callers must ensure that they are
    /// calling from a context where blocking is allowed, as the call may result in
    /// the immediate preemption of the calling thread.
    ///
    /// Blocking must be allowed (`debug_assert!`ed on the flush path, as in C++).
    ///
    /// # Safety
    ///
    /// - `self` must be the *current* thread's preemption state: the flush may reschedule the
    ///   current thread, and `&self` survives that only because the current thread outlives its
    ///   own run.
    /// - The call must pair with a prior, still unmatched [`Self::preempt_disable`] on the
    ///   current thread, and it must not drop both disable counts to zero while any
    ///   [`PreemptDisabledToken`] is live.
    #[inline]
    pub unsafe fn preempt_reenable(&self) {
        let old_state = self.state.fetch_sub(1);
        // Fast path: count drops to zero, no eager resched count, no extension, nothing pending.
        if old_state == 1 {
            // Order the state RMW before the preempts_pending load for same-CPU interrupts.
            core::sync::atomic::compiler_fence(Ordering::SeqCst);
            if self.preempts_pending.load() != 0 {
                // SAFETY: The `self`, pairing, and token obligations are forwarded from the
                // caller, and `old_state == 1` satisfies the slow-path counter preconditions.
                unsafe { self.preempt_reenable_slow(old_state) };
            }
            return;
        }
        // Return early when preemption remains disabled: either one of the counters stays
        // non-zero, or (since `old_state != 1` above) an inactive timeslice extension (for
        // example, while holding a `CriticalMutex`) is present without `TIMESLICE_EXTENSION_ACTIVE`
        // set. Only take the early return when the preempt disable count was at least one so the
        // underflow case falls through to the slow path, which asserts on it.
        if Self::preempt_disable_count_of(old_state) != 0
            && (!Self::has_active_timeslice_extension(old_state)
                || (old_state & (Self::PREEMPT_DISABLE_MASK | Self::EAGER_RESCHED_DISABLE_MASK))
                    > 1)
        {
            return;
        }
        // SAFETY: The `self`, pairing, and token obligations are forwarded from the caller, and
        // `old_state` was produced by the `fetch_sub(1)` above with the non-zero counter and
        // inactive-extension cases already returned early.
        unsafe { self.preempt_reenable_slow(old_state) }
    }

    /// The uncommon remainder of [`Self::preempt_reenable`], after the inline fast-path checks;
    /// `old_state` is the `state` value before the decrement. Kept out of line so that the hot
    /// entry point stays small enough to inline.
    ///
    /// # Safety
    ///
    /// As [`Self::preempt_reenable`], and the caller has already decremented the preempt disable
    /// count once, observing `old_state` with
    /// `Self::eager_resched_disable_count_of(old_state) == 0 &&
    /// Self::preempt_disable_count_of(old_state) == 1` (or an underflow with
    /// `Self::preempt_disable_count_of(old_state) == 0`, which panics).
    #[cold]
    #[inline(never)]
    unsafe fn preempt_reenable_slow(&self, old_state: u32) {
        assert!(
            Self::preempt_disable_count_of(old_state) != 0,
            "preempt disable count underflow: unmasked preemption state: {old_state:#x}"
        );

        // First, check for the expected situation of dropping the preempt count to zero
        // with a zero eager resched disable count and no timeslice extension.  The inline
        // wrapper only gets here in that case when a preemption is pending, so flush directly.
        if old_state == 1 {
            // SAFETY: Forwarded from the caller.
            unsafe { self.flush_pending_continued(Flush::LOCAL) };
            return;
        }

        // Things must be more complicated.  The inline wrapper already returned when either
        // counter was still non-zero, so the counters are both zero.  At this point, we must
        // have a timeslice extension installed.  This extension may be inactive, active and
        // not-yet-expired, or active and expired.

        // Is there an active extension?
        if Self::has_active_timeslice_extension(old_state) {
            // Has it expired?
            if self.clear_active_timeslice_extension_if_expired() {
                // It has.  We can flush.
                debug_assert!(self.preempt_is_enabled());
                // SAFETY: Forwarded from the caller.
                unsafe { self.flush_pending(Flush::LOCAL) };
            }
        }

        // We have an extension that's either inactive or active+unexpired.
    }

    /// PreemptReenableDelayFlush() decrements the preempt disable counter, but
    /// deliberately does _not_ flush any pending local preemption operation.
    /// Instead, if local preemption has become enabled again after the count
    /// drops, and the local pending bit is set, the method will clear the bit and
    /// return true.  Otherwise, it will return false.
    ///
    /// This method may only be called when interrupts are disabled and blocking is
    /// not allowed.
    ///
    /// Callers of this method are "taking" ownership of the responsibility to
    /// ensure that preemption on the local CPU takes place in the near future
    /// after the call if the method returns true.
    ///
    /// Use of this method is strongly discouraged outside of top-level interrupt
    /// glue and early threading setup.
    ///
    /// TODO(johngro): Consider replacing the bool return type with a move-only
    /// RAII type which wraps the bool, and ensures that preemption event _must_
    /// happen, either by having the user call a method on the object to manually
    /// force the preemption event, or when the object destructs.
    ///
    /// # Safety
    ///
    /// - `self` must be the *current* thread's preemption state, with interrupts disabled and
    ///   blocking disallowed.
    /// - The call must pair with a prior, still unmatched [`Self::preempt_disable`] on the current
    ///   thread, and it must not drop both disable counts to zero while any
    ///   [`PreemptDisabledToken`] is live.
    #[must_use]
    #[inline]
    pub unsafe fn preempt_reenable_delay_flush(&self) -> bool {
        debug_assert!(crate::arch_rs::ints_disabled());
        debug_assert!(crate::arch_rs::blocking_disallowed());

        let old_state = self.state.fetch_sub(1);

        // First, check for the expected situation of dropping the preempt count to zero
        // with a zero eager resched disable count and no timeslice extension.
        if old_state == 1 {
            let local_mask = crate::kernel::types::cpu_num_to_mask(crate::arch_rs::curr_cpu_num());
            let prev_mask = self.preempts_pending.fetch_and(!local_mask);
            return (local_mask & prev_mask) != 0;
        }
        // Are either of the counters non-zero?  Only take the early return when the preempt
        // disable count was at least one: the underflow case (count already zero) must fall
        // through to the slow path, which asserts on it.
        if Self::preempt_disable_count_of(old_state) != 0
            && (old_state & (Self::PREEMPT_DISABLE_MASK | Self::EAGER_RESCHED_DISABLE_MASK)) > 1
        {
            // We've got a non-zero count in one of the counters.
            return false;
        }
        self.preempt_reenable_delay_flush_slow(old_state)
    }

    /// The uncommon remainder of [`Self::preempt_reenable_delay_flush`], after the inline
    /// fast-path checks; `old_state` is the `state` value before the decrement. Kept out of line
    /// so that the hot entry point stays small enough to inline. Only reached when
    /// `Self::eager_resched_disable_count_of(old_state) == 0 &&
    /// Self::preempt_disable_count_of(old_state) == 1` and `old_state != 1` (or on underflow with
    /// `Self::preempt_disable_count_of(old_state) == 0`, which panics).
    #[must_use]
    #[cold]
    #[inline(never)]
    fn preempt_reenable_delay_flush_slow(&self, old_state: u32) -> bool {
        assert!(
            Self::preempt_disable_count_of(old_state) != 0,
            "preempt disable count underflow: unmasked preemption state: {old_state:#x}"
        );
        debug_assert!(Self::has_timeslice_extension(old_state));

        // The inline wrapper already returned when either counter was still non-zero, so the
        // counters are both zero.  At this point, we must have a timeslice
        // extension installed.  This extension may be inactive, active and
        // not-yet-expired, or active and expired.

        // Is there an active extension?
        if Self::has_active_timeslice_extension(old_state) {
            // Has it expired?
            if self.clear_active_timeslice_extension_if_expired() {
                // It has.
                debug_assert!(self.preempt_is_enabled());
                let local_mask =
                    crate::kernel::types::cpu_num_to_mask(crate::arch_rs::curr_cpu_num());
                let prev_mask = self.preempts_pending.fetch_and(!local_mask);
                return (local_mask & prev_mask) != 0;
            }
        }

        // We have an extension that's either inactive or active+unexpired.
        false
    }

    /// EagerReschedDisable() increments the eager resched disable counter for the
    /// current thread. When early resched disable is non-zero, issuing local and
    /// remote preemptions is disabled, including from interrupt handlers. During
    /// this time, any call to Reschedule() or other scheduler entry points that
    /// imply a reschedule will only record the pending reschedule for the affected
    /// CPU, but will not perform reschedule IPIs or a local context switch.
    ///
    /// As with PreemptDisable, blocking operations are still allowed while
    /// eager resched disable is non-zero.
    ///
    /// A call to `eager_resched_disable()` must be matched by a later call to
    /// `eager_resched_reenable()` to decrement the eager resched disable counter.
    #[inline]
    pub fn eager_resched_disable(&self) {
        let old_state = self.state.fetch_add(1 << Self::EAGER_RESCHED_DISABLE_SHIFT);
        assert!(
            Self::eager_resched_disable_count_of(old_state) < Self::MAX_COUNT_VALUE,
            "eager resched disable count overflow: old_state: {old_state:#x}"
        );
    }

    /// EagerReschedReenable() decrements the eager resched disable counter and
    /// flushes pending local and/or remote preemptions if enabled, respectively.
    ///
    /// Blocking must be allowed (`debug_assert!`ed on the local flush path, as in C++).
    ///
    /// # Safety
    ///
    /// - `self` must be the *current* thread's preemption state (see [`Self::preempt_reenable`]).
    /// - The call must pair with a prior, still unmatched [`Self::eager_resched_disable`] on the
    ///   current thread, and it must not drop both disable counts to zero while any
    ///   [`PreemptDisabledToken`] is live.
    #[inline]
    pub unsafe fn eager_resched_reenable(&self) {
        let old_state = self.state.fetch_sub(1 << Self::EAGER_RESCHED_DISABLE_SHIFT);
        // Fast path: count drops to zero, no preempt disable count, no extension, nothing pending.
        if old_state == 1 << Self::EAGER_RESCHED_DISABLE_SHIFT {
            // Order the state RMW before the preempts_pending load for same-CPU interrupts.
            core::sync::atomic::compiler_fence(Ordering::SeqCst);
            if self.preempts_pending.load() != 0 {
                // SAFETY: The `self`, pairing, and token obligations are forwarded from the
                // caller, and `old_state` has eager resched disable count 1.
                unsafe { self.eager_resched_reenable_slow(old_state) };
            }
            return;
        }
        if Self::eager_resched_disable_count_of(old_state) > 1 {
            // Nothing to do since eager resched disable implies preempt disable.
            return;
        }
        // SAFETY: The `self`, pairing, and token obligations are forwarded from the caller, and
        // `old_state` was produced by the `fetch_sub` above with the
        // `eager_resched_disable_count_of(old_state) > 1` case already returned early.
        unsafe { self.eager_resched_reenable_slow(old_state) }
    }

    /// The uncommon remainder of [`Self::eager_resched_reenable`], after the inline fast-path
    /// checks; `old_state` is the `state` value before the decrement. Kept out of line so that
    /// the hot entry point stays small enough to inline.
    ///
    /// # Safety
    ///
    /// As [`Self::eager_resched_reenable`], and the caller has already decremented the eager
    /// resched disable count once, observing `old_state` with
    /// `Self::eager_resched_disable_count_of(old_state) == 1` (or an underflow with
    /// `Self::eager_resched_disable_count_of(old_state) == 0`, which panics).
    #[cold]
    #[inline(never)]
    unsafe fn eager_resched_reenable_slow(&self, old_state: u32) {
        assert!(
            Self::eager_resched_disable_count_of(old_state) != 0,
            "eager resched disable count underflow: unmasked preemption state: {old_state:#x}"
        );

        // First check the expected case.
        if old_state == 1 << Self::EAGER_RESCHED_DISABLE_SHIFT {
            // Counts are both zero and there's no timeslice extension.  The inline wrapper only
            // gets here in that case when a preemption is pending, so flush directly.
            //
            // Flushing all might reschedule this CPU, make sure it's OK to block.
            // SAFETY: Forwarded from the caller.
            unsafe { self.flush_pending_continued(Flush::ALL) };
            return;
        }

        // The inline wrapper already returned when the eager resched disable count was still
        // non-zero (nothing to do since eager resched disable implies preempt disable).

        // We know we can at least flush remote.  Can we also flush local?
        if Self::preempt_disable_count_of(old_state) > 0 {
            // Nope, we've got a non-zero preempt disable count.
            // SAFETY: Forwarded from the caller.
            unsafe { self.flush_pending(Flush::REMOTE) };
            return;
        }

        // Is there an active extension?
        if Self::has_active_timeslice_extension(old_state) {
            // Has it expired?
            if self.clear_active_timeslice_extension_if_expired() {
                // Yes, preempt disable count is zero and the active extension has
                // expired.  We can flush all.
                debug_assert!(self.preempt_is_enabled());
                // SAFETY: Forwarded from the caller.
                unsafe { self.flush_pending(Flush::ALL) };
                return;
            }
            // Extension is active, can't flush local.
        }

        // We have an inactive extension or an unexpired active extension.  Either
        // way, we can flush remote, but not local.
        // SAFETY: Forwarded from the caller.
        unsafe { self.flush_pending(Flush::REMOTE) };
    }
    // LINT.ThenChange(//zircon/kernel/include/kernel/thread.h:PreemptionStateFastPaths)

    /// Sets a timeslice extension if one is not already set.
    ///
    /// This method should only be called in normal thread context.
    ///
    /// Returns false if a timeslice extension was already present or if the
    /// supplied duration is <= 0.
    ///
    /// Note: It OK to call this from a context where preemption is (hard)
    /// disabled.  If preemption is requested while the preempt disable count is
    /// non-zero and a timeslice extension is in place, the extension will be
    /// activated, but preemption will not occur until the count has dropped to
    /// zero and the extension has expired or has been clear.
    #[inline]
    pub fn set_timeslice_extension(
        &self,
        extension_duration: zx_types::zx_duration_mono_t,
    ) -> bool {
        if extension_duration <= 0 {
            return false;
        }

        let state = self.state.load();
        if Self::has_timeslice_extension(state) {
            return false;
        }
        self.timeslice_extension.store(extension_duration);
        // Make sure that the timeslice extension value becomes visible to an
        // interrupt handler in this thread prior to the state flag becoming
        // visible.  See comment at |timeslice_extension|.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
        // Only the owning thread and same-CPU interrupt handlers mutate `state` while the thread
        // runs. Interrupt handlers restore the disable counts before returning and do not mutate
        // the timeslice extension bits when `TIMESLICE_EXTENSION_PRESENT` is clear, so a relaxed
        // store suffices instead of an atomic RMW.
        self.state.store(state | Self::TIMESLICE_EXTENSION_PRESENT);
        true
    }

    /// Unconditionally clears any timeslice extension.
    ///
    /// This method must be called in normal thread context because it may trigger
    /// local preemption.
    ///
    /// Blocking must be allowed (`debug_assert!`ed on the flush path, as in C++).
    ///
    /// # Safety
    ///
    /// `self` must be the *current* thread's preemption state (see [`Self::preempt_reenable`]).
    #[inline]
    pub unsafe fn clear_timeslice_extension(&self) {
        // Clear any present or active timeslice extension. Only the owning thread and same-CPU
        // interrupt handlers mutate `state` while running; interrupt handlers restore the disable
        // counts before returning, and both extension bits are being cleared unconditionally.
        let new_state = self.state.load() & !Self::TIMESLICE_EXTENSION_FLAGS_MASK;
        self.state.store(new_state);
        // Order the state store before the `preempts_pending` load for same-CPU interrupts.
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        // Are the counters both zero?
        if new_state == 0 {
            // SAFETY: Forwarded from the caller.
            unsafe { self.flush_pending(Flush::LOCAL) };
        }
    }

    /// PreemptSetPending() marks a pending preemption for the given CPUs.
    ///
    /// This is similar to Reschedule(), except that it may only be used inside an
    /// interrupt handler while interrupts and preemption are disabled, between
    /// PreemptDisable() and PreemptReenable(). It is similar to Reschedule(),
    /// except that it does not need to be called with thread's lock held.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    pub fn preempt_set_pending(&self, reschedule_mask: cpu_mask_t) {
        debug_assert!(crate::arch_rs::ints_disabled());
        debug_assert!(crate::arch_rs::blocking_disallowed());
        debug_assert!(!self.preempt_is_enabled());

        // Latch the local CPU's mask before the atomic RMW below (interrupts are disabled, so the
        // CPU cannot change) so that the compiler can share it with the caller's copy.
        let local_cpu_mask = crate::kernel::types::cpu_num_to_mask(crate::arch_rs::curr_cpu_num());

        self.preempts_pending.fetch_or(reschedule_mask);

        // Are we pending for the local CPU?
        let local_cpu_in_resched_mask = (reschedule_mask & local_cpu_mask) != 0;
        if !local_cpu_in_resched_mask {
            // Nope.
            return;
        }

        self.evaluate_timeslice_extension();
    }

    /// Evaluate the thread's timeslice extension (if present), activating or
    /// expiring it as necessary.
    ///
    /// Returns whether preemption is enabled.
    ///
    /// # Safety-usable invariant
    ///
    /// Always returns `false` whenever `self.preempt_disable_count() > 0 ||
    /// self.eager_resched_disable_count() > 0` (regardless of any timeslice extension state).
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    pub fn evaluate_timeslice_extension(&self) -> bool {
        let old_state = self.state.load();
        if old_state == 0 {
            // No counts, no extension.  The common case.
            return true;
        }
        self.evaluate_timeslice_extension_slow(old_state)
    }

    /// The uncommon remainder of [`Self::evaluate_timeslice_extension`], after the inline
    /// fast-path check; `old_state` is the `state` value just loaded. Kept out of line so that the
    /// hot entry point stays small enough to inline.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[cold]
    #[inline(never)]
    fn evaluate_timeslice_extension_slow(&self, old_state: u32) -> bool {
        if !Self::has_timeslice_extension(old_state) {
            // No extension, but we have a non-zero count.
            return false;
        }

        if Self::has_active_timeslice_extension(old_state) {
            if !self.clear_active_timeslice_extension_if_expired() {
                return false;
            }
            // The active extension has expired.  If the counts are both zero, then
            // we're ready for preemption.
            return (old_state & !Self::TIMESLICE_EXTENSION_FLAGS_MASK) == 0;
        }

        // We have a not-yet-active extension.  Time to activate it.
        //
        // See comment at |timeslice_extension| for why the signal fence is needed.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Acquire);
        let extension_duration = self.timeslice_extension.load();
        if extension_duration <= 0 {
            // Already expired.
            self.state.fetch_and(!Self::TIMESLICE_EXTENSION_FLAGS_MASK);
            return (old_state & !Self::TIMESLICE_EXTENSION_FLAGS_MASK) == 0;
        }
        let deadline = (crate::platform_rs::timer::current_mono_time()
            + crate::platform_rs::timer::DurationMono(extension_duration))
        .0;
        self.timeslice_extension_deadline.store(deadline);
        // See comment at |timeslice_extension_deadline| for why the signal fence
        // is needed.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
        self.state.fetch_or(Self::TIMESLICE_EXTENSION_ACTIVE);
        Self::set_preemption_timer_for_extension(deadline);
        false
    }

    /// Resets the preemption state. This should only be called when reviving an
    /// idle/power thread that halted while taking a CPU offline.
    ///
    /// # Safety
    ///
    /// The owning thread must be halted (not running on any CPU) with its thread lock held
    /// exclusively and no [`PreemptDisabledToken`] for it live; `reset` exists only for
    /// [`revive_idle_power_thread`].
    pub(super) unsafe fn reset(&self) {
        // `Relaxed` ordering suffices because the owning idle/power thread is halted (not running
        // on any CPU) and its thread lock is held exclusively by `revive_idle_power_thread`, which
        // releases the lock before the thread can be scheduled again.
        self.state.store(0);
        self.preempts_pending.store(0);
        self.timeslice_extension.store(0);
        self.timeslice_extension_deadline.store(0);
    }

    const fn eager_resched_disable_count_of(state: u32) -> u32 {
        (state & Self::EAGER_RESCHED_DISABLE_MASK) >> Self::EAGER_RESCHED_DISABLE_SHIFT
    }

    const fn preempt_disable_count_of(state: u32) -> u32 {
        state & Self::PREEMPT_DISABLE_MASK
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    const fn has_timeslice_extension(state: u32) -> bool {
        (state & Self::TIMESLICE_EXTENSION_PRESENT) != 0
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    const fn has_active_timeslice_extension(state: u32) -> bool {
        (state & Self::TIMESLICE_EXTENSION_ACTIVE) != 0
    }

    /// Sets the preemption timer when a timeslice has been extended.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    fn set_preemption_timer_for_extension(deadline: zx_instant_mono_t) {
        // Interrupts must be disabled when calling PreemptReset.
        let _interrupt_disable = crate::arch_rs::InterruptDisableGuard::new();
        // SAFETY: Interrupts are disabled for the call, as `TimerQueue::PreemptReset` requires,
        // and `PerCpu::get_current()` returns the current CPU's `PerCpu`.
        unsafe {
            crate::kernel::percpu::PerCpu::get_current()
                .timer_queue
                .preempt_reset(InstantMono(deadline))
        };
        THREAD_TIMESLICE_EXTENDED.add(1);
    }

    /// Checks whether the active timeslice extension has expired and if so, clears
    /// it and returns true.
    ///
    /// Should only be called when there is an active timeslice extension.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    fn clear_active_timeslice_extension_if_expired(&self) -> bool {
        // Has the extension expired?
        //
        // See comment at |timeslice_extension_deadline| for why the signal fence is needed.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Acquire);
        if crate::platform_rs::timer::current_mono_time()
            >= crate::platform_rs::timer::InstantMono(self.timeslice_extension_deadline.load())
        {
            self.state.fetch_and(!Self::TIMESLICE_EXTENSION_FLAGS_MASK);
            return true;
        }
        false
    }

    /// Flushes local, remote, or all pending preemptions.
    ///
    /// This method is kept split from [`Self::flush_pending_continued`] so that the early-out
    /// case of no pending preemptions stays small and inlinable.
    ///
    /// # Safety
    ///
    /// `self` must be the *current* thread's preemption state: flushing a local preemption
    /// reschedules the current thread, and `&self` stays valid across that only because the
    /// current thread outlives its own run.
    #[inline]
    unsafe fn flush_pending(&self, flush: Flush) {
        // Early out to avoid unnecessarily taking the thread lock. This check races
        // any potential flush due to context switch, however, the context switch can
        // only clear bits that would have been flushed below, no new pending
        // preemptions are possible in the mask bits indicated by |flush|.
        if self.preempts_pending.load() == 0 {
            return;
        }
        core::hint::cold_path();
        // SAFETY: Forwarded from the caller.
        unsafe { self.flush_pending_continued(flush) }
    }

    /// The out-of-line part of [`Self::flush_pending`], entered only when a preemption is
    /// pending.
    ///
    /// # Safety
    ///
    /// As [`Self::flush_pending`].
    #[cold]
    #[inline(never)]
    unsafe fn flush_pending_continued(&self, flush: Flush) {
        // If we're flushing the local CPU, make sure OK to block since flushing
        // local may trigger a reschedule.
        debug_assert!(!flush.contains(Flush::LOCAL) || !crate::arch_rs::blocking_disallowed());

        let _interrupt_disable = crate::arch_rs::InterruptDisableGuard::new();
        // Recheck, pending preemptions could have been flushed by a context switch
        // before interrupts were disabled.
        let pending_mask = self.preempts_pending.load();

        // If there is a pending local preemption the scheduler will take care of
        // flushing all pending reschedules.
        let current_cpu_mask =
            crate::kernel::types::cpu_num_to_mask(crate::arch_rs::curr_cpu_num());
        if (pending_mask & current_cpu_mask) != 0 && flush.contains(Flush::LOCAL) {
            // Clear the local preempt pending flag before calling preempt.  Failure
            // to do this can cause recursion during scheduler::preempt if any code
            // (such as debug tracing code) attempts to disable and re-enable
            // preemption during the scheduling operation.
            self.preempts_pending.fetch_and(!current_cpu_mask);

            // TODO(johngro): We cannot be holding the current thread's lock while we do
            // this.  Is there a good way to enforce this requirement via either static
            // annotation or dynamic checks?
            //
            // `scheduler::preempt` requires that no `ChainLockTransaction` is active on this CPU
            // (`TA_EXCL(chainlock_transaction_token)` in C++).  Like the C++ `DEBUG_ASSERT` via
            // `ChainLockTransaction::AssertNoTransactionActive()`, this is a debug-only check:
            // `scheduler::preempt` enters `single_chain_lock_guard!`, whose
            // `ChainLockTransaction::register` asserts the same condition in release builds.
            crate::kconcurrent::debug_assert_no_transaction_active();
            // SAFETY: No `ChainLockTransaction` is active on the current CPU (debug-asserted
            // above, and asserted unconditionally by `ChainLockTransaction::register` inside
            // `scheduler::preempt`'s `single_chain_lock_guard!`), which is `scheduler::preempt`'s
            // only precondition. `self` is the *current* thread's preemption state (the caller's
            // contract), and the current thread outlives its own run, so `&self` stays valid
            // across the resulting context switch; `PreemptionState` is all relaxed atomics, so
            // the scheduler's and interrupt handlers' writes through it meanwhile are sound.
            unsafe {
                crate::kernel::scheduler::preempt(
                    crate::kernel::scheduler::PreemptType::FlushPending,
                );
            }
        } else if flush.contains(Flush::REMOTE) {
            // The current cpu is ignored by mp_reschedule if present in the mask.
            crate::kernel::mp::reschedule(pending_mask, 0);
            self.preempts_pending.fetch_and(current_cpu_mask);
        }
    }
}

// Compile-time layout and constant assertions against <kernel/thread_layout.h>.
static_assert!(size_of::<PreemptionState>() == size_of::<layout::PreemptionStateStorage>());
static_assert!(align_of::<PreemptionState>() == align_of::<layout::PreemptionStateStorage>());
static_assert!(offset_of!(PreemptionState, state) == layout::PreemptionStateLayout_kStateOffset);
static_assert!(
    offset_of!(PreemptionState, preempts_pending)
        == layout::PreemptionStateLayout_kPreemptsPendingOffset
);
static_assert!(
    offset_of!(PreemptionState, timeslice_extension)
        == layout::PreemptionStateLayout_kTimesliceExtensionOffset
);
static_assert!(
    offset_of!(PreemptionState, timeslice_extension_deadline)
        == layout::PreemptionStateLayout_kTimesliceExtensionDeadlineOffset
);
static_assert!(PreemptionState::MAX_COUNT_VALUE == layout::PreemptionStateLayout_kMaxCountValue);
static_assert!(
    PreemptionState::PREEMPT_DISABLE_MASK == layout::PreemptionStateLayout_kPreemptDisableMask
);
static_assert!(
    PreemptionState::EAGER_RESCHED_DISABLE_SHIFT
        == layout::PreemptionStateLayout_kEagerReschedDisableShift
);
static_assert!(
    PreemptionState::EAGER_RESCHED_DISABLE_MASK
        == layout::PreemptionStateLayout_kEagerReschedDisableMask
);
static_assert!(
    PreemptionState::TIMESLICE_EXTENSION_FLAGS_SHIFT
        == layout::PreemptionStateLayout_kTimesliceExtensionFlagsShift
);
static_assert!(
    PreemptionState::TIMESLICE_EXTENSION_FLAGS_MASK
        == layout::PreemptionStateLayout_kTimesliceExtensionFlagsMask
);
static_assert!(
    PreemptionState::TIMESLICE_EXTENSION_PRESENT
        == layout::PreemptionStateLayout_kTimesliceExtensionPresent
);
static_assert!(
    PreemptionState::TIMESLICE_EXTENSION_ACTIVE
        == layout::PreemptionStateLayout_kTimesliceExtensionActive
);

/// The current thread's [`PreemptionState`] (`Thread::Current::preemption_state()`), as a pointer
/// to the field alone so that no `&Thread` is formed.
///
/// The returned pointer remains valid for dereferencing as long as the calling thread continues
/// executing (for example, while preemption is disabled on the calling CPU).
///
/// # Safety
///
/// The calling CPU's current `Thread` pointer must have been initialized (i.e., after
/// `ConstructFirstThread` on the calling CPU).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline]
pub unsafe fn current_preemption_state() -> *const PreemptionState {
    let current = current_get();
    // SAFETY: Caller guarantees `current` is the valid, live current thread; projecting the field
    // through the raw pointer forms no reference.
    unsafe { &raw const (*current).preemption_state }
}

/// Increments the preempt disable counter for the current thread.
///
/// While preempt disable is non-zero, preemption of the thread is disabled, including preemption
/// from interrupt handlers. During this time, any call to `Reschedule()` will only record that a
/// reschedule is pending, and won't do a context switch.
///
/// Note: [`preempt_disable`] does not preclude a thread from blocking (e.g., waiting on a lock).
/// Disabling preemption does not prevent switching away from the current thread if it blocks.
///
/// A call to [`preempt_disable`] must be matched by a later call to [`preempt_reenable`] to
/// decrement the preempt disable counter.
#[inline]
pub fn preempt_disable() {
    // SAFETY: The current thread is alive for as long as code runs on it, and `PreemptionState`
    // is all relaxed atomics, so a shared reference to the field is sound while C++ and interrupt
    // handlers mutate it.
    unsafe { (*current_preemption_state()).preempt_disable() }
}

/// Decrements the preempt disable counter and flushes any pending local preemption operation.
///
/// Callers must ensure that they are calling from a context where blocking is allowed, as the call
/// may result in the immediate preemption of the calling thread.
///
/// # Safety
///
/// The call must pair with a prior, still unmatched [`preempt_disable`] on the current thread,
/// and it must not drop both disable counts to zero while any [`PreemptDisabledToken`] is live.
#[inline]
pub unsafe fn preempt_reenable() {
    // SAFETY: As in `preempt_disable`, `current_preemption_state()` is by construction the
    // current thread's preemption state, and the pairing and token obligations are forwarded
    // from the caller.
    unsafe { (*current_preemption_state()).preempt_reenable() }
}

/// Returns the pending preemption CPU mask on the current thread's `PreemptionState`
/// (`PreemptionState::preempts_pending`).
#[inline]
pub fn preempts_pending() -> cpu_mask_t {
    // SAFETY: As in `preempt_disable`, `current_preemption_state()` points to the current thread's
    // `PreemptionState`, which consists solely of relaxed atomics.
    unsafe { (*current_preemption_state()).preempts_pending() }
}

/// Returns the pending preemption CPU mask on `thread`'s `PreemptionState`
/// (`PreemptionState::preempts_pending`).
///
/// # Safety
///
/// The caller must ensure that `thread` points to a live `Thread`.
#[inline]
pub unsafe fn thread_preempts_pending(thread: *const Thread) -> cpu_mask_t {
    // SAFETY: Caller guarantees `thread` points to a live `Thread`, and `PreemptionState` consists
    // solely of relaxed atomics.
    unsafe { (*Thread::preemption_state_ptr(thread)).preempts_pending() }
}

/// Adds `mask` to the pending preemption CPU mask on the current thread's `PreemptionState`
/// (`PreemptionState::preempts_pending_add`).
#[inline]
pub fn preempts_pending_add(mask: cpu_mask_t) {
    // SAFETY: As in `preempt_disable`, `current_preemption_state()` points to the current thread's
    // `PreemptionState`, which consists solely of relaxed atomics.
    unsafe { (*current_preemption_state()).preempts_pending_add(mask) }
}

/// Adds `mask` to the pending preemption CPU mask on `thread`'s `PreemptionState`
/// (`PreemptionState::preempts_pending_add`).
///
/// # Safety
///
/// The caller must ensure that `thread` points to a live `Thread`.
#[inline]
pub unsafe fn thread_preempts_pending_add(thread: *mut Thread, mask: cpu_mask_t) {
    // SAFETY: Caller guarantees `thread` points to a live `Thread`, and `PreemptionState` consists
    // solely of relaxed atomics.
    unsafe { (*Thread::preemption_state_ptr(thread)).preempts_pending_add(mask) }
}

/// Increments the eager resched disable counter for the current thread.
///
/// When eager resched disable is non-zero, issuing local and remote preemptions is disabled,
/// including from interrupt handlers. During this time, any call to `Reschedule()` or other
/// scheduler entry points that imply a reschedule will only record the pending reschedule for the
/// affected CPU, but will not perform reschedule IPIs or a local context switch.
///
/// As with [`preempt_disable`], blocking operations are still allowed while eager resched disable
/// is non-zero.
///
/// A call to [`eager_resched_disable`] must be matched by a later call to
/// [`eager_resched_reenable`] to decrement the eager resched disable counter.
#[inline]
pub fn eager_resched_disable() {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).eager_resched_disable() }
}

/// Decrements the eager resched disable counter and flushes pending local and/or remote
/// preemptions if enabled, respectively.
///
/// # Safety
///
/// The call must pair with a prior, still unmatched [`eager_resched_disable`] on the current
/// thread, and it must not drop both disable counts to zero while any [`PreemptDisabledToken`] is
/// live.
#[inline]
pub unsafe fn eager_resched_reenable() {
    // SAFETY: As in `preempt_disable`, `current_preemption_state()` is by construction the
    // current thread's preemption state, and the pairing and token obligations are forwarded
    // from the caller.
    unsafe { (*current_preemption_state()).eager_resched_reenable() }
}

/// Returns the current thread's preemption disable count.
#[inline]
pub fn preempt_disable_count() -> u32 {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).preempt_disable_count() }
}

/// Returns the current thread's eager resched disable count.
#[inline]
pub fn eager_resched_disable_count() -> u32 {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).eager_resched_disable_count() }
}

/// Returns `true` if local preemption is unconditionally disabled on the current thread by an
/// explicit preempt-disable or eager-resched-disable count (ignoring expiring timeslice extensions
/// that can expire and trigger a local reschedule inside scheduler calls).
///
/// # Safety-usable invariant
///
/// If this returns `true`, either `preempt_disable_count() != 0` or
/// `eager_resched_disable_count() != 0` on the current thread (and therefore
/// `!preempt_is_enabled()`).
#[inline]
pub(super) fn preempt_hard_disabled() -> bool {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).preempt_is_hard_disabled() }
}

/// Marks a pending preemption for the current CPU on the current thread's preemption state.
///
/// This is similar to `Reschedule()`, except that it may only be used inside an interrupt handler
/// while interrupts and preemption are disabled, between [`preempt_disable`] and
/// [`preempt_reenable`]. Unlike `Reschedule()`, it does not need to be called with the thread's
/// lock held.
///
/// Supplies the C++ default argument `cpu_num_to_mask(arch_curr_cpu_num())`.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline]
pub fn preempt_set_pending() {
    // SAFETY: As in `preempt_disable`.
    unsafe {
        (*current_preemption_state()).preempt_set_pending(crate::kernel::types::cpu_num_to_mask(
            crate::arch_rs::curr_cpu_num(),
        ))
    }
}

/// Marks a pending preemption for `reschedule_mask` on the current thread's preemption state.
#[inline]
pub fn preempt_set_pending_mask(reschedule_mask: cpu_mask_t) {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).preempt_set_pending(reschedule_mask) }
}

/// Returns `true` if preemption is enabled for the current thread.
#[inline]
pub fn preempt_is_enabled() -> bool {
    // SAFETY: As in `preempt_disable`.
    unsafe { (*current_preemption_state()).preempt_is_enabled() }
}

/// Zero-sized capability token proving that preemption is disabled on the current thread via a
/// disable count (not merely a timeslice extension).
///
/// Corresponds to C++ `preempt_disabled_token`. This token is `!Send` and `!Sync` because
/// preemption state is CPU- and thread-local.
#[derive(Debug)]
pub struct PreemptDisabledToken {
    // Safety invariant: Preemption is disabled on the current thread via a disable count
    // (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`) for the lifetime of
    // this token, and it is `!Send` and `!Sync`.
    _private: PhantomData<*mut ()>,
}

zr::static_assert!(size_of::<PreemptDisabledToken>() == 0);
zr::static_assert!(align_of::<PreemptDisabledToken>() == 1);

impl PreemptDisabledToken {
    /// Creates a new capability token proving that preemption is disabled on the current thread
    /// via a disable count.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `preempt_disable_count() > 0 ||
    /// eager_resched_disable_count() > 0` on the current thread and that at least one disable
    /// count remains non-zero for the lifetime of the returned token.
    #[inline]
    pub const unsafe fn new() -> Self {
        Self { _private: PhantomData }
    }

    /// Asserts in debug builds that preemption is currently disabled on the current thread via a
    /// disable count.
    #[inline]
    pub fn assert_held(&self) {
        debug_assert!(preempt_disable_count() > 0 || eager_resched_disable_count() > 0);
    }
}

/// Sets a timeslice extension if one is not already set.
///
/// This function should only be called in normal thread context.
///
/// Returns `false` if a timeslice extension was already present or if the supplied duration is
/// `<= 0`.
///
/// Note: It is OK to call this from a context where preemption is (hard) disabled. If preemption
/// is requested while the preempt disable count is non-zero and a timeslice extension is in place,
/// the extension will be activated, but preemption will not occur until the count has dropped to
/// zero and the extension has expired or has been cleared.
#[inline]
pub fn preempt_set_timeslice_extension(duration: DurationMono) -> bool {
    // SAFETY: As in `preempt_disable`, and `current_preemption_state()` is by construction the
    // current thread's non-null, aligned preemption state.
    unsafe {
        NonNull::new_unchecked(current_preemption_state().cast_mut())
            .as_ref()
            .set_timeslice_extension(duration.0)
    }
}

/// Unconditionally clears any timeslice extension.
///
/// This function must be called in normal thread context because it may trigger local preemption.
#[inline]
pub fn preempt_clear_timeslice_extension() {
    // SAFETY: As in `preempt_disable`, and `current_preemption_state()` is by construction the
    // current thread's non-null, aligned preemption state.
    unsafe {
        NonNull::new_unchecked(current_preemption_state().cast_mut())
            .as_ref()
            .clear_timeslice_extension()
    }
}

/// Slow path for C++ `PreemptionState::PreemptReenable`.
///
/// # Safety
/// `preemption_state` is the current thread's `PreemptionState` on a running thread
/// (`ThreadState::Running`) in a context where blocking is allowed (`!blocking_disallowed()`), the
/// call pairs with a prior unmatched `PreemptDisable` on the current thread, the caller has
/// already decremented the preempt disable count once (observing `old_state` with
/// `PreemptionState::eager_resched_disable_count_of(old_state) == 0 &&
/// PreemptionState::preempt_disable_count_of(old_state) == 1`, or an underflow with
/// `PreemptionState::preempt_disable_count_of(old_state) == 0`), and the call does not drop both
/// disable counts to zero while any `PreemptDisabledToken` is live.
#[cold]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_preemption_state_preempt_reenable_slow(
    preemption_state: &PreemptionState,
    old_state: u32,
) {
    // SAFETY: The caller guarantees this is the current thread's state and the slow-path
    // preconditions of `preempt_reenable_slow`.
    unsafe { preemption_state.preempt_reenable_slow(old_state) };
}

/// Slow path for C++ `PreemptionState::EagerReschedReenable`.
///
/// # Safety
/// `preemption_state` is the current thread's `PreemptionState`, when
/// `PreemptionState::preempt_disable_count_of(old_state) == 0` the current thread is in
/// `ThreadState::Running` in a context where blocking is allowed (`!blocking_disallowed()`), the
/// call pairs with a prior unmatched `EagerReschedDisable` on the current thread, the caller has
/// already decremented the eager resched disable count once (observing `old_state` with
/// `PreemptionState::eager_resched_disable_count_of(old_state) == 1`, or an underflow with
/// `PreemptionState::eager_resched_disable_count_of(old_state) == 0`), and the call does not drop
/// both disable counts to zero while any `PreemptDisabledToken` is live.
#[cold]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_preemption_state_eager_resched_reenable_slow(
    preemption_state: &PreemptionState,
    old_state: u32,
) {
    // SAFETY: The caller guarantees this is the current thread's state and the slow-path
    // preconditions of `eager_resched_reenable_slow`.
    unsafe { preemption_state.eager_resched_reenable_slow(old_state) };
}
