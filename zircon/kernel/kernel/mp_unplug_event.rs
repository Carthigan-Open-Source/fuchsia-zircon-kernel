// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Synchronization events used to coordinate CPU unplug and power-state transitions.
//!
//! [`MpUnplugEvent`] and [`AutounsignalMpUnplugEvent`] wrap [`Event`] with an internal spinlock
//! so that a woken waiter returning from [`MpUnplugEvent::wait_deadline`] is guaranteed not to
//! observe completion until the signaler has finished `Event::signal_worker` and published the
//! spinlock release, making it safe for the waiter to immediately destroy or reuse the event.

use core::convert::Infallible;
use core::ffi::c_void;
use core::mem::{align_of, offset_of, size_of};
use core::ops::Deref;

use ksync::{KMutexGuard, LockClass};
use pin_init::{PinInit, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;

use crate::kconcurrent::assert_no_transaction_active;
use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
use crate::kernel::event::Event;
use crate::kernel::wait_queue::Interruptible;
use crate::ksync_kernel::{KSpinlock, TrackedSpinlock};
use crate::platform_rs::timer::InstantMono;

/// Lock class tag for [`MpUnplugEvent`]'s internal spinlock.
#[derive(Debug, Default, Copy, Clone)]
struct MpUnplugEventLockClass;

ksync::declare_interned_string!(MP_UNPLUG_EVENT_LOCK_STRING_REG, "MpUnplugEvent::lock");

// SAFETY: `rust_lock_classes` is the kernel linker section defined in `kernel.ld` for
// `ksync::LockClassRegistration` records, matching `LockClassRegistration`'s layout/alignment.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static MP_UNPLUG_EVENT_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        MP_UNPLUG_EVENT_LOCK_STRING_REG,
        <MpUnplugEventLockClass as LockClass>::FLAGS,
    );

impl LockClass for MpUnplugEventLockClass {
    const ID: *mut c_void = MP_UNPLUG_EVENT_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedSpinlock::LOCK_FLAGS;
}

/// An event paired with a spinlock that serializes signaling against waiter exit and teardown.
///
/// Signaling disables preemption and acquires the internal spinlock around the underlying
/// [`Event`] signal operation; [`Self::wait_deadline`] bounces through the same spinlock before
/// returning. This ensures the signaler has completely exited the event signal operation before a
/// woken waiter can return and destroy the `MpUnplugEvent`.
#[pin_data]
#[repr(C)]
pub struct MpUnplugEvent {
    #[pin]
    event: Event,
    #[pin]
    lock: KSpinlock<MpUnplugEventLockClass>,
}

