// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use core::ptr::NonNull;
use fbl::{Canary, HasRefCount};
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_CLOCK_MONOTONIC, ZX_DEFAULT_TIMER_RIGHTS, ZX_TIMER_SIGNALED, zx_clock_t, zx_duration_t,
    zx_rights_t, zx_time_t,
};

use crate::kernel::deadline::{Deadline, SlackMode, TimerSlack};
use crate::kernel::dpc::{Dpc, DpcRunner, QueueType};
use crate::kernel::timer::Timer;
use crate::platform_rs::timer::{
    DurationUnknown, InstantUnknown, current_boot_time, current_mono_time,
};

use super::KernelHandle;
use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};

/// Timer IRQ callback that enqueues the timer's low-latency DPC.
///
/// # Safety
///
/// `arg` must point to the `Dpc` embedded inside a pinned, live `TimerDispatcherState` whose
/// enclosing `TimerDispatcher` holds an active reference count covering the callback and
/// subsequent DPC execution.
unsafe extern "C" fn timer_irq_callback(
    _timer: *mut Timer,
    _now: zx_time_t,
    arg: *mut core::ffi::c_void,
) {
    // We are in IRQ context and cannot touch the timer state_tracker, so we
    // schedule a DPC to do so. TODO(cpu): figure out ways to reduce the lag.
    // SAFETY: `arg` points to the pinned `Dpc` inside `TimerDispatcherState`, kept alive by
    // the reference count acquired in `TimerDispatcher::set()`.
    let dpc = unsafe { &*arg.cast::<Dpc>() };
    // SAFETY: `dpc` remains pinned and alive until `dpc_callback` releases the reference
    // count, and the timer only fires once per arm/restart cycle.
    let _ = unsafe { DpcRunner::enqueue(dpc, QueueType::LowLatency) };
}

fn dpc_callback(dpc: &Dpc) {
    let disp_ptr = dpc.arg::<TimerDispatcher>().expect("TimerDispatcher DPC missing arg");
    // SAFETY: `TimerDispatcher::set()` acquired a reference count via `fbl::RefPtr::add_ref`
    // before arming the timer, and `dpc` was initialized with the enclosing `TimerDispatcher`
    // pointer.
    let disp = unsafe { fbl::RefPtr::from_raw(disp_ptr.as_ptr()) };
    match disp.on_timer_fired() {
        OnTimerFiredAction::ReleaseRef => {}
        OnTimerFiredAction::RetainRef => core::mem::forget(disp),
    }
}

define_kcounter!(DISPATCHER_TIMER_CREATE_COUNT, "dispatcher.timer.create", Sum);
define_kcounter!(DISPATCHER_TIMER_DESTROY_COUNT, "dispatcher.timer.destroy", Sum);

#[guarded]
#[pin_data(PinnedDrop)]
pub struct TimerDispatcherState {
    canary: Canary<{ fbl::magic(b"TIMR") }>,
    options: u32,
    clock_id: zx_clock_t,

    #[pin]
    dpc: Dpc,

    #[guarded_by(lock)]
    deadline: zx_time_t,

    #[guarded_by(lock)]
    slack_amount: zx_duration_t,

    #[guarded_by(lock)]
    cancel_pending: bool,

