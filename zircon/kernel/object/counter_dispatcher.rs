// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use fbl::Canary;
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_COUNTER_NON_POSITIVE, ZX_COUNTER_POSITIVE, ZX_DEFAULT_COUNTER_RIGHTS, zx_rights_t,
};

use super::KernelHandle;
use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};

define_kcounter!(DISPATCHER_COUNTER_CREATE_COUNT, "dispatcher.counter.create", Sum);
define_kcounter!(DISPATCHER_COUNTER_DESTROY_COUNT, "dispatcher.counter.destroy", Sum);

#[guarded]
#[pin_data(PinnedDrop)]
pub struct CounterDispatcherState {
    canary: Canary<{ fbl::magic(b"CNTR") }>,

    #[guarded_by(lock)]
    value: i64,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl CounterDispatcherState {
    #[inline]
    fn init() -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_COUNTER_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            value: 0.into(),
            lock <- KMutex::init(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for CounterDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_COUNTER_DESTROY_COUNT.add(1);
    }
}

pub type CounterDispatcher = TypedDispatcher<CounterDispatcherState>;

// SAFETY: `CounterDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_COUNTER` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently
// returns `&self.lock`, the single mutex exclusively guarding signal/observer state, without
// acquiring locks or blocking.
unsafe impl DispatcherState for CounterDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Counter;
    const IS_WAITABLE: bool = (ZX_DEFAULT_COUNTER_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = CounterDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn extra_user_signals(&self) -> zx_types::zx_signals_t {
        zx_types::ZX_COUNTER_SIGNALED
    }
}

impl CounterDispatcher {
    /// Returns the counter's value.
    pub fn value(&self) -> i64 {
        ksync::lock!(let guard = self.state().lock_lock());
        let fields = guard.fields();
        *fields.value
    }

    /// Sets the counter's value, asserting/deasserting signals as appropriate.
    pub fn set_value(&self, new_val: i64) {
        ksync::lock!(let mut guard = self.state().lock_lock());
        let fields = guard.as_mut().fields_mut();
        let old_val = *fields.value;
        *fields.value = new_val;
        self.update_signals_locked(guard.token(), old_val, new_val);
    }

    /// Adds `amount` to this counter.
    pub fn add(&self, amount: i64) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.state().lock_lock());
        let fields = guard.as_mut().fields_mut();
        let old_val = *fields.value;
        let new_val = match old_val.checked_add(amount) {
            Some(val) => val,
            None => return Err(Status::OUT_OF_RANGE),
        };
        *fields.value = new_val;
        self.update_signals_locked(guard.token(), old_val, new_val);
        Ok(())
    }

    fn update_signals_locked(
        &self,
        token: &ksync::LockToken<'_, CounterDispatcherStateLockClass>,
        old_val: i64,
        new_val: i64,
    ) {
        if old_val <= 0 && new_val > 0 {
            // SAFETY: `token` was obtained by locking `self.state().lock`.
            unsafe {
                self.update_state_locked(token, ZX_COUNTER_NON_POSITIVE, ZX_COUNTER_POSITIVE);
            }
        } else if old_val > 0 && new_val <= 0 {
            // SAFETY: `token` was obtained by locking `self.state().lock`.
            unsafe {
                self.update_state_locked(token, ZX_COUNTER_POSITIVE, ZX_COUNTER_NON_POSITIVE);
            }
        }
    }

    /// Creates a new `CounterDispatcher` and returns its kernel handle and rights.
    pub fn create() -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let disp =
            Self::alloc_with_state(ZX_COUNTER_NON_POSITIVE, |_, _| CounterDispatcherState::init())?;
        Ok((KernelHandle::new(disp), ZX_DEFAULT_COUNTER_RIGHTS))
    }
}