impl MpUnplugEvent {
    /// Creates an in-place initializer for an autounsignal `MpUnplugEvent`.
    #[inline]
    fn init_autounsignal(initial: bool) -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            event <- Event::init_autounsignal(initial),
            lock <- KSpinlock::init(),
        })
    }

    /// Signals the `MpUnplugEvent` pointed to by `this`, releasing waiting threads.
    ///
    /// Takes a raw pointer so that no `&Self` reference remains live across the spinlock unlock
    /// store, allowing a woken waiter that bounces through `lock` in [`Self::wait_deadline`] to
    /// immediately destroy or deallocate `*this` as soon as the unlock store is published.
    ///
    /// # Panics
    ///
    /// Panics if a `ChainLockTransaction` is active on the calling CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `this` is non-null, properly aligned for `MpUnplugEvent`, and
    /// points to a live, initialized, pinned `MpUnplugEvent` (with no `&mut MpUnplugEvent`
    /// aliases) that remains live until the internal spinlock unlock store is published. In
    /// particular, a waiter woken by this signal from [`Self::wait_deadline`] may destroy `*this`
    /// immediately after [`Self::wait_deadline`] returns, provided no other path (such as an
    /// early timeout or interruption) destroys `*this` before the unlock store is published.
    pub unsafe fn signal_raw(this: *const Self) {
        debug_assert!(!this.is_null());
        assert_no_transaction_active();

        // Disable preemption, and hold the lock while we signal the event. This will ensure that
        // we have made it all of the way out of the event signal operation before a woken waiter
        // wakes up and destroys our `MpUnplugEvent` out from under us.
        //
        // We need to make sure that preemption is disabled as well. If we end up signaling a
        // thread, and it becomes scheduled on our CPU, we could end up attempting to context
        // switch during `Event::signal_worker` while holding a spinlock, which would produce a
        // panic.
        let _apd = AutoPreemptDisabler::new();
        // SAFETY:
        // - By caller precondition, `this` is non-null, aligned, and points to a live,
        //   initialized, pinned `MpUnplugEvent` with no `&mut` aliases, so
        //   `&raw const (*this).lock` points to a valid, initialized
        //   `KSpinlock<MpUnplugEventLockClass>`.
        // - `MpUnplugEvent::lock` is private to this module (with no exposed lock methods) and is
        //   only acquired within `signal_raw`, `unsignal`, and `wait_deadline` with interrupts
        //   disabled and no external callbacks, so the calling CPU cannot already hold
        //   `(*this).lock`.
        // - By caller precondition, `*this` stays live until the unlock store is published.
        //   `KMutexGuard::drop` releases through `LockdepTracked::release_raw` ->
        //   `IrqSavePolicy::release_raw` -> `SpinLock::release_raw`, which completes
        //   `lockdep_release` before publishing the unlock store and holds no reference to
        //   `*this` across or after the unlock store.
        // - `call_unlocked` is not called on `_guard`, and `_guard` is unused so no borrows are
        //   derived from its lifetime or `LockToken`.
        // - `_guard` is stack-pinned by `ksync::lock!`, never moved or adopted, and drops in
        //   stack-LIFO order before `_apd` (with `Event::signal_worker`'s `ChainLockTransaction`
        //   strictly nested inside `_guard`), preserving `IrqSavePolicy` LIFO ordering.
        let guard_init = unsafe {
            KMutexGuard::<MpUnplugEventLockClass, TrackedSpinlock>::from_raw(
                &raw const (*this).lock,
            )
        };
        ksync::lock!(let _guard = guard_init);
        // SAFETY:
        // - `_guard` holds `(*this).lock` until after `Event::signal_worker` returns, so the
        //   unlock store has not yet been published; by `signal_raw`'s caller precondition, `*this`
        //   (and thus `&raw const (*this).event`) remains live, properly aligned, initialized,
        //   pinned, and free of `&mut` aliases throughout `Event::signal_worker`.
        // - `assert_no_transaction_active()` above established that no `ChainLockTransaction` is
        //   active on the calling CPU; neither `AutoPreemptDisabler::new()` nor
        //   `KMutexGuard::from_raw` starts a `ChainLockTransaction`, and interrupts are now
        //   disabled by `_guard`, so no `ChainLockTransaction` is active on entry.
        unsafe { Event::signal_worker(&raw const (*this).event, Ok(()), None) };
    }

    /// Signals the event, waking threads waiting in [`Self::wait_deadline`].
    ///
    /// This method borrows `self` until it returns (and `MpUnplugEvent` contains
    /// non-interior-mutable lockdep metadata bytes), so `*self` must remain live and must not be
    /// destroyed, deallocated, or re-initialized in place until this call returns. Callers must
    /// use [`Self::signal_raw`] instead whenever a woken waiter may destroy or reuse the event
    /// upon returning from [`Self::wait_deadline`].
    ///
    /// # Panics
    ///
    /// Panics if a `ChainLockTransaction` is active on the calling CPU.
    #[inline]
    pub fn signal(&self) {
        // SAFETY: `&self` guarantees `self` is non-null, properly aligned, initialized, pinned
        // (`!Unpin`, constructible only via `PinInit`), free of `&mut MpUnplugEvent` aliases, and
        // live for the entire call (past the spinlock unlock store).
        unsafe { Self::signal_raw(core::ptr::from_ref(self)) };
    }

    /// Clears any pending signal on this event.
    ///
    /// Returns `Ok(())` on success.
    #[inline]
    pub fn unsignal(&self) -> Result<(), Status> {
        ksync::lock!(self.lock.lock());
        self.event.unsignal()
    }

    /// Blocks until the event is signaled or `deadline` expires.
    ///
    /// Bounces through the internal spinlock before returning so that any signaler that acquired
    /// `lock` before the bounce (in particular, the signaler that woke this waiter) has exited
    /// `Event::signal_worker` and published the spinlock unlock store. Consequently, a waiter
    /// returning `Ok(())` may safely destroy an event signaled via [`Self::signal_raw`].
    #[inline]
    pub fn wait_deadline(
        &self,
        deadline: InstantMono,
        interruptible: Interruptible,
    ) -> Result<(), Status> {
        let ret = self.event.wait_deadline(deadline, interruptible);

        // Bouncing through the lock on our way out ensures that our signaler has completely
        // exited the event's signal operation before we return from `wait_deadline`.
        ksync::lock!(self.lock.lock());
        ret
    }
}