    #[pin]
    #[guarded_by(lock)]
    timer: Timer,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

// SAFETY:
// - `canary`, `options`, and `clock_id` are immutable after initialization and `Send + Sync`.
// - `lock` is `Send + Sync` and synchronizes `deadline`, `slack_amount`, `cancel_pending`, and
//   `timer`.
// - `dpc` holds the enclosing pinned `TimerDispatcher` pointer, is synchronized by `DpcRunner`, and
//   is only enqueued from `timer_irq_callback` while a reference count keeps `TimerDispatcher`
//   alive.
// - `PinnedDrop::drop` runs only at refcount 0 on a deferred-deletion thread after any timer
//   callback and DPC have completed, reading `deadline`/`slack_amount` and updating atomic
//   kcounters.
unsafe impl Send for TimerDispatcherState {}
// SAFETY: See `Send` above; immutable fields (`canary`, `options`, `clock_id`) and `lock` are
// `Sync`, while concurrent mutable accesses synchronize via `lock` and `DpcRunner`.
unsafe impl Sync for TimerDispatcherState {}

impl TimerDispatcherState {
    #[inline]
    fn init(
        dispatcher: *const TimerDispatcher,
        options: u32,
        clock_id: zx_clock_t,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_TIMER_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            options,
            clock_id,
            dpc: Dpc::new(dpc_callback, NonNull::new(dispatcher.cast_mut())),
            deadline: 0.into(),
            slack_amount: 0.into(),
            cancel_pending: false.into(),
            timer <- ksync::kcell_init(Timer::init(*clock_id)),
            lock <- KMutex::init(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for TimerDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        let this = self.project();
        debug_assert_eq!(*this.deadline.get_inner_mut(), 0);
        debug_assert_eq!(*this.slack_amount.get_inner_mut(), 0);
        DISPATCHER_TIMER_DESTROY_COUNT.add(1);
    }
}

pub type TimerDispatcher = TypedDispatcher<TimerDispatcherState>;

// SAFETY: `TimerDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_TIMER` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently
// returns `&self.lock`, the single mutex exclusively guarding signal/observer state, without
// acquiring locks or blocking.
unsafe impl DispatcherState for TimerDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Timer;
    const IS_WAITABLE: bool = (ZX_DEFAULT_TIMER_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = TimerDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn on_zero_handles(disp: &TimerDispatcher) {
        TimerDispatcher::on_zero_handles(disp);
    }
}

#[must_use = "The return value indicates whether the reference should be released or retained"]
#[derive(Debug, PartialEq, Eq)]
enum OnTimerFiredAction {
    /// Release the reference count (the timer callback is done).
    ReleaseRef,
    /// Retain the reference count (the timer was restarted and reused the reference).
    RetainRef,
}

impl TimerDispatcher {
    /// Creates a new `TimerDispatcher` and returns its kernel handle and rights.
    pub fn create(
        options: u32,
        clock_id: zx_clock_t,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        if options > zx_types::ZX_TIMER_SLACK_LATE {
            return Err(Status::INVALID_ARGS);
        }
        match options {
            zx_types::ZX_TIMER_SLACK_CENTER
            | zx_types::ZX_TIMER_SLACK_EARLY
            | zx_types::ZX_TIMER_SLACK_LATE => {}
            _ => return Err(Status::INVALID_ARGS),
        }

        let disp = Self::alloc_with_state(0, |this, _| {
            TimerDispatcherState::init(this, options, clock_id)
        })?;
        Ok((KernelHandle::new(disp), ZX_DEFAULT_TIMER_RIGHTS))
    }

    // Not inlined: acquiring the timer lock would otherwise inline into
    // `Dispatcher::on_zero_handles_dynamic` on every last-handle close.
    #[inline(never)]
    pub fn on_zero_handles(&self) {
        // The timers can be kept alive indefinitely by the callbacks, so
        // we need to cancel when there are no more user-mode clients.
        ksync::lock!(let mut guard = self.state().lock_lock());

        if !self.cancel_timer_locked(guard.as_mut()) {
            let fields = guard.as_mut().fields_mut();
            fields.timer.cancel();
        }
    }

    pub fn set(&self, deadline: zx_time_t, slack_amount: zx_duration_t) -> Result<(), Status> {
        self.state().canary.assert();

        ksync::lock!(let mut guard = self.state().lock_lock());

        let did_cancel = self.cancel_timer_locked(guard.as_mut());

        // If the timer is already due, then we can set the signal immediately without
        // starting the timer.
        if deadline == 0 || deadline <= self.current_time() {
            // SAFETY: `guard` holds `self.state().lock`.
            unsafe {
                self.update_state_locked(guard.token(), 0, ZX_TIMER_SIGNALED);
            }
            return Ok(());
        }

        let fields = guard.as_mut().fields_mut();
        *fields.deadline = deadline;
        *fields.slack_amount = slack_amount;

        // If we're imminently awaiting a timer callback due to a prior cancellation request,
        // let the callback take care of restarting the timer too so everything happens in the
        // right sequence.
        if *fields.cancel_pending {
            return Ok(());
        }

        // We need to ref-up because the timer and the dpc don't understand
        // refcounted objects. The reference is released either when the RefPtr
        // in dpc_callback drops or in the complicated
        // cancellation path above.
        fbl::RefPtr::add_ref(self);

        self.set_timer_locked(guard.as_mut(), !did_cancel);

        Ok(())
    }

    pub fn cancel(&self) -> Result<(), Status> {
        self.state().canary.assert();
        ksync::lock!(let mut guard = self.state().lock_lock());
        self.cancel_timer_locked(guard.as_mut());
        Ok(())
    }

