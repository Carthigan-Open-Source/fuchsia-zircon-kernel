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
use zx_types::{ZX_DEFAULT_SUSPEND_TOKEN_RIGHTS, zx_rights_t};

use super::KernelHandle;
use super::dispatcher::{Dispatcher, DispatcherKind, DispatcherState, TypedDispatcher};
use super::process_dispatcher::ProcessDispatcher;
use super::thread_dispatcher::ThreadDispatcher;

define_kcounter!(DISPATCHER_SUSPEND_TOKEN_CREATE_COUNT, "dispatcher.suspend_token.create", Sum);
define_kcounter!(DISPATCHER_SUSPEND_TOKEN_DESTROY_COUNT, "dispatcher.suspend_token.destroy", Sum);

/// Suspends a process or thread.
///
/// # Errors
///
/// - `ZX_ERR_NOT_SUPPORTED` if `task` is trying to suspend itself or its current process.
/// - `ZX_ERR_WRONG_TYPE` if `task` is not a thread or process dispatcher.
/// - `ZX_ERR_BAD_STATE` if `task` is dying or dead.
fn suspend_task(task: &Dispatcher) -> Result<(), Status> {
    if let Some(thread) = task.downcast::<ThreadDispatcher>() {
        if thread.is_current() {
            return Err(Status::NOT_SUPPORTED);
        }
        return thread.suspend();
    }

    if let Some(process) = task.downcast::<ProcessDispatcher>() {
        if process.is_current() {
            return Err(Status::NOT_SUPPORTED);
        }
        return process.suspend();
    }

    Err(Status::WRONG_TYPE)
}

/// Resumes a process or thread.
///
/// # Panics
///
/// Panics if `task` is neither a `ThreadDispatcher` nor a `ProcessDispatcher`.
fn resume_task(task: &Dispatcher) {
    if let Some(thread) = task.downcast::<ThreadDispatcher>() {
        thread.resume();
        return;
    }

    if let Some(process) = task.downcast::<ProcessDispatcher>() {
        process.resume();
        return;
    }

    unreachable!();
}

/// Internal state storage for `SuspendTokenDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct SuspendTokenDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"SUTD") }>,

    /// The suspended task (thread or process).
    #[guarded_by(lock)]
    task: Option<fbl::RefPtr<Dispatcher>>,

    /// Mutex guarding state operations.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl SuspendTokenDispatcherState {
    /// Initializes the `SuspendTokenDispatcherState`.
    #[inline]
    fn init() -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_SUSPEND_TOKEN_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            task: None.into(),
            lock <- KMutex::init(),
        })
    }

    /// Stores the suspended task into state.
    pub fn set_task(&self, task: fbl::RefPtr<Dispatcher>) {
        ksync::lock!(let mut guard = self.lock_lock());
        *guard.as_mut().task_mut() = Some(task);
    }

    /// Takes and returns the task stored in state.
    pub fn take_task(&self) -> Option<fbl::RefPtr<Dispatcher>> {
        ksync::lock!(let mut guard = self.lock_lock());
        guard.as_mut().task_mut().take()
    }
}

#[pinned_drop]
impl PinnedDrop for SuspendTokenDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_SUSPEND_TOKEN_DESTROY_COUNT.add(1);
    }
}

/// A SuspendTokenDispatcher suspends a process or thread when created and resumes it when
/// destroyed.
pub type SuspendTokenDispatcher = TypedDispatcher<SuspendTokenDispatcherState>;

// SAFETY: `SuspendTokenDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_SUSPEND_TOKEN` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)`
// consistently returns `&self.lock`, the single mutex exclusively guarding signal/observer state,
// without acquiring locks or blocking.
unsafe impl DispatcherState for SuspendTokenDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::SuspendToken;
    const IS_WAITABLE: bool = (ZX_DEFAULT_SUSPEND_TOKEN_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = SuspendTokenDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn on_zero_handles(disp: &SuspendTokenDispatcher) {
        SuspendTokenDispatcher::on_zero_handles(disp);
    }
}

impl SuspendTokenDispatcher {
    /// Returns the default rights for a SuspendTokenDispatcher handle.
    pub fn default_rights() -> zx_rights_t {
        ZX_DEFAULT_SUSPEND_TOKEN_RIGHTS
    }

    /// Creates a new `SuspendTokenDispatcher` suspending `task`.
    ///
    /// # Errors
    ///
    /// - `ZX_ERR_NO_MEMORY` if allocation of the dispatcher failed.
    /// - `ZX_ERR_WRONG_TYPE` if `task` is not a thread or process dispatcher.
    /// - `ZX_ERR_BAD_STATE` if `task` is dying or dead.
    /// - `ZX_ERR_NOT_SUPPORTED` if `task` is attempting to suspend itself.
    pub fn create(
        task: fbl::RefPtr<Dispatcher>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let rights = Self::default_rights();
        let handle = KernelHandle::new(Self::alloc_with_state(0, |_, _| {
            SuspendTokenDispatcherState::init()
        })?);

        // Suspend the task after creating the dispatcher handle. If suspension fails,
        // `handle` is dropped without setting `task`, so `on_zero_handles()` does nothing.
        suspend_task(&task)?;

        handle.dispatcher().state().set_task(task);

        Ok((handle, rights))
    }

    /// Callback invoked when all handles to this dispatcher are closed.
    // Not inlined so `Dispatcher::on_zero_handles_dynamic` keeps all arms as pure tail calls
    // without setting up a stack frame or spilling callee-saved registers on every handle close.
    #[inline(never)]
    pub fn on_zero_handles(&self) {
        if let Some(task) = self.state().take_task() {
            resume_task(&task);
        }
    }
}