/// An autounsignal [`MpUnplugEvent`], where signaling releases at most one waiting thread before
/// atomically resetting to unsignaled.
#[pin_data]
#[repr(transparent)]
pub struct AutounsignalMpUnplugEvent {
    #[pin]
    event: MpUnplugEvent,
}

impl AutounsignalMpUnplugEvent {
    /// Creates an in-place initializer for `AutounsignalMpUnplugEvent`.
    #[inline]
    pub fn init(initial: bool) -> impl PinInit<Self, Infallible> {
        pin_init!(Self { event <- MpUnplugEvent::init_autounsignal(initial) })
    }

    /// Creates an in-place initializer for an initially unsignaled `AutounsignalMpUnplugEvent`.
    #[inline]
    pub fn init_unsignaled() -> impl PinInit<Self, Infallible> {
        Self::init(false)
    }

    /// Creates an in-place initializer for an initially signaled `AutounsignalMpUnplugEvent`.
    #[inline]
    pub fn init_signaled() -> impl PinInit<Self, Infallible> {
        Self::init(true)
    }
}

impl Deref for AutounsignalMpUnplugEvent {
    type Target = MpUnplugEvent;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.event
    }
}

static_assert!(size_of::<AutounsignalMpUnplugEvent>() == size_of::<MpUnplugEvent>());
static_assert!(align_of::<AutounsignalMpUnplugEvent>() == align_of::<MpUnplugEvent>());
static_assert!(offset_of!(MpUnplugEvent, event) == 0);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MpUnplugEvent>();
    assert_send_sync::<AutounsignalMpUnplugEvent>();
};