    /// Timer callback.
    fn on_timer_fired(&self) -> OnTimerFiredAction {
        self.state().canary.assert();

        ksync::lock!(let mut guard = self.state().lock_lock());
        let cancel_pending = *guard.as_mut().fields_mut().cancel_pending;

        if cancel_pending {
            // We previously attempted to cancel the timer but the dpc had already
            // been queued. Suppress handling of this callback but take care to
            // restart the timer if its deadline was set in the meantime.
            let fields = guard.as_mut().fields_mut();
            *fields.cancel_pending = false;
            if *fields.deadline != 0 {
                self.set_timer_locked(guard.as_mut(), true);
                OnTimerFiredAction::RetainRef
            } else {
                OnTimerFiredAction::ReleaseRef
            }
        } else {
            // The timer is firing.
            // SAFETY: `guard` holds `self.state().lock`.
            unsafe {
                self.update_state_locked(guard.token(), 0, ZX_TIMER_SIGNALED);
            }
            let fields = guard.as_mut().fields_mut();
            *fields.deadline = 0;
            *fields.slack_amount = 0;
            OnTimerFiredAction::ReleaseRef
        }
    }

    pub fn get_info(&self) -> zx_types::zx_info_timer_t {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        let fields = guard.fields();
        zx_types::zx_info_timer_t {
            options: self.state().options,
            clock_id: self.state().clock_id,
            deadline: *fields.deadline,
            slack: *fields.slack_amount,
        }
    }

    fn current_time(&self) -> zx_time_t {
        if self.state().clock_id == ZX_CLOCK_MONOTONIC {
            current_mono_time().0
        } else {
            current_boot_time().0
        }
    }

    fn set_timer_locked(
        &self,
        mut guard: core::pin::Pin<&mut TimerDispatcherStateLockGuard<'_>>,
        cancel_first: bool,
    ) {
        let mut fields = guard.as_mut().fields_mut();

        if cancel_first {
            fields.timer.as_mut().cancel();
        }

        let slack_mode = match self.state().options {
            zx_types::ZX_TIMER_SLACK_CENTER => SlackMode::Center,
            zx_types::ZX_TIMER_SLACK_EARLY => SlackMode::Early,
            zx_types::ZX_TIMER_SLACK_LATE => SlackMode::Late,
            other => panic!("Unknown options: {other:#x}"),
        };

        let slack = TimerSlack::new(DurationUnknown(*fields.slack_amount), slack_mode);
        let slack_deadline = Deadline::new(InstantUnknown(*fields.deadline), slack);

        let dpc_ptr = core::ptr::from_ref(&self.state().dpc).cast_mut().cast();

        // SAFETY: `timer_irq_callback` is a valid callback that queues the DPC using `dpc_ptr`.
        // The `TimerDispatcher` (`self`) is guaranteed to remain alive for the duration of the
        // timer callback and DPC execution because we manually incremented its reference count in
        // `set()` using `fbl::RefPtr::add_ref(self)`. That reference is released either when the
        // callback completes or in `cancel_timer_locked()`.
        unsafe {
            fields.timer.as_ref().set_deadline(&slack_deadline, timer_irq_callback, dpc_ptr);
        }
    }

    fn cancel_timer_locked(
        &self,
        mut guard: core::pin::Pin<&mut TimerDispatcherStateLockGuard<'_>>,
    ) -> bool {
        // Always clear the signal bit.
        // SAFETY: `guard` holds `self.state().lock`.
        unsafe {
            self.update_state_locked(guard.token(), ZX_TIMER_SIGNALED, 0);
        }

        let fields = guard.as_mut().fields_mut();

        // If the timer isn't pending then we're done.
        if *fields.deadline == 0 {
            return false; // didn't call timer_cancel
        }
        *fields.deadline = 0;
        *fields.slack_amount = 0;

        // If we're already waiting for the timer to be canceled, then we don't need
        // to cancel it again.
        if *fields.cancel_pending {
            return false; // didn't call timer_cancel
        }

        // The timer is active and needs to be canceled.
        // Refcount is at least 2 because there is a pending timer that we need to cancel.
        let timer_canceled = fields.timer.cancel();
        if timer_canceled {
            // Managed to cancel before on_timer_fired() ran. So we need to decrement the
            // ref count here. The caller must be holding a reference as well, so
            // the refcount must be at least 2 before dropping.
            debug_assert!(self.ref_count().ref_count_debug() >= 2);
            let _ = unsafe { fbl::RefPtr::from_raw(self as *const _) };
        } else {
            // The DPC thread is about to run the callback! Yet we are holding the lock.
            // We'll let the timer callback take care of cleanup.
            *fields.cancel_pending = true;
        }
        true // did call timer_cancel
    }
}