/// [`MpUnplugEvent`] and [`AutounsignalMpUnplugEvent`] unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "mp_unplug_event")]
mod tests {
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, Ordering};
    use kalloc::prelude::*;

    use pin_init::stack_pin_init;
    use unittest::{assert_eq, assert_ok, expect_err, expect_ok, expect_true, unwrap_ok};
    use zx_status::Status;

    use super::{AutounsignalMpUnplugEvent, MpUnplugEvent};
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num, ints_disabled};
    use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
    use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
    use crate::kernel::thread::{self, DEFAULT_PRIORITY, ThreadPtr, preempt_is_enabled};
    use crate::kernel::types::cpu_mask_t;
    use crate::kernel::wait_queue::Interruptible;
    use crate::platform_rs::timer::InstantMono;

    /// Pins the current thread to its active CPU if other online CPUs exist, returning a guard
    /// that restores the original affinity on drop and the mask of other online CPUs.
    fn pin_current_thread_for_cross_cpu_test() -> (impl Drop, cpu_mask_t) {
        // SAFETY: Kernel unit tests run in normal thread context after threading initialization.
        let current_thread = unsafe { ThreadPtr::current() };
        // SAFETY: `current_thread` is the live currently running test thread, and no `Thread`
        // lock, scheduler queue lock, list lock, spinlock, or active `ChainLockTransaction` is
        // held.
        let orig_affinity = unsafe { current_thread.get_cpu_affinity() };
        let restore_affinity = zr::defer(move || {
            // SAFETY: `current_thread` is still the live currently running test thread, and no
            // locks or active `ChainLockTransaction` are held when the guard drops at test exit.
            unsafe {
                let _ = current_thread.set_cpu_affinity(orig_affinity);
            }
        });
        let local_cpu = curr_cpu_num();
        let other_cpus = get_online_mask() & !cpu_num_to_mask(local_cpu);
        if other_cpus != 0 {
            // SAFETY: `current_thread` is the live currently running test thread, and no locks or
            // active `ChainLockTransaction` are held.
            unsafe {
                let _ = current_thread.set_cpu_affinity(cpu_num_to_mask(local_cpu));
            }
        }
        (restore_affinity, other_cpus)
    }

    /// Verifies basic signal, auto-unsignal, unsignal, and timeout behavior.
    #[test]
    fn autounsignal_basic() {
        stack_pin_init!(let unsignaled = AutounsignalMpUnplugEvent::init_unsignaled());
        expect_err!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            Status::TIMED_OUT,
            "initially unsignaled event should time out"
        );

        unsignaled.signal();
        expect_ok!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            "signaled event should succeed"
        );
        expect_err!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            Status::TIMED_OUT,
            "autounsignal event should reset after one wait"
        );

        // Multiple signals before a wait still coalesce into a single auto-unsignal wakeup.
        unsignaled.signal();
        unsignaled.signal();
        expect_ok!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            "coalesced signal should succeed once"
        );
        expect_err!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            Status::TIMED_OUT,
            "coalesced signal should reset after one wait"
        );

        // Explicit `unsignal` clears a pending signal.
        unsignaled.signal();
        expect_ok!(unsignaled.unsignal(), "unsignal should succeed");
        expect_err!(
            unsignaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            Status::TIMED_OUT,
            "unsignaled event should time out"
        );

        // Initially signaled constructor sets the signal once and auto-resets on wait.
        stack_pin_init!(let signaled = AutounsignalMpUnplugEvent::init_signaled());
        expect_ok!(
            signaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            "initially signaled event should succeed once"
        );
        expect_err!(
            signaled.wait_deadline(InstantMono::ZERO, Interruptible::No),
            Status::TIMED_OUT,
            "initially signaled autounsignal event should reset after wait"
        );
    }

    /// Verifies immediate drop after wait_deadline with concurrent signal_raw.
    #[test]
    fn signal_raw_and_immediate_drop() {
        const ITERATIONS: usize = 64;

        extern "C" fn signaler_entry(arg: *mut c_void) -> i32 {
            let event_ptr = arg.cast_const().cast::<MpUnplugEvent>();
            // SAFETY: `event_ptr` was derived via `core::ptr::from_ref` from a heap-pinned
            // `AutounsignalMpUnplugEvent` (`#[repr(transparent)]` over `MpUnplugEvent`), so it is
            // non-null, properly aligned, initialized, and pinned with no `&mut` aliases. The
            // test thread keeps `*event_ptr` alive until `wait_deadline` returns `Ok(())` after
            // bouncing through `lock` (which synchronizes with the spinlock unlock store inside
            // `signal_raw`), or past `signaler.join` on error.
            unsafe { MpUnplugEvent::signal_raw(event_ptr) };
            0
        }

        // If more than one CPU is online, pin the test thread to its current CPU and place the
        // signaler on another CPU to exercise true concurrent execution of `signal_raw` and
        // post-`wait_deadline` teardown.
        let (_restore_affinity, other_cpus) = pin_current_thread_for_cross_cpu_test();

        for _ in 0..ITERATIONS {
            let event = unwrap_ok!(
                kalloc::Box::try_pin_init(AutounsignalMpUnplugEvent::init_unsignaled()),
                "failed to allocate AutounsignalMpUnplugEvent"
            );
            let event_ptr = core::ptr::from_ref::<MpUnplugEvent>(&*event).cast_mut().cast();

            // SAFETY: Kernel unit tests run in blockable thread context with no locks or active
            // `ChainLockTransaction` held; the thread name is a valid NUL-terminated C string;
            // `signaler_entry` only calls `MpUnplugEvent::signal_raw` on `event_ptr`; and
            // `signaler` is joined below before the test exits.
            let signaler = unwrap_ok!(
                unsafe {
                    thread::create_with_priority(
                        c"mp_unplug_event_signaler".as_ptr(),
                        signaler_entry,
                        event_ptr,
                        DEFAULT_PRIORITY,
                    )
                },
                "failed to create signaler thread"
            );
            if other_cpus != 0 {
                // SAFETY: `signaler` is a freshly created, unresumed, unjoined thread, and no
                // locks or active `ChainLockTransaction` are held.
                unsafe {
                    let _ = signaler.set_cpu_affinity(other_cpus);
                }
            }
            // SAFETY: `signaler` is a freshly created, unresumed, unjoined thread, and no locks
            // or active `ChainLockTransaction` are held.
            unsafe { signaler.resume() };

            let wait_res = event.wait_deadline(InstantMono::INFINITE, Interruptible::No);
            if wait_res.is_ok() {
                // Immediately destroy and free `event` before joining `signaler`.
                drop(event);
            }
            // SAFETY: `signaler` is a non-idle, non-detached, non-self thread that was resumed
            // above and is joined exactly once here in blockable context with no locks, active
            // `ChainLockTransaction`, or `&Thread` borrows held.
            let join_res = unsafe { signaler.join(InstantMono::INFINITE) };
            assert_ok!(wait_res, "wait_deadline should succeed");
            assert_eq!(0, unwrap_ok!(join_res, "joining signaler should succeed"));
        }
    }

    /// Verifies signal_raw with interrupts and preemption already disabled.
    #[test]
    fn signal_raw_with_irqs_and_preempt_disabled() {
        struct SignalerArgs {
            event: *const MpUnplugEvent,
            state_preserved: AtomicBool,
        }

        extern "C" fn signaler_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` was derived via `core::ptr::from_ref(&args)`, so it is non-null,
            // properly aligned, and points to an initialized `SignalerArgs` on the test thread's
            // stack that remains live without `&mut` aliases until this thread is joined.
            let args = unsafe { &*arg.cast_const().cast::<SignalerArgs>() };
            let _preempt_guard = AutoPreemptDisabler::new();
            let _irq_guard = InterruptDisableGuard::new();

            // SAFETY: `args.event` was derived via `core::ptr::from_ref` from a heap-pinned
            // `AutounsignalMpUnplugEvent` (`#[repr(transparent)]` over `MpUnplugEvent`), so it is
            // non-null, properly aligned, initialized, and pinned with no `&mut` aliases, and the
            // test thread keeps it live until `wait_deadline` returns `Ok(())` after bouncing
            // through `lock` (or past `signaler.join` on error).
            unsafe { MpUnplugEvent::signal_raw(args.event) };

            let preserved = ints_disabled() && !preempt_is_enabled();
            // Relaxed: `signaler.join(...)` establishes cross-thread happens-before
            // synchronization before the test thread reads `state_preserved`.
            args.state_preserved.store(preserved, Ordering::Relaxed);
            0
        }

        let (_restore_affinity, other_cpus) = pin_current_thread_for_cross_cpu_test();

        let event = unwrap_ok!(
            kalloc::Box::try_pin_init(AutounsignalMpUnplugEvent::init_unsignaled()),
            "failed to allocate AutounsignalMpUnplugEvent"
        );
        let args = SignalerArgs {
            event: core::ptr::from_ref::<MpUnplugEvent>(&*event),
            state_preserved: AtomicBool::new(false),
        };

        // SAFETY: Kernel unit tests run in blockable thread context with no locks or active
        // `ChainLockTransaction` held; the thread name is a valid NUL-terminated C string;
        // `args` remains live on this stack without `&mut` aliases until `signaler` is joined
        // below; and `args.event` remains live until `wait_deadline` returns `Ok(())` (or past
        // `signaler.join` on error).
        let signaler = unwrap_ok!(
            unsafe {
                thread::create_with_priority(
                    c"mp_unplug_event_irq_signaler".as_ptr(),
                    signaler_entry,
                    core::ptr::from_ref(&args).cast_mut().cast(),
                    DEFAULT_PRIORITY,
                )
            },
            "failed to create irq signaler thread"
        );
        if other_cpus != 0 {
            // SAFETY: `signaler` is a freshly created, unresumed, unjoined thread, and no locks
            // or active `ChainLockTransaction` are held.
            unsafe {
                let _ = signaler.set_cpu_affinity(other_cpus);
            }
        }
        // SAFETY: `signaler` is a freshly created, unresumed, unjoined thread, and no locks or
        // active `ChainLockTransaction` are held.
        unsafe { signaler.resume() };

        let wait_res = event.wait_deadline(InstantMono::INFINITE, Interruptible::No);
        if wait_res.is_ok() {
            drop(event);
        }
        // SAFETY: `signaler` is a non-idle, non-detached, non-self thread that was resumed above
        // and is joined exactly once here in blockable context with no locks, active
        // `ChainLockTransaction`, or `&Thread` borrows held.
        let join_res = unsafe { signaler.join(InstantMono::INFINITE) };
        assert_ok!(wait_res, "wait_deadline should succeed");
        assert_eq!(0, unwrap_ok!(join_res, "joining irq signaler should succeed"));
        expect_true!(
            // Relaxed: `signaler.join(...)` above establishes happens-before with the signaler's
            // store.
            args.state_preserved.load(Ordering::Relaxed),
            "interrupts and preemption should remain disabled after signal_raw"
        );
    }
}
