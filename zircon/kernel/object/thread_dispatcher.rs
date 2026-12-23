// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::channel_dispatcher::MessageWaiter;
use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};
use super::exception_dispatcher::{ExceptionDispatcher, ExceptionResponse};
use super::exceptionate::Exceptionate;
use super::handle::KernelHandle;
use super::process_dispatcher::ProcessDispatcher;
use super::thread_state::{Exception, Lifecycle, ThreadState, lifecycle_to_string};
#[cfg(target_arch = "aarch64")]
use crate::arch_rs::debugger::{arch_arm64_sve_supported, arch_get_arm64_sve, arch_set_arm64_sve};
use crate::arch_rs::debugger::{
    arch_get_debug_regs, arch_get_fp_regs, arch_get_general_regs, arch_get_single_step,
    arch_get_vector_regs, arch_set_debug_regs, arch_set_fp_regs, arch_set_general_regs,
    arch_set_single_step, arch_set_vector_regs,
};
use crate::arch_rs::{
    ArchExceptionContext, GeneralRegsSource, Iframe, UserEntryState, arch_enter_uspace,
    arch_prepare_uspace, disable_ints, ints_disabled,
};
use crate::counters::define_kcounter;
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope};
use crate::kernel::mutex::{CriticalMutexPolicy, Mutex};
use crate::kernel::relaxed_atomic::RelaxedAtomicUsize;
use crate::kernel::scheduler_state::{
    DEFAULT_PRIORITY, SchedulerStateBaseProfile, ThreadStateKind,
};
use crate::kernel::spinlock::SpinLock;
use crate::kernel::task_runtime_stats::{TaskRuntimeStats, ThreadRuntimeStats};
use crate::kernel::thread::{Thread, ThreadPtr, process_pending_signals, with_exception_context};
use crate::ksync_kernel::{TrackedCriticalMutex, TrackedSpinlock};
use crate::user_copy::{UserInPtr, UserOutPtr};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use debug::{ltrace_entry, ltrace_entry_obj, ltrace_exit_obj, ltracef};
use fbl::{Canary, DoublyLinkedListContainable, DoublyLinkedListNode, RefPtr};
use kprint::kprintln;
use ksync::{KMutex, LockPolicy, LockToken, guarded};
use object_constants_rs as object_constants;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_THREAD_STARTING, ZX_EXCP_USER, ZX_OBJ_TYPE_THREAD,
    ZX_THREAD_RUNNING, ZX_THREAD_SUSPENDED, ZX_THREAD_TERMINATED, zx_duration_mono_ticks_t,
    zx_exception_context_t, zx_exception_report_t, zx_excp_type_t, zx_info_thread_stats_t,
    zx_info_thread_t, zx_rights_t,
};

use crate::kernel::types::cpu_mask_t;

const LOCAL_TRACE: u32 = 0;

define_kcounter!(DISPATCHER_THREAD_CREATE_COUNT, "dispatcher.thread.create", Sum);
define_kcounter!(DISPATCHER_THREAD_DESTROY_COUNT, "dispatcher.thread.destroy", Sum);

/// Result of attempting to deliver an exception to a single [`Exceptionate`].
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExceptionDelivery {
    /// No valid exception channel was attached (including absent or peer-closed channels).
    NoHandler,
    /// Sending the exception to a bound channel failed before delivery (never carries
    /// `Status::NEXT`).
    DeliveryFailed(Status),
    /// The exception was delivered to a handler, which produced the given response.
    Delivered(ExceptionResponse),
}

impl ExceptionDelivery {
    /// Returns `true` if the exception was delivered to a handler.
    pub(super) const fn was_delivered(self) -> bool {
        matches!(self, Self::Delivered(_))
    }
}

/// Internal state storage for `ThreadDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct ThreadDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"THRD") }>,

    /// Thread lifecycle and exception state machine.
    #[guarded_by(lock)]
    state: ThreadState,

    /// A ref pointer back to the parent process.
    pub(super) process: RefPtr<ProcessDispatcher>,

    /// The runtime stats for this thread.
    runtime_stats: ThreadRuntimeStats,
    /// This is only valid while `lifecycle_locked()` is `Running`.
    ///
    /// This field is an atomic because it may be accessed concurrently by multiple
    /// threads. It may be read by any thread, but may only be updated by the
    /// "this" thread.
    ///
    /// In general, loads of this field should be performed with acquire semantics
    /// and stores with release semantics because this field is used to synchronize
    /// threads (think: wait for a thread to become blocked, then inspect some
    /// state the thread has written).
    ///
    /// Because this is simply an atomic, readers must be OK with observing stale
    /// values. That is, by the time a reader can take action on the value, the
    /// value may no longer be accurate.
    blocked_reason: core::sync::atomic::AtomicU32,

    /// Support for sending an exception to an exception handler and then waiting for a response.
    /// Exceptionates have internal locking so we don't need to guard it here.
    #[pin]
    pub(crate) exceptionate: Exceptionate,

    /// Non-null if the thread is currently processing a channel exception.
    #[guarded_by(lock)]
    pub(crate) exception: Option<RefPtr<ExceptionDispatcher>>,

    /// Holds the type of the exceptionate currently processing the exception,
    /// which may be our `exceptionate` or one of our parents'.
    #[guarded_by(lock)]
    exceptionate_type: u32,

    /// Tracks the number of times `suspend()` has been called. `resume()` will resume this
    /// thread only when this reference count reaches 0.
    #[guarded_by(lock)]
    suspend_count: i32,

    /// Synthetic exception code and data stashed by [`ThreadDispatcher::raise_user_exception`] for
    /// delivery on syscall exit when `THREAD_SIGNAL_USER_EXCEPTION` is processed.
    #[guarded_by(lock)]
    user_exception_synth_code: u32,
    #[guarded_by(lock)]
    user_exception_synth_data: u32,

    /// Per-thread structure used while waiting in a `ChannelDispatcher::call`.
    /// Needed to support the requirements of being able to interrupt a call
    /// in order to suspend a thread.
    #[pin]
    pub(super) channel_waiter: MessageWaiter,

    /// A lower level lock which is needed to satisfy some odd synchronization
    /// requirements when blocking a thread in a futex and declaring a new owner in
    /// the process.
    ///
    /// Writing `core_thread` after publication requires holding both `lock` and
    /// `core_thread_lock`; reading `core_thread` requires holding either `lock` or
    /// `core_thread_lock`.
    #[mutex]
    core_thread_lock: KMutex<TrackedSpinlock>,

    /// Underlying kernel `Thread` backing this dispatcher, cleared to null when the thread
    /// transitions to `Lifecycle::Dead`.
    ///
    /// Safety invariant: Written once during `ThreadDispatcher::create` before publication, and
    /// cleared once in `reset_core_thread_locked` while holding both `lock` and
    /// `core_thread_lock`. Readers hold either `lock` or `core_thread_lock` (or have exclusive
    /// access in `Drop`).
    core_thread: UnsafeCell<*mut Thread>,

    /// Register values userspace will start executing with. Written once in `make_runnable` under
    /// `lock` while in `Lifecycle::Initialized` before the kernel thread runs, and read once in
    /// `thread_start_routine`.
    user_entry: UnsafeCell<UserEntryState>,

    /// Whether this is the initial thread in its process. Written once in `make_runnable` under
    /// `lock` before the kernel thread runs, and read once in `thread_start_routine`.
    is_initial_thread: UnsafeCell<bool>,

    /// ID of the futex this thread is currently waiting on (`0` if none). Synchronized by
    /// `FutexContext`'s locking protocol; relaxed atomics avoid data races across concurrent
    /// inspections.
    pub(super) blocking_futex_id: RelaxedAtomicUsize,

    #[mutex]
    pub(super) lock: KMutex<TrackedCriticalMutex>,

    /// Node for membership in the owning process' thread list
    /// (`ProcessDispatcherState::thread_list`). It is guarded by the process' dispatcher lock,
    /// not by `lock`, so it carries no `#[guarded_by]` here.
    #[pin]
    dll_node: DoublyLinkedListNode<ThreadDispatcher>,
}

// SAFETY:
// - `canary`, `process`, `runtime_stats`, `blocked_reason`, `exceptionate`, `channel_waiter`,
//   `core_thread_lock`, `blocking_futex_id`, and `lock` are immutable, atomic, or internally
//   synchronized `Send + Sync` fields.
// - `lock` synchronizes `state`, `exception`, `exceptionate_type`, `suspend_count`,
//   `user_exception_synth_code`, and `user_exception_synth_data`.
// - `core_thread` is synchronized by the dual-lock protocol (`lock` + `core_thread_lock`);
//   `user_entry` and `is_initial_thread` are written once under `lock` before
//   `core_thread.resume()` and read once in `thread_start_routine`; and `dll_node` is synchronized
//   by `process`'s lock.
// - `PinnedDrop::drop` runs only at refcount 0 on a deferred-deletion thread with exclusive access
//   after the thread either never started or reached `Lifecycle::Dying`/`Lifecycle::Dead`,
//   shrinking the process futex state pool, forgetting an unstarted `core_thread` if any, updating
//   atomic kcounters, and dropping owned fields with no thread-local affinity.
unsafe impl Send for ThreadDispatcherState {}
// SAFETY: See `Send` above; all shared accesses to interior mutable fields are synchronized by
// `lock`, `core_thread_lock`, `process`'s lock, internal field synchronization, or thread-start
// happens-before ordering.
unsafe impl Sync for ThreadDispatcherState {}

impl ThreadDispatcherState {
    /// Initializes the `ThreadDispatcherState` in-place.
    ///
    /// `disp_ptr` is the enclosing `ThreadDispatcher` address (for trace logging).
    fn init(
        disp_ptr: *const ThreadDispatcher,
        process: RefPtr<ProcessDispatcher>,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            canary: {
                // Creation side effects (trace logging and incrementing the creation counter)
                // live inside the initializer so that they run only when it is applied rather
                // than when the `PinInit` is constructed: a `PinInit` dropped without being
                // applied would otherwise bump the create counter with no matching destroy.
                ltracef!("entry obj {:p}\n", disp_ptr);
                DISPATCHER_THREAD_CREATE_COUNT.add(1);
                Canary::new()
            },
            state: ThreadState::new().into(),
            process,
            runtime_stats: ThreadRuntimeStats::new(),
            blocked_reason: core::sync::atomic::AtomicU32::new(Blocked::NONE.0),
            exceptionate <- Exceptionate::new(zx_types::ZX_EXCEPTION_CHANNEL_TYPE_THREAD),
            exception: None.into(),
            exceptionate_type: zx_types::ZX_EXCEPTION_CHANNEL_TYPE_NONE.into(),
            suspend_count: 0.into(),
            user_exception_synth_code: 0.into(),
            user_exception_synth_data: 0.into(),
            channel_waiter <- MessageWaiter::init(),
            core_thread_lock <- KMutex::init(),
            core_thread: UnsafeCell::new(core::ptr::null_mut()),
            user_entry: UnsafeCell::new(UserEntryState {
                pc: 0,
                sp: 0,
                arg1: 0,
                arg2: 0,
                tp: 0,
                abi_reg: 0,
            }),
            is_initial_thread: UnsafeCell::new(false),
            blocking_futex_id: RelaxedAtomicUsize::new(0),
            lock <- KMutex::init(),
            dll_node: DoublyLinkedListNode::new(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for ThreadDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        // Recover the enclosing `ThreadDispatcher` address for trace/debug logging.
        let disp_addr = core::ptr::from_ref(self.as_ref().get_ref())
            .addr()
            .wrapping_sub(ThreadDispatcher::STATE_OFFSET);
        let disp_ptr = core::ptr::with_exposed_provenance::<ThreadDispatcher>(disp_addr);
        ltracef!("entry obj {:p}\n", disp_ptr);
        let this = self.project();
        DISPATCHER_THREAD_DESTROY_COUNT.add(1);

        let state = this.state.get_inner_mut();
        let has_started =
            state.lifecycle() != Lifecycle::Initial && state.lifecycle() != Lifecycle::Initialized;
        let is_dying_or_dead =
            state.lifecycle() == Lifecycle::Dying || state.lifecycle() == Lifecycle::Dead;
        // The state is read without taking the lock. Destruction implies the last reference is
        // gone, so there is no concurrent access to race with.
        debug_assert!(
            !has_started || is_dying_or_dead,
            "Thread {:p} killed in bad state: {}",
            disp_ptr,
            lifecycle_to_string(state.lifecycle())
        );

        if state.lifecycle() != Lifecycle::Initial {
            // We grew the pool in initialize(), which transitioned the thread from its initial
            // state.
            this.process.futex_context().shrink_futex_state_pool();
        }

        // If make_runnable hasn't been called, then our core_thread has never run and we need to
        // be the ones to remove it.
        // SAFETY: Destruction has exclusive access (`ref_count == 0`), and a non-null
        // `core_thread` points to the live kernel `Thread` created in `ThreadDispatcher::create`.
        if !has_started
            && let Some(core_thread) = unsafe { ThreadPtr::from_raw(*this.core_thread.get_mut()) }
        {
            // Since the Thread is in an initialized state we can directly destruct it.
            // SAFETY: `core_thread` was initialized but never started, so forgetting it is safe.
            unsafe { core_thread.forget() };
        }
    }
}

pub type ThreadDispatcher = TypedDispatcher<ThreadDispatcherState>;

// SAFETY: `ThreadDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_THREAD` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently
// returns `&self.lock`, the single mutex exclusively guarding signal/observer state, without
// acquiring locks or blocking.
unsafe impl DispatcherState for ThreadDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Thread;
    const IS_WAITABLE: bool = (zx_types::ZX_DEFAULT_THREAD_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = ThreadDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn get_related_koid(disp: &ThreadDispatcher) -> zx_types::zx_koid_t {
        ThreadDispatcher::get_related_koid(disp)
    }

    #[inline]
    fn get_name(
        disp: &ThreadDispatcher,
        out_name: &mut [u8; zx_types::ZX_MAX_NAME_LEN],
    ) -> Result<(), Status> {
        ThreadDispatcher::get_name(disp, out_name)
    }

    #[inline]
    fn set_name(disp: &ThreadDispatcher, name: &[u8]) -> Result<(), Status> {
        ThreadDispatcher::set_name(disp, name)
    }
}

/// A wrapper around a raw pointer to the current [`ThreadDispatcher`].
///
/// This type explicitly does not implement [`Send`] or [`Sync`], guaranteeing that it cannot be
/// shared with or sent to other threads. Because the current user thread cannot be destroyed
/// while it is executing, it is safe to dereference the raw pointer into a [`ThreadDispatcher`]
/// reference.
#[derive(Debug)]
pub struct CurrentThreadDispatcher {
    ptr: *const ThreadDispatcher,
}

impl core::ops::Deref for CurrentThreadDispatcher {
    type Target = ThreadDispatcher;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `CurrentThreadDispatcher` does not implement `Send` or `Sync`, and the current
        // user thread cannot be destroyed while executing.
        unsafe { &*self.ptr }
    }
}

impl DoublyLinkedListContainable<ThreadDispatcher> for ThreadDispatcher {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<ThreadDispatcher> {
        &self.state().dll_node
    }
}

zr::static_assert!(
    core::mem::size_of::<DoublyLinkedListNode<ThreadDispatcher>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::align_of::<DoublyLinkedListNode<ThreadDispatcher>>()
        == core::mem::align_of::<usize>()
);

/// A wrapper around a pointer to the current thread's [`MessageWaiter`].
///
/// This type explicitly does not implement [`Send`] or [`Sync`] (`NonNull` is neither),
/// guaranteeing that it cannot be shared with or sent to other threads. Because the
/// [`MessageWaiter`] is embedded in the currently executing [`ThreadDispatcher`], it cannot be
/// destroyed while this thread is executing, making it safe to dereference the pointer into a
/// [`MessageWaiter`] reference.
pub struct CurrentMessageWaiter {
    ptr: core::ptr::NonNull<MessageWaiter>,
}

impl CurrentMessageWaiter {
    /// Returns a pointer to the current thread's [`MessageWaiter`], without materializing an
    /// intermediate `&MessageWaiter`.
    #[inline]
    pub fn as_non_null(&self) -> core::ptr::NonNull<MessageWaiter> {
        self.ptr
    }
}

impl core::ops::Deref for CurrentMessageWaiter {
    type Target = MessageWaiter;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `CurrentMessageWaiter` does not implement `Send` or `Sync`, so it cannot be
        // shared with other threads. `self.ptr` points to the `MessageWaiter` embedded in the
        // current `ThreadDispatcher`, which cannot be destroyed while this thread is executing.
        unsafe { self.ptr.as_ref() }
    }
}

/// Default rights for a thread handle.
const DEFAULT_RIGHTS: zx_rights_t = zx_types::ZX_DEFAULT_THREAD_RIGHTS;

/// 16-byte-aligned stack buffer staging `N` elements of `T` between user memory and the arch
/// register state accessors.
#[repr(C, align(16))]
struct AlignedBytes<const N: usize, T>([T; N]);

zr::static_assert!(
    object_constants::kThreadStateGeneralRegsAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
zr::static_assert!(
    object_constants::kThreadStateFpRegsAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
zr::static_assert!(
    object_constants::kThreadStateVectorRegsAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
zr::static_assert!(
    object_constants::kThreadStateDebugRegsAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
zr::static_assert!(
    object_constants::kThreadStateSingleStepAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
#[cfg(target_arch = "aarch64")]
zr::static_assert!(
    object_constants::kThreadStateArm64SveAlign <= core::mem::align_of::<AlignedBytes<0, u8>>()
);
#[cfg(target_arch = "aarch64")]
zr::static_assert!(
    core::mem::size_of::<zx_types::zx_arm64_thread_state_sve_regs_t>()
        == object_constants::kThreadStateArm64SveSize
);

impl ThreadDispatcher {
    /// Returns default rights for a thread handle.
    pub const fn default_rights() -> zx_rights_t {
        DEFAULT_RIGHTS
    }

    /// Returns a wrapper that dereferences to the current [`ThreadDispatcher`].
    #[inline]
    pub fn get_current() -> CurrentThreadDispatcher {
        // SAFETY: Calling `current_user_thread` is safe when executing in a valid user thread
        // context.
        let ptr = unsafe { crate::kernel::thread::current_user_thread() };
        debug_assert!(!ptr.is_null());
        CurrentThreadDispatcher { ptr }
    }

    /// Returns a wrapper that dereferences to the current [`ThreadDispatcher`], or `None` if the
    /// current thread is not a user thread (i.e., not associated with a `ThreadDispatcher`).
    #[inline]
    pub fn try_get_current() -> Option<CurrentThreadDispatcher> {
        // SAFETY: `current_user_thread` returns the current thread's `user_thread`, or null when
        // executing on a kernel-only thread.
        let ptr = unsafe { crate::kernel::thread::current_user_thread() };
        if ptr.is_null() { None } else { Some(CurrentThreadDispatcher { ptr }) }
    }

    /// Returns a wrapper that dereferences to the current thread's [`MessageWaiter`].
    /// For ChannelDispatcher use.
    #[inline]
    pub fn get_current_message_waiter() -> CurrentMessageWaiter {
        let current = Self::get_current();
        CurrentMessageWaiter { ptr: core::ptr::NonNull::from(&current.state().channel_waiter) }
    }

    /// Asserts that the dispatcher state is valid.
    #[inline]
    pub fn assert_canary(&self) {
        self.state().canary.assert();
    }

    /// Returns a reference to the parent process.
    #[inline]
    pub fn process(&self) -> &ProcessDispatcher {
        self.assert_canary();
        &self.state().process
    }

    /// Returns the koid of the parent process.
    #[inline]
    pub fn get_related_koid(&self) -> zx_types::zx_koid_t {
        self.process().get_koid()
    }

    /// Creates a new child `ThreadDispatcher` under the given parent process.
    pub fn create(
        process: RefPtr<ProcessDispatcher>,
        _flags: u32,
        name: &[u8],
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        // Create the user-mode thread and attach it to the process and lower level thread.
        let disp = Self::alloc_with_state(0, |this, _| ThreadDispatcherState::init(this, process))?;
        let handle = KernelHandle::new(disp);

        let user_thread = RefPtr::as_ptr(handle.dispatcher()).cast_mut();

        // The default profile for user mode threads is a fair profile with default
        // weight which is not inherited by default.
        let profile = SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, false);

        // Create the lower level thread and attach it to the scheduler. `zx_thread_create`
        // documents `ZX_ERR_NO_MEMORY` for any failure to allocate the thread's resources, so
        // report that regardless of the underlying error.
        // SAFETY: `user_thread` is valid for the lifetime of `handle`, and syscall context may
        // block with no active `ChainLockTransaction`.
        let core_thread = unsafe {
            crate::kernel::thread::create_with_profile(
                name,
                thread_start_routine,
                user_thread.cast::<c_void>(),
                &profile,
            )
        }
        .map_err(|_| Status::NO_MEMORY)?;

        // We haven't yet completed initialization of `user_thread`, and references to it
        // haven't possibly escaped this thread. We can safely set `core_thread` outside the
        // lock.
        // SAFETY: `handle` is uniquely owned and has not escaped this function yet, so no
        // concurrent reader or writer of `core_thread` exists.
        unsafe {
            *handle.dispatcher().state().core_thread.get() = core_thread.as_raw();
        }

        // The syscall layer will call initialize().
        Ok((handle, Self::default_rights()))
    }

    /// Changes states of the object, doing what is appropriate for the state transition.
    ///
    /// Callers have already asserted the canary before taking the state lock.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    unsafe fn set_state_locked(
        &self,
        token: &mut ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
        lifecycle: Lifecycle,
    ) {
        ltracef!(
            "thread {:p}: state {} ({})\n",
            self,
            lifecycle as u32,
            lifecycle_to_string(lifecycle)
        );

        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe { self.state().state.get_mut(token) }.set_lifecycle(lifecycle);

        match lifecycle {
            Lifecycle::Running => {
                // SAFETY: The caller guarantees `token` was obtained by locking
                // `self.state().lock`.
                unsafe {
                    self.update_state_locked(token, ZX_THREAD_SUSPENDED, ZX_THREAD_RUNNING);
                }
            }
            Lifecycle::Suspended => {
                // SAFETY: The caller guarantees `token` was obtained by locking
                // `self.state().lock`.
                unsafe {
                    self.update_state_locked(token, ZX_THREAD_RUNNING, ZX_THREAD_SUSPENDED);
                }
            }
            Lifecycle::Dead => {
                // SAFETY: The caller guarantees `token` was obtained by locking
                // `self.state().lock`.
                unsafe {
                    self.update_state_locked(
                        token,
                        ZX_THREAD_RUNNING | ZX_THREAD_SUSPENDED,
                        ZX_THREAD_TERMINATED,
                    );
                }
            }
            _ => {
                // Nothing to do.
                // In particular, for the Dying state we don't modify the Suspended
                // or Running signals: For observer purposes they'll only be interested
                // in the transition from {Suspended, Running} to Dead.
            }
        }
    }

    /// Returns the current lifecycle while the state lock is held.
    ///
    /// Callers have already asserted the canary before taking the state lock.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    unsafe fn lifecycle_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> Lifecycle {
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe { self.state().state.get(token) }.lifecycle()
    }

    /// Returns true if the thread is dying or dead. Threads never return to a previous state
    /// from dying/dead so once this is true it will never flip back to false.
    ///
    /// Acquires this thread's dispatcher lock (panicking when debug assertions are enabled, or
    /// deadlocking otherwise, if already held by the calling thread).
    pub fn is_dying_or_dead(&self) -> bool {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        // SAFETY: `guard` holds `self`'s state lock.
        unsafe { self.is_dying_or_dead_locked(guard.token()) }
    }

    /// Returns true if the thread is dying or dead, with the state lock already held.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    pub(crate) unsafe fn is_dying_or_dead_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> bool {
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        let lifecycle = unsafe { self.lifecycle_locked(token) };
        lifecycle == Lifecycle::Dying || lifecycle == Lifecycle::Dead
    }

    /// Returns true if the thread was ever started (even if it is dead now).
    /// Threads never return to an Initial state after starting, so once this is
    /// true it will never flip back to false.
    ///
    /// Acquires this thread's dispatcher lock (panicking when debug assertions are enabled, or
    /// deadlocking otherwise, if already held by the calling thread).
    pub fn has_started(&self) -> bool {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        // SAFETY: `guard` holds `self`'s state lock.
        unsafe { self.has_started_locked(guard.token()) }
    }

    /// Returns true if the thread was ever started, with the state lock already held.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    unsafe fn has_started_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> bool {
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        let lifecycle = unsafe { self.lifecycle_locked(token) };
        lifecycle != Lifecycle::Initial && lifecycle != Lifecycle::Initialized
    }

    /// Returns the lower level kernel thread backing this dispatcher, or `None` if
    /// [`ThreadDispatcherState::core_thread`] has been cleared.
    ///
    /// `ThreadDispatcherState::core_thread` is synchronized by `self.state().lock` (for reads)
    /// and both `self.state().lock` and `self.state().core_thread_lock` (for clearing), so
    /// `_token` proves the caller holds `self.state().lock`.
    ///
    /// Callers have already asserted the canary before taking the state lock.
    ///
    /// # Safety
    ///
    /// `_token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    unsafe fn try_core_thread_locked(
        &self,
        _token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> Option<ThreadPtr> {
        // SAFETY: Caller guarantees `_token` was obtained by locking `self.state().lock`, and
        // `core_thread` is only cleared while holding both `lock` and `core_thread_lock`.
        let core_thread = unsafe { *self.state().core_thread.get() };
        // SAFETY: A non-null `core_thread` names the live kernel thread created for this
        // dispatcher, which outlives it.
        unsafe { ThreadPtr::from_raw(core_thread) }
    }

    /// Clears `core_thread` to null under `core_thread_lock`.
    ///
    /// # Safety
    ///
    /// `_token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`), and `core_thread` must currently be non-null.
    unsafe fn reset_core_thread_locked(
        &self,
        _token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) {
        ksync::lock!(let _core_guard = self.state().lock_core_thread_lock());
        // SAFETY: Both `self.state().lock` (per `_token`) and `self.state().core_thread_lock`
        // (`_core_guard`) are held, granting exclusive access to `core_thread`.
        unsafe {
            debug_assert!(!(*self.state().core_thread.get()).is_null());
            *self.state().core_thread.get() = core::ptr::null_mut();
        }
    }

    /// Returns the raw `core_thread` pointer while `self.state().lock` is held (for
    /// [`CoreThreadObservation`]).
    ///
    /// # Safety
    ///
    /// `_token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    #[inline]
    unsafe fn core_thread_raw_locked(
        &self,
        _token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> *mut Thread {
        // SAFETY: Caller guarantees `_token` holds `self.state().lock`, which prevents any
        // concurrent write to `core_thread`.
        unsafe { *self.state().core_thread.get() }
    }

    /// Acquires `core_thread_lock` and returns a [`CoreThreadObservation`] of `core_thread`.
    ///
    /// `core_thread_lock` is a lower level lock which is needed to satisfy some odd
    /// synchronization requirements when blocking a thread in a futex and declaring a new owner
    /// in the process. It is held until the returned observation is released or dropped.
    ///
    /// Requires the caller to hold this thread's dispatcher lock, as proven by `token`.
    ///
    /// # Safety
    ///
    /// - `token` must have been obtained from a guard on **this particular instance's**
    ///   dispatcher lock (e.g. [`NullableThreadDispatcherGuard::token`] for a guard over `self`).
    ///   A [`ksync::LockToken`] only identifies a lock class, not a lock instance, so the type
    ///   system cannot enforce this.
    /// - Interrupts must be disabled on the calling CPU and must remain disabled on the calling
    ///   CPU until the returned [`CoreThreadObservation`] is released or dropped, and `self` must
    ///   outlive the returned [`CoreThreadObservation`].
    /// - Holding the lock is necessary but not sufficient: the caller must also be following
    ///   `FutexContext`'s synchronization protocol (holding the owning futex context's state lock
    ///   and pending-operation references for the threads involved, and obeying its lock
    ///   ordering for `core_thread_lock` relative to chain locks).
    #[inline]
    pub(super) unsafe fn observe_core_thread_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> CoreThreadObservation {
        // SAFETY: Caller guarantees `token` holds `self.state().lock`, interrupts are disabled on
        // the calling CPU and remain disabled until the returned observation is released or
        // dropped, `self` outlives the returned observation, and `self.state().core_thread_lock`
        // is not already held on this CPU.
        unsafe {
            let core_thread = self.core_thread_raw_locked(token);
            let lock = core::ptr::from_ref(&**self.state().core_thread_lock.raw_mutex());
            CoreThreadObservation::acquire(core_thread, lock)
        }
    }

    /// Returns the lower level kernel thread backing this dispatcher from
    /// [`ThreadDispatcherState::core_thread`] while `self.state().lock` is held.
    ///
    /// # Panics
    ///
    /// Panics if `ThreadDispatcherState::core_thread` has already been cleared.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    pub(crate) unsafe fn core_thread_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> ThreadPtr {
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe { self.try_core_thread_locked(token) }
            .expect("core thread was cleared before the thread reached the Dead lifecycle")
    }

    /// Completes initialization of a newly constructed `ThreadDispatcher` outside of the
    /// constructor. If this fails, the object is invalid and should be dropped.
    ///
    /// The caller must not hold this thread's dispatcher lock.
    ///
    /// # Safety
    ///
    /// The thread has not started running, and no chain lock transaction is active on this CPU.
    pub unsafe fn initialize(&self) -> Result<(), Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        // Make sure we contribute a FutexState object to our process's futex state.
        self.process().futex_context().grow_futex_state_pool()?;

        ksync::lock!(let mut guard = self.state().lock_lock());
        // Associate the proc's address space with this thread. All threads start off with the
        // normal address space as their active aspace.
        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread = unsafe { self.core_thread_locked(guard.token()) };
        // SAFETY: `core_thread` points to a live `Thread` that has not started running, no chain
        // lock transaction is active on this CPU, and the process stays alive while its normal
        // address space is assigned to the thread.
        unsafe { self.process().attach_normal_aspace_to_thread(core_thread) };
        // we've entered the initialized state
        // SAFETY: `guard` holds `self`'s state lock.
        unsafe {
            self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Initialized);
        }
        Ok(())
    }

    /// Starts this thread running inside the parent process with the provided entry state.
    ///
    /// Only valid to be called on a thread in the `Initialized` state that has not yet been
    /// started. If `ensure_initial_thread` is true, the thread will only start if it is the
    /// first thread in the process.
    pub fn start(&self, entry: UserEntryState, ensure_initial_thread: bool) -> Result<(), Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        // add ourselves to the process, which may fail if the process is in a dead state.
        // If the process is live then it will call our make_runnable routine.
        self.process().add_initialized_thread(self, ensure_initial_thread, &entry)
    }

    /// Transitions a thread from the `Initialized` state to either the `Running` or `Suspended`
    /// state.
    ///
    /// It is the caller's responsibility to ensure this thread is registered with the parent
    /// process, as such this is only expected to be called from the `ProcessDispatcher`.
    ///
    /// `ProcessDispatcher::add_initialized_thread` depends on this being infallible once both
    /// checks below have passed, so nothing after them may return an error.
    pub(super) fn make_runnable(
        &self,
        entry: UserEntryState,
        suspended: bool,
        is_initial_thread: bool,
    ) -> Result<(), Status> {
        self.state().canary.assert();
        if !crate::arch_rs::vm::is_valid_user_pc(entry.pc as usize) {
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let mut guard = self.state().lock_lock());

        // SAFETY: `guard` holds `self`'s state lock.
        if unsafe { self.lifecycle_locked(guard.token()) } != Lifecycle::Initialized {
            return Err(Status::BAD_STATE);
        }

        // save the user space entry state and whether this is the initial thread in its process
        // SAFETY: `self` is in `Lifecycle::Initialized` (so its kernel thread has not started
        // yet), and `guard` holds `self`'s state lock, so we have exclusive access to `user_entry`
        // and `is_initial_thread`.
        unsafe {
            *self.state().user_entry.get() = entry;
            *self.state().is_initial_thread.get() = is_initial_thread;
        }

        // update our suspend count to account for our parent state
        if suspended {
            *guard.as_mut().fields_mut().suspend_count += 1;
        }

        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread = unsafe { self.core_thread_locked(guard.token()) };

        // Attach the ThreadDispatcher to the core thread. This takes out an additional
        // reference on the ThreadDispatcher.
        // SAFETY: `self` is a valid `ThreadDispatcher` and `core_thread` is a live kernel thread
        // in the `Initial` state with no `user_thread` yet attached.
        unsafe { core_thread.set_usermode_thread(RefPtr::from_ref(self)) };

        // start the thread in Running state, if we're starting suspended it will transition to
        // Suspended when it checks thread signals before executing any user code
        // SAFETY: `guard` holds `self`'s state lock.
        unsafe {
            self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Running);
        }

        // Given this is no longer a kernel-only thread, start memory stall accounting
        // by entering the Inactive state.
        // SAFETY: `core_thread` is live and in the `Initial` state prior to `resume()` below, so it
        // has never been scheduled, is still in the `IgnoredKernelOnly` stall state, and this
        // caller has exclusive access to its `memory_stall_state`.
        unsafe { core_thread.set_memory_stall_state_inactive() };

        if *guard.fields().suspend_count == 0 {
            // SAFETY: `core_thread` is live; this dispatcher holds it until it exits.
            unsafe { core_thread.resume() };
        } else {
            // core_thread.suspend() only fails if the underlying thread is already dead,
            // which we should ignore here to match the behavior of core_thread.resume();
            // our `exiting_current()` callback will run shortly to clean us up
            // SAFETY: `core_thread` is live; this dispatcher holds it until it exits.
            let _ = unsafe { core_thread.suspend() };
        }

        Ok(())
    }

    /// Terminates the current thread. Does not return.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The calling CPU's per-CPU state is initialized and `ConstructFirstThread` has completed,
    ///   with the current thread being a valid, live, non-idle user [`Thread`] in
    ///   `ThreadStateKind::Running`.
    /// - Interrupts are enabled (`!ints_disabled()`), blocking is permitted
    ///   (`!blocking_disallowed()`), and no `ChainLockTransaction`, thread lock,
    ///   `Thread::get_list_lock()`, scheduler lock, spinlock, or lock conflicting with queued
    ///   deferred object destructors is held on the calling CPU.
    /// - No Rust reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling
    ///   thread.
    pub unsafe fn exit_current() -> ! {
        // SAFETY: Forwarded from the caller's preconditions.
        unsafe { crate::kernel::thread::current_exit(0) }
    }

    /// Sets the exception dispatcher and exceptionate type for the thread.
    ///
    /// This state is needed by [`Self::get_info_for_userspace`].
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    #[inline]
    pub(crate) unsafe fn set_exception_dispatcher_locked(
        &self,
        token: &mut ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
        exception: RefPtr<ExceptionDispatcher>,
        exceptionate_type: u32,
    ) {
        self.state().canary.assert();
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe {
            *self.state().exception.get_mut(token) = Some(exception);
            *self.state().exceptionate_type.get_mut(token) = exceptionate_type;
            self.state().state.get_mut(token).set_exception(Exception::Unprocessed);
        }
    }

    /// Clears the exception dispatcher on the thread and returns whether the thread is dying or
    /// dead.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    #[inline]
    pub(crate) unsafe fn clear_exception_locked(
        &self,
        token: &mut ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> bool {
        self.state().canary.assert();
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe {
            let lifecycle = self.state().state.get(token).lifecycle();
            let dying_or_dead = lifecycle == Lifecycle::Dying || lifecycle == Lifecycle::Dead;
            *self.state().exception.get_mut(token) = None;
            *self.state().exceptionate_type.get_mut(token) =
                zx_types::ZX_EXCEPTION_CHANNEL_TYPE_NONE;
            self.state().state.get_mut(token).set_exception(Exception::Idle);
            dying_or_dead
        }
    }

    /// Returns true if waiting for an exception response.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    #[inline]
    pub(crate) unsafe fn in_exception_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> bool {
        ltrace_entry_obj!(self);
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe { self.state().exception.get(token).is_some() }
    }

    /// Returns true if the thread is suspended or processing an exception.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained from locking **this particular instance's** state lock
    /// (`self.state().lock`).
    #[inline]
    unsafe fn suspended_or_in_exception_locked(
        &self,
        token: &ksync::LockToken<'_, ThreadDispatcherStateLockClass>,
    ) -> bool {
        // SAFETY: The caller guarantees `token` was obtained by locking `self.state().lock`.
        unsafe {
            self.state().state.get(token).lifecycle() == Lifecycle::Suspended
                || self.in_exception_locked(token)
        }
    }

    /// Marks the current thread for termination. The thread will actually terminate when the
    /// kernel stack unwinds.
    pub fn kill_current() {
        // SAFETY: Called on a running non-idle user thread after `ConstructFirstThread`, with
        // neither its thread lock nor an active `ChainLockTransaction` held.
        unsafe { crate::kernel::thread::current_kill() };
    }

    /// Kills this thread.
    pub fn kill(&self) {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        ksync::lock!(let mut guard = self.state().lock_lock());

        // SAFETY: `guard` holds `self`'s state lock.
        match unsafe { self.lifecycle_locked(guard.token()) } {
            Lifecycle::Initial | Lifecycle::Initialized => {
                // thread was never started, leave in this state
            }
            // Dying threads can still be blocked on a ZX_EXCP_THREAD_EXITING exception.
            Lifecycle::Running | Lifecycle::Suspended | Lifecycle::Dying => {
                // deliver a kernel kill signal to the thread
                // SAFETY: `guard` holds `self`'s state lock and `core_thread` is live while the
                // lifecycle is not yet `Dead`.
                unsafe { self.core_thread_locked(guard.token()).kill() };

                // enter the dying state
                // SAFETY: `guard` holds `self`'s state lock.
                unsafe {
                    self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dying);
                }
            }
            Lifecycle::Dead => {
                // already dead
            }
        }
    }

    /// Returns whether this `ThreadDispatcher` is the current thread.
    #[inline]
    pub fn is_current(&self) -> bool {
        // SAFETY: Calling `current_user_thread` is safe when executing in a valid thread context.
        core::ptr::eq(self, unsafe { crate::kernel::thread::current_user_thread() })
    }

    /// Suspends the thread.
    ///
    /// Returns `Ok` on success, or `BAD_STATE` iff the thread is dying or dead.
    pub fn suspend(&self) -> Result<(), Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        ksync::lock!(let mut guard = self.state().lock_lock());

        // SAFETY: `guard` holds `self`'s state lock.
        let lifecycle = unsafe { self.lifecycle_locked(guard.token()) };
        ltracef!("{:p}: state {}\n", self, lifecycle_to_string(lifecycle));

        // Update `suspend_count` in all cases so that we can always verify a sane value - it's
        // possible both suspend() and resume() get called while the thread is Dying.
        debug_assert!(*guard.fields().suspend_count >= 0);
        *guard.as_mut().fields_mut().suspend_count += 1;

        match lifecycle {
            Lifecycle::Initial => {
                // Unreachable, thread leaves Initial state before create() returns.
                debug_assert!(false);
                Err(Status::BAD_STATE)
            }
            Lifecycle::Initialized => {
                // If the thread hasn't started yet, don't actually try to suspend it. We need to
                // let start() run first to set up userspace entry data, which will then suspend
                // if the count is still >0 at that time.
                Ok(())
            }
            Lifecycle::Running | Lifecycle::Suspended => {
                if *guard.fields().suspend_count == 1 {
                    // SAFETY: `guard` holds `self`'s state lock and `core_thread` is live while
                    // the lifecycle is not yet `Dead`.
                    return unsafe { self.core_thread_locked(guard.token()).suspend() };
                }
                Ok(())
            }
            Lifecycle::Dying | Lifecycle::Dead => Err(Status::BAD_STATE),
        }
    }

    /// Resumes execution of this thread.
    pub fn resume(&self) {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        ksync::lock!(let mut guard = self.state().lock_lock());

        debug_assert!(*guard.fields().suspend_count > 0);
        *guard.as_mut().fields_mut().suspend_count -= 1;

        // SAFETY: `guard` holds `self`'s state lock.
        match unsafe { self.lifecycle_locked(guard.token()) } {
            Lifecycle::Initial => {
                // Unreachable, thread leaves Initial state before create() returns.
                debug_assert!(false);
            }
            Lifecycle::Initialized => {}
            Lifecycle::Running | Lifecycle::Suspended => {
                // It's possible the thread never transitioned from Running -> Suspended.
                if *guard.fields().suspend_count == 0 {
                    // SAFETY: `guard` holds `self`'s state lock and `core_thread` is live while
                    // the lifecycle is not yet `Dead`.
                    unsafe { self.core_thread_locked(guard.token()).resume() };
                }
            }
            Lifecycle::Dying | Lifecycle::Dead => {
                // If it's dying or dead then bail.
            }
        }
    }

    /// Issues a restricted kick on the thread which will kick the thread out of restricted mode
    /// to normal mode if it's currently in restricted mode, or remember the kick state for the
    /// next attempt to enter restricted state.
    ///
    /// Returns `Ok` on success or `BAD_STATE` iff the thread is dying or dead.
    pub fn restricted_kick(&self) -> Result<(), Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        ksync::lock!(let guard = self.state().lock_lock());

        // SAFETY: `guard` holds `self`'s state lock.
        match unsafe { self.lifecycle_locked(guard.token()) } {
            Lifecycle::Initial => {
                // Unreachable, thread leaves Initial state before create() returns.
                debug_assert!(false);
                Err(Status::BAD_STATE)
            }
            Lifecycle::Initialized | Lifecycle::Running | Lifecycle::Suspended => {
                // SAFETY: `guard` holds `self`'s state lock and `core_thread` is live while the
                // lifecycle is not yet `Dead`.
                unsafe { self.core_thread_locked(guard.token()).restricted_kick() }
            }
            Lifecycle::Dying | Lifecycle::Dead => Err(Status::BAD_STATE),
        }
    }

    /// Callback from the kernel when the thread is suspending.
    pub fn suspending(&self) {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        // Update the state before sending any notifications out. We want the
        // receiver to see the new state.
        {
            ksync::lock!(let mut guard = self.state().lock_lock());

            // Don't suspend if we are racing with our own death.
            // SAFETY: `guard` holds `self`'s state lock.
            if unsafe { self.lifecycle_locked(guard.token()) } != Lifecycle::Dying {
                // SAFETY: `guard` holds `self`'s state lock.
                unsafe {
                    self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Suspended);
                }
            }
        }

        ltrace_exit_obj!(self);
    }

    /// Callback from the kernel when the thread is attempting to resume from suspension.
    ///
    /// Returns `true` if the thread transitioned out of suspension (or is dying), or `false` if a
    /// new suspend token was acquired before resumption completed and the caller must re-suspend.
    pub fn try_resuming(&self) -> bool {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        // Update the state before sending any notifications out. We want the
        // receiver to see the new state.
        let resumed = {
            ksync::lock!(let mut guard = self.state().lock_lock());

            // SAFETY: `guard` holds `self`'s state lock.
            let lifecycle = unsafe { self.lifecycle_locked(guard.token()) };
            debug_assert!(matches!(lifecycle, Lifecycle::Suspended | Lifecycle::Dying));
            if lifecycle == Lifecycle::Dying {
                // Don't change state if we are racing with our own death; let the caller unwind
                // and process THREAD_SIGNAL_KILL.
                true
            } else if *guard.fields().suspend_count > 0 {
                // Another suspend token was acquired while we were still in Lifecycle::Suspended.
                // Keep Lifecycle::Suspended intact so ZX_THREAD_SUSPENDED never flickers off and
                // register state remains readable; ThreadDispatcher::suspend() already raised
                // THREAD_SIGNAL_SUSPEND under this lock, so current_do_suspend() will loop and
                // block.
                false
            } else {
                // SAFETY: `guard` holds `self`'s state lock.
                unsafe {
                    self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Running);
                }
                true
            }
        };

        ltrace_exit_obj!(self);
        resumed
    }

    /// `SIZE` is the size in bytes of the state type to read.
    /// `F` is a function that gets that state and has signature
    /// `FnOnce(*mut Thread, &mut [u8; SIZE]) -> Result<(), Status>`.
    fn read_state_generic<const SIZE: usize, F>(
        &self,
        get_state_func: F,
        buffer: UserOutPtr<u8>,
        buffer_size: usize,
    ) -> Result<(), Status>
    where
        F: FnOnce(*mut Thread, &mut [u8; SIZE]) -> Result<(), Status>,
    {
        if buffer_size < SIZE {
            return Err(Status::BUFFER_TOO_SMALL);
        }

        let mut state = AlignedBytes([0u8; SIZE]);

        {
            ksync::lock!(let guard = self.state().lock_lock());
            // We can't be reading regs while the thread transitions from SUSPENDED to RUNNING.
            // SAFETY: `guard` locks `self.state().lock`, so its token belongs to this instance.
            if !unsafe { self.suspended_or_in_exception_locked(guard.token()) } {
                return Err(Status::BAD_STATE);
            }
            // SAFETY: `guard` holds `self`'s state lock.
            let core_thread = unsafe { self.core_thread_locked(guard.token()) };
            get_state_func(core_thread.as_raw(), &mut state.0)?;
        }

        // Since copy may fault, copy only after releasing the lock.
        buffer.reinterpret::<[u8; SIZE]>().copy_to_user(&state.0)
    }

    /// For debugger usage. Reads architectural state from this thread into `buffer`.
    pub fn read_state(
        &self,
        state_kind: u32,
        buffer: UserOutPtr<u8>,
        buffer_size: usize,
    ) -> Result<(), Status> {
        self.state().canary.assert();

        ltrace_entry_obj!(self);

        match state_kind {
            zx_types::ZX_THREAD_STATE_GENERAL_REGS => {
                self.read_state_generic::<{ object_constants::kThreadStateGeneralRegsSize }, _>(
                    // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active) with its saved user register frame valid and only
                    // accessed under its lock, and `out` is a uniquely accessed 16-byte-aligned
                    // stack buffer disjoint from `thread`'s state.
                    |thread, out| unsafe { arch_get_general_regs(thread, out.as_mut_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_FP_REGS => {
                self.read_state_generic::<{ object_constants::kThreadStateFpRegsSize }, _>(
                    // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is a
                    // live, initialized user `Thread` (created after early CPU 0 extended-register
                    // init) kept suspended or in an exception with no chain lock transaction
                    // active, and `out` is a uniquely accessed 16-byte-aligned stack buffer
                    // disjoint from `thread`'s state.
                    |thread, out| unsafe { arch_get_fp_regs(thread, out.as_mut_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_VECTOR_REGS => {
                self.read_state_generic::<{ object_constants::kThreadStateVectorRegsSize }, _>(
                    // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is a
                    // live, initialized user `Thread` (created after early CPU 0 extended-register
                    // init) kept suspended or in an exception with no chain lock transaction
                    // active, and `out` is a uniquely accessed 16-byte-aligned stack buffer
                    // disjoint from `thread`'s state.
                    |thread, out| unsafe { arch_get_vector_regs(thread, out.as_mut_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_DEBUG_REGS => {
                self.read_state_generic::<{ object_constants::kThreadStateDebugRegsSize }, _>(
                    // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active), and `out` is a uniquely accessed 16-byte-aligned stack
                    // buffer disjoint from `thread`'s state.
                    |thread, out| unsafe { arch_get_debug_regs(thread, out.as_mut_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_SINGLE_STEP => {
                self.read_state_generic::<{ object_constants::kThreadStateSingleStepSize }, _>(
                    // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active) with its saved user register frame valid and only
                    // accessed under its lock, and `out` is a uniquely accessed 16-byte-aligned
                    // stack buffer disjoint from `thread`'s state.
                    |thread, out| unsafe { arch_get_single_step(thread, out.as_mut_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_ARM64_SVE => {
                #[cfg(target_arch = "aarch64")]
                {
                    if !arch_arm64_sve_supported() {
                        return Err(Status::NOT_SUPPORTED);
                    }
                    self.read_state_generic::<
                        { core::mem::size_of::<zx_types::zx_arm64_thread_state_sve_regs_t>() },
                        _,
                    >(
                        // SAFETY: `read_state_generic` holds `self.state().lock` while `thread` is
                        // a live user `Thread` kept suspended or in an exception (no chain lock
                        // transaction active), and `out` is a uniquely accessed 16-byte-aligned
                        // stack buffer disjoint from `thread`'s state.
                        |thread, out| unsafe { arch_get_arm64_sve(thread, out.as_mut_ptr()) },
                        buffer,
                        buffer_size,
                    )
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    Err(Status::NOT_SUPPORTED)
                }
            }
            _ => Err(Status::INVALID_ARGS),
        }
    }

    /// `SIZE` is the size in bytes of the state type to write.
    /// `F` is a function that sets that state and has signature
    /// `FnOnce(*mut Thread, &[u8]) -> Result<(), Status>`.
    fn write_state_generic<const SIZE: usize, F>(
        &self,
        set_state_func: F,
        buffer: UserInPtr<u8>,
        buffer_size: usize,
    ) -> Result<(), Status>
    where
        F: FnOnce(*mut Thread, &[u8]) -> Result<(), Status>,
    {
        if buffer_size < SIZE {
            return Err(Status::BUFFER_TOO_SMALL);
        }

        let mut state = AlignedBytes([MaybeUninit::<u8>::uninit(); SIZE]);
        let state_slice = buffer.copy_slice_from_user(&mut state.0)?;

        ksync::lock!(let guard = self.state().lock_lock());

        // We can't be writing regs while the thread transitions from SUSPENDED to RUNNING.
        // SAFETY: `guard` locks `self.state().lock`, so its token belongs to this instance.
        if !unsafe { self.suspended_or_in_exception_locked(guard.token()) } {
            return Err(Status::BAD_STATE);
        }

        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread = unsafe { self.core_thread_locked(guard.token()) };
        set_state_func(core_thread.as_raw(), state_slice)
    }

    /// For debugger usage. Writes architectural state to this thread from `buffer`.
    pub fn write_state(
        &self,
        state_kind: u32,
        buffer: UserInPtr<u8>,
        buffer_size: usize,
    ) -> Result<(), Status> {
        self.state().canary.assert();

        ltrace_entry_obj!(self);

        match state_kind {
            zx_types::ZX_THREAD_STATE_GENERAL_REGS => {
                self.write_state_generic::<{ object_constants::kThreadStateGeneralRegsSize }, _>(
                    // SAFETY: `write_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active) with its saved user register frame valid and only
                    // accessed under its lock, and `in_` is an unmutated, initialized
                    // 16-byte-aligned stack buffer disjoint from `thread`'s state.
                    |thread, in_| unsafe { arch_set_general_regs(thread, in_.as_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_FP_REGS => {
                self.write_state_generic::<{ object_constants::kThreadStateFpRegsSize }, _>(
                    // SAFETY: `write_state_generic` holds `self.state().lock` while `thread` is a
                    // live, initialized user `Thread` (created after early CPU 0 extended-register
                    // init) kept suspended or in an exception with no chain lock transaction
                    // active, and `in_` is an unmutated, initialized 16-byte-aligned stack buffer
                    // disjoint from `thread`'s state.
                    |thread, in_| unsafe { arch_set_fp_regs(thread, in_.as_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_VECTOR_REGS => {
                self.write_state_generic::<{ object_constants::kThreadStateVectorRegsSize }, _>(
                    // SAFETY: `write_state_generic` holds `self.state().lock` while `thread` is a
                    // live, initialized user `Thread` (created after early CPU 0 extended-register
                    // init) kept suspended or in an exception with no chain lock transaction
                    // active, and `in_` is an unmutated, initialized 16-byte-aligned stack buffer
                    // disjoint from `thread`'s state.
                    |thread, in_| unsafe { arch_set_vector_regs(thread, in_.as_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_DEBUG_REGS => {
                self.write_state_generic::<{ object_constants::kThreadStateDebugRegsSize }, _>(
                    // SAFETY: `write_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active) in kernel mode (CPL 0, `DR7.GD == 0`), and `in_` is an
                    // unmutated, initialized 16-byte-aligned stack buffer disjoint from `thread`'s
                    // state.
                    |thread, in_| unsafe { arch_set_debug_regs(thread, in_.as_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_SINGLE_STEP => {
                self.write_state_generic::<{ object_constants::kThreadStateSingleStepSize }, _>(
                    // SAFETY: `write_state_generic` holds `self.state().lock` while `thread` is a
                    // live user `Thread` kept suspended or in an exception (no chain lock
                    // transaction active) with its saved user register frame valid and only
                    // accessed under its lock, and `in_` is an unmutated, initialized
                    // 16-byte-aligned stack buffer disjoint from `thread`'s state.
                    |thread, in_| unsafe { arch_set_single_step(thread, in_.as_ptr()) },
                    buffer,
                    buffer_size,
                )
            }
            zx_types::ZX_THREAD_STATE_ARM64_SVE => {
                #[cfg(target_arch = "aarch64")]
                {
                    if !arch_arm64_sve_supported() {
                        return Err(Status::NOT_SUPPORTED);
                    }
                    self.write_state_generic::<
                        { core::mem::size_of::<zx_types::zx_arm64_thread_state_sve_regs_t>() },
                        _,
                    >(
                        // SAFETY: `write_state_generic` holds `self.state().lock` while `thread`
                        // is a live user `Thread` kept suspended or in an exception (no chain lock
                        // transaction active), and `in_` is an unmutated, initialized
                        // 16-byte-aligned stack buffer disjoint from `thread`'s state.
                        |thread, in_| unsafe { arch_set_arm64_sve(thread, in_.as_ptr()) },
                        buffer,
                        buffer_size,
                    )
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    Err(Status::NOT_SUPPORTED)
                }
            }
            _ => Err(Status::INVALID_ARGS),
        }
    }

    /// Sets the base profile for this thread.
    pub fn set_base_profile(&self, profile: &SchedulerStateBaseProfile) -> Result<(), Status> {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        match guard.fields().state.lifecycle() {
            Lifecycle::Initial | Lifecycle::Dying | Lifecycle::Dead => Err(Status::BAD_STATE),
            _ => {
                // SAFETY: `guard` holds `self`'s state lock.
                let core_thread = unsafe { self.core_thread_locked(guard.token()) };
                // The profile was already validated by the Profile dispatcher.
                // SAFETY: `core_thread` is a live kernel `Thread` while the state lock is held and
                // the lifecycle is not `Dead`, and this is normal thread context with no spinlock
                // or `ChainLockTransaction` active.
                unsafe { core_thread.set_base_profile(profile) };
                Ok(())
            }
        }
    }

    /// Sets soft CPU affinity for this thread.
    pub fn set_soft_affinity(&self, mask: cpu_mask_t) -> Result<(), Status> {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        match guard.fields().state.lifecycle() {
            Lifecycle::Initial | Lifecycle::Dying | Lifecycle::Dead => Err(Status::BAD_STATE),
            _ => {
                // SAFETY: `guard` holds `self`'s state lock.
                let core_thread = unsafe { self.core_thread_locked(guard.token()) };
                // The mask was already validated by the Profile dispatcher.
                // SAFETY: `core_thread` is a live kernel `Thread` while the state lock is held and
                // the lifecycle is not `Dead`.
                unsafe { core_thread.set_soft_cpu_affinity(mask) };
                Ok(())
            }
        }
    }

    /// Maps internal thread lifecycle + blocked reason to `zx_thread_state_t`.
    fn thread_lifecycle_to_state(lifecycle: Lifecycle, blocked_reason: Blocked) -> u32 {
        match lifecycle {
            Lifecycle::Initial | Lifecycle::Initialized => zx_types::ZX_THREAD_STATE_NEW,
            Lifecycle::Running => {
                // The thread may be "running" but be blocked in a syscall or exception handler.
                match blocked_reason {
                    Blocked::NONE => zx_types::ZX_THREAD_STATE_RUNNING,
                    Blocked::EXCEPTION => zx_types::ZX_THREAD_STATE_BLOCKED_EXCEPTION,
                    Blocked::SLEEPING => zx_types::ZX_THREAD_STATE_BLOCKED_SLEEPING,
                    Blocked::FUTEX => zx_types::ZX_THREAD_STATE_BLOCKED_FUTEX,
                    Blocked::PORT => zx_types::ZX_THREAD_STATE_BLOCKED_PORT,
                    Blocked::CHANNEL => zx_types::ZX_THREAD_STATE_BLOCKED_CHANNEL,
                    Blocked::WAIT_ONE => zx_types::ZX_THREAD_STATE_BLOCKED_WAIT_ONE,
                    Blocked::WAIT_MANY => zx_types::ZX_THREAD_STATE_BLOCKED_WAIT_MANY,
                    Blocked::INTERRUPT => zx_types::ZX_THREAD_STATE_BLOCKED_INTERRUPT,
                    Blocked::PAGER => zx_types::ZX_THREAD_STATE_BLOCKED_PAGER,
                    _ => {
                        debug_assert!(false, "unexpected blocked reason: {}", blocked_reason.0);
                        zx_types::ZX_THREAD_STATE_BLOCKED
                    }
                }
            }
            Lifecycle::Suspended => zx_types::ZX_THREAD_STATE_SUSPENDED,
            Lifecycle::Dying => zx_types::ZX_THREAD_STATE_DYING,
            Lifecycle::Dead => zx_types::ZX_THREAD_STATE_DEAD,
        }
    }

    /// Returns thread info for userspace.
    pub fn get_info_for_userspace(&self) -> zx_info_thread_t {
        self.state().canary.assert();
        let mut info = zx_info_thread_t::default();
        ksync::lock!(let guard = self.state().lock_lock());
        let fields = guard.fields();
        let blocked_reason =
            Blocked(self.state().blocked_reason.load(core::sync::atomic::Ordering::Acquire));
        let lifecycle = fields.state.lifecycle();
        // While suspended inside `wait_for_handle_close()`, `fields.exception` remains populated
        // until the thread resumes and exits the wait, while `on_zero_handles()` signals
        // `response_event` as soon as the handler closes the exception. Preserve
        // `ZX_THREAD_STATE_BLOCKED_EXCEPTION` (and `wait_exception_channel_type`) only while the
        // exception is still active; once closed, report `ZX_THREAD_STATE_SUSPENDED` immediately.
        if lifecycle == Lifecycle::Suspended {
            if fields.exception.as_ref().is_some_and(|e| !e.is_response_event_signaled()) {
                info.state = zx_types::ZX_THREAD_STATE_BLOCKED_EXCEPTION;
                info.wait_exception_channel_type = *fields.exceptionate_type;
            } else {
                info.state = zx_types::ZX_THREAD_STATE_SUSPENDED;
                info.wait_exception_channel_type = zx_types::ZX_EXCEPTION_CHANNEL_TYPE_NONE;
            }
        } else {
            info.state = Self::thread_lifecycle_to_state(lifecycle, blocked_reason);
            info.wait_exception_channel_type = *fields.exceptionate_type;
        }
        // If we've exited then return with the lifecycle and exception type, and keep the
        // cpu_affinity_mask at 0.
        // SAFETY: `guard` holds `self`'s state lock.
        if let Some(core_thread) = unsafe { self.try_core_thread_locked(guard.token()) } {
            // Get CPU affinity. We assume that we can fit the entire mask in the first word
            // of cpu_affinity_mask.
            zr::static_assert!(
                crate::kernel::types::SMP_MAX_CPUS <= core::mem::size_of::<u64>() * 8
            );
            // SAFETY: `core_thread` is non-null and points to a valid kernel Thread.
            let affinity = unsafe { core_thread.get_soft_cpu_affinity() };
            info.cpu_affinity_mask.mask[0] = affinity as u64;
        }
        info
    }

    /// Returns thread CPU stats for userspace.
    pub fn get_stats_for_userspace(&self) -> Result<zx_info_thread_stats_t, Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);
        ksync::lock!(let guard = self.state().lock_lock());
        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread =
            unsafe { self.try_core_thread_locked(guard.token()) }.ok_or(Status::BAD_STATE)?;
        // SAFETY: `core_thread` is non-null and points to a valid kernel Thread, and only `self`'s
        // dispatcher lock (`KMutex`) is held here (no `ChainLockTransaction` or `core_thread`'s
        // lock is held).
        let (runtime, last_scheduled_cpu) = unsafe { core_thread.runtime_and_last_cpu() };
        Ok(zx_info_thread_stats_t {
            total_runtime: runtime.0,
            last_scheduled_cpu,
            ..Default::default()
        })
    }

    /// This is called from Thread as it is exiting, just before it stops for good.
    ///
    /// # Safety
    ///
    /// - `self` must be the currently executing user thread (`self.is_current()`), which is exiting
    ///   and will never reenter userspace or issue another syscall.
    /// - The calling thread must hold no spinlocks or chain locks and be in a valid state to block
    ///   (canceling a pending channel wait may block until an in-flight `signal()` completes).
    /// - Interrupts must be enabled and blocking permitted (`!blocking_disallowed()`), no lock
    ///   conflicting with queued deferred object destructors may be held, and no Rust reference
    ///   (`&` or `&mut`) may alias any active `DeferredDeleteScope` on the calling thread.
    pub unsafe fn exiting_current(&self) {
        debug_assert!(self.is_current());
        self.state().canary.assert();
        ltrace_entry_obj!(self);
        {
            // Set ourselves in the Dying state before calling the Debugger.
            ksync::lock!(let mut guard = self.state().lock_lock());
            // SAFETY: `guard` holds `self`'s state lock.
            unsafe {
                self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dying);
            }
        }

        // If this thread was interrupted during `zx_channel_call` and is exiting before calling
        // `zx_channel_call_finish`, cancel its pending channel wait now while still on the exiting
        // user thread so that `channel_waiter.channel` is `None` before `ThreadDispatcher` is
        // dropped.
        // SAFETY: Per the caller, `self` is the currently exiting user thread (which owns
        // `channel_waiter`), which will never reenter userspace or issue another syscall, and
        // holds no spinlocks or chain locks and is in a valid state to block.
        unsafe {
            self.state().channel_waiter.cancel_pending_wait();
        }

        // Notify a debugger if attached. Do this before marking the thread as
        // dead: the debugger expects to see the thread in the Dying state, it may
        // try to read thread registers. The debugger still has to handle the case
        // where the process is also dying (and thus the thread could transition
        // Dying -> Dead from underneath it), but that's life (or death :-)).
        //
        // Thread exit exceptions don't currently provide an iframe.
        if self.process().debug_exceptionate().has_valid_channel() {
            let context = ArchExceptionContext::default();
            // SAFETY: Per the caller, `self` is the currently exiting user thread in a valid state
            // to block (interrupts enabled, blocking permitted) with no dispatcher lock, thread
            // lock, spinlock, active `ChainLockTransaction`, or lock conflicting with queued
            // deferred object destructors held and no aliasing reference to any active
            // `DeferredDeleteScope`, and `context` has a null `frame` pointer.
            unsafe {
                self.handle_single_shot_exception(
                    self.process().debug_exceptionate(),
                    zx_types::ZX_EXCP_THREAD_EXITING,
                    &context,
                );
            }
        }

        // Mark the thread as dead. Do this before removing the thread from the
        // process because if this is the last thread then the process will be
        // marked dead, and we don't want to have a state where the process is
        // dead but one thread is not.
        {
            // Mark the thread as dead in the thread stats. The thread is technically
            // still running, but from a perspective of user-mode observable thread
            // stats, it is now dead. It is important to do this now, before we remove
            // ourselves from our process's collection. If we are the last thread to
            // leave the collection, user-mode will be signaled and will expect the
            // process to be dead (implying that its thread stats should no longer be
            // increasing). If we have not declared this thread to be dead yet, users
            // could continue to see the thread stats change even though they now
            // consider the process to be dead.
            {
                let _interrupt_disable = crate::arch_rs::InterruptDisableGuard::new();
                self.update_runtime_stats(ThreadStateKind::Death);
            }
            ksync::lock!(let mut guard = self.state().lock_lock());
            // put ourselves into the dead state
            // Then obtain the core thread lock and reset our core thread pointer.
            // SAFETY: `guard` holds `self`'s state lock, and `core_thread` is still non-null
            // because this thread is exiting for the first time.
            unsafe {
                self.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dead);
                self.reset_core_thread_locked(guard.token());
            }
        }

        // Drop our exception channel endpoint so any userspace listener gets the PEER_CLOSED
        // signal.
        self.exceptionate().shutdown();
        // remove ourselves from our parent process's view
        // SAFETY: `self` is the current thread, so it was added to its process's thread list by
        // `add_initialized_thread` before it started running, and this is the only place a
        // thread is removed from that list, which it reaches exactly once as it exits.
        unsafe { self.process().remove_thread(self) };
        ltrace_exit_obj!(self);
    }

    /// Sets the thread's name.
    ///
    /// Returns `ZX_ERR_BAD_STATE` if the core thread has already been cleared.
    // Not inlined: acquiring the thread lock and emitting ktrace metadata would otherwise inline
    // into `Dispatcher::set_name` on every object type.
    #[inline(never)]
    pub fn set_name(&self, name: &[u8]) -> Result<(), Status> {
        self.state().canary.assert();
        ksync::lock!(let guard = self.state().lock_lock());
        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread =
            unsafe { self.try_core_thread_locked(guard.token()) }.ok_or(Status::BAD_STATE)?;
        // SAFETY: `core_thread` is the live kernel thread backing this dispatcher.
        unsafe { core_thread.set_name(name) };
        let process = &self.state().process;
        crate::ktrace::kernel_object!(
            "kernel:meta",
            self.get_koid(),
            ZX_OBJ_TYPE_THREAD,
            // SAFETY: `core_thread` is the live kernel thread backing this dispatcher.
            unsafe { core_thread.name() }.as_bytes(),
            "process" => crate::ktrace::Koid(process.get_koid()),
            "job" => crate::ktrace::Koid(process.job().get_koid()),
        );
        Ok(())
    }

    /// Gets the thread's debug name into `out_name`.
    ///
    /// Copies the thread's NUL-terminated debug name into `out_name`, which is first zeroed up
    /// to `ZX_MAX_NAME_LEN`. Returns `ZX_ERR_BAD_STATE` if the core thread has already been
    /// cleared.
    // Not inlined: acquiring the thread lock would otherwise inline into `Dispatcher::get_name` on
    // every object type.
    #[inline(never)]
    pub fn get_name(&self, out_name: &mut [u8; zx_types::ZX_MAX_NAME_LEN]) -> Result<(), Status> {
        self.state().canary.assert();
        *out_name = [0; zx_types::ZX_MAX_NAME_LEN];
        ksync::lock!(let guard = self.state().lock_lock());
        // SAFETY: `guard` holds `self`'s state lock.
        let core_thread =
            unsafe { self.try_core_thread_locked(guard.token()) }.ok_or(Status::BAD_STATE)?;
        // SAFETY: `core_thread` is the live kernel thread backing this dispatcher.
        let name = unsafe { core_thread.name() };
        let bytes = name.as_bytes();
        out_name[..bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// Updates the runtime stats for this thread/process.
    ///
    /// This is called by Scheduler to update the runtime stats of the thread as it changes
    /// thread state (e.g. on context switches or scheduling state changes to account for time
    /// spent in each state).
    ///
    /// Must be called with interrupts disabled.
    pub fn update_runtime_stats(&self, new_state: ThreadStateKind) {
        self.state().canary.assert();
        debug_assert!(ints_disabled());
        self.state().runtime_stats.update(new_state, ThreadRuntimeStats::NO_IRQ_SAVE);
    }

    /// Updates time spent handling page faults. This is called by the VM during page fault
    /// handling.
    pub fn add_page_fault_ticks(&self, ticks: zx_duration_mono_ticks_t) {
        self.state().canary.assert();
        self.state().runtime_stats.add_page_fault_ticks(ticks);
    }

    /// Updates time spent contended on locks. This is called by lock implementations.
    pub fn add_lock_contention_ticks(&self, ticks: zx_duration_mono_ticks_t) {
        self.state().canary.assert();
        self.state().runtime_stats.add_lock_contention_ticks(ticks);
    }

    /// Executes a closure with a reference to the current user thread's `ThreadDispatcher`.
    ///
    /// # Panics
    ///
    /// Panics if the calling thread is a kernel thread, which has no `ThreadDispatcher`. Every
    /// caller sets or restores the blocked reason of a user thread blocking in a syscall or
    /// exception, where that already holds.
    #[inline]
    pub fn with_current<R>(f: impl FnOnce(&ThreadDispatcher) -> R) -> R {
        // SAFETY: `current_user_thread` returns the current thread's `user_thread`, or null
        // (checked below) when executing on a kernel-only thread.
        let thread = unsafe { crate::kernel::thread::current_user_thread() };
        let thread = core::ptr::NonNull::new(thread)
            .expect("ThreadDispatcher::with_current called on a non-user thread");
        // SAFETY: `thread` is non-null, so the calling thread is a user thread and `thread`
        // points to its live `ThreadDispatcher`, which outlives this call because the thread is
        // running inside it.
        f(unsafe { thread.as_ref() })
    }

    /// Sets the blocked reason of the current thread and returns the previous one.
    #[inline]
    pub fn set_blocked_reason(reason: Blocked) -> Blocked {
        Self::with_current(|current| {
            // Only the current thread ever writes its own `blocked_reason`; other threads only
            // read it (`get_info_for_userspace`), so a separate load and store suffices and no
            // read-modify-write is needed.
            let blocked_reason = &current.state().blocked_reason;
            let prev = Blocked(blocked_reason.load(core::sync::atomic::Ordering::Acquire));
            blocked_reason.store(reason.0, core::sync::atomic::Ordering::Release);
            prev
        })
    }

    /// Assuming the thread is stopped waiting for an exception response, returns the exception
    /// report, or `Err(Status::BAD_STATE)` if not in an exception.
    pub fn get_exception_report(&self) -> Result<zx_exception_report_t, Status> {
        self.state().canary.assert();
        ltrace_entry_obj!(self);

        ksync::lock!(let guard = self.state().lock_lock());
        // While suspended inside `wait_for_handle_close()`, `fields.exception` remains populated
        // until the thread resumes, even after the handler closes the exception handle
        // (`on_zero_handles()` signals `response_event`). Treat a signaled exception as closed so
        // `ZX_INFO_THREAD_EXCEPTION_REPORT` returns `BAD_STATE` consistently with
        // `get_info_for_userspace()`.
        if let Some(exception) = guard.fields().exception.as_ref()
            && !exception.is_response_event_signaled()
        {
            // We always leave exception handling before the report gets wiped
            // so this must succeed.
            let report = exception.fill_report();
            debug_assert!(report.is_some());
            report.ok_or(Status::BAD_STATE)
        } else {
            Err(Status::BAD_STATE)
        }
    }

    /// Sends an exception over the exception channel and blocks for a response.
    ///
    /// # Safety
    ///
    /// * `self` must be the currently executing user thread (`self.is_current()`), running inside
    ///   [`with_exception_context`] with user register state saved.
    /// * Interrupts must be enabled, blocking permitted, and no dispatcher lock, thread lock,
    ///   spinlock, or active `ChainLockTransaction` held.
    /// * No lock conflicting with queued deferred object destructors is held, and no Rust
    ///   reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling thread.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not the currently executing user thread.
    pub(super) unsafe fn handle_exception(
        &self,
        exceptionate: &Exceptionate,
        exception: &RefPtr<ExceptionDispatcher>,
    ) -> ExceptionDelivery {
        self.state().canary.assert();
        ltrace_entry_obj!(self);
        debug_assert!(self.is_current());

        if !exceptionate.has_channel() {
            return ExceptionDelivery::NoHandler;
        }

        // Mark as blocked before sending the exception, otherwise a handler could
        // potentially query our state before we've marked ourself blocked.
        let _by = AutoBlocked::new(Blocked::EXCEPTION);

        {
            ksync::lock!(let mut guard = self.state().lock_lock());

            // We send the exception while locked so that if it succeeds we can
            // atomically update our state.
            if let Err(status) = exceptionate.send_exception(exception) {
                return match status {
                    Status::NEXT => ExceptionDelivery::NoHandler,
                    status => ExceptionDelivery::DeliveryFailed(status),
                };
            }

            // This state is needed by `get_info_for_userspace()`.
            // SAFETY: `guard` holds `self`'s state lock.
            unsafe {
                self.set_exception_dispatcher_locked(
                    guard.as_mut().token_mut(),
                    exception.clone(),
                    exceptionate.type_(),
                );
            }
        }

        ltracef!("blocking on exception response\n");

        // SAFETY: Forwarded from this function's `# Safety` contract.
        let mut response = unsafe { exception.wait_for_handle_close() };

        ltracef!("received exception response {:?}\n", response);

        ksync::lock!(let mut guard = self.state().lock_lock());

        // If both the thread was killed and the exception was resumed before we
        // started waiting, the exception resume status (ZX_OK) might be returned,
        // but we want thread kill to always take priority and stop exception
        // handling immediately.
        //
        // Note that this logic will always trigger for ZX_EXCP_THREAD_EXITING
        // whether the thread was killed or is exiting normally, but that's fine
        // because that exception only ever goes to a single handler so we ignore
        // the handler return value anyway.
        // SAFETY: `guard` holds `self`'s state lock.
        if unsafe { self.clear_exception_locked(guard.as_mut().token_mut()) } {
            response = ExceptionResponse::ThreadKilled;
        }

        ExceptionDelivery::Delivered(response)
    }

    /// Similar to [`Self::handle_exception`], but for single-shot exceptions which are sent to at
    /// most one handler (e.g. `ZX_EXCP_THREAD_STARTING`).
    ///
    /// The main difference is that this takes `exception_type` and `arch_context` rather than a
    /// full exception object, and internally sets up the required state and creates the exception
    /// object.
    ///
    /// Returns `true` if the exception was sent.
    ///
    /// # Safety
    ///
    /// * `self` must be the currently executing user thread (`self.is_current()`), with interrupts
    ///   enabled and blocking permitted.
    /// * `self`'s dispatcher lock (`state().lock`) must not be held (`TA_EXCL(get_lock())`), nor
    ///   any thread lock, spinlock, or active `ChainLockTransaction`.
    /// * `arch_context` must describe the current thread, and if `arch_context.frame` is non-null,
    ///   it must point to a valid, initialized, writable `Iframe` for the duration of the call
    ///   without conflicting Rust references.
    /// * Interrupts must be enabled and blocking permitted (`!blocking_disallowed()`), no lock
    ///   conflicting with queued deferred object destructors may be held, and no Rust reference
    ///   (`&` or `&mut`) may alias any active `DeferredDeleteScope` on the calling thread.
    pub(super) unsafe fn handle_single_shot_exception(
        &self,
        exceptionate: &Exceptionate,
        exception_type: zx_excp_type_t,
        arch_context: &ArchExceptionContext,
    ) -> bool {
        self.state().canary.assert();
        ltrace_entry_obj!(self);
        debug_assert!(self.is_current());

        // Do a quick check for valid channel first. It's still possible that the
        // channel will become invalid immediately after this check, but that will
        // be caught when we try to send the exception. This is just an
        // optimization to avoid unnecessary setup/teardown in the common case.
        if !exceptionate.has_valid_channel() {
            return false;
        }

        // SAFETY: Caller guarantees any non-null `arch_context.frame` points to a valid `Iframe`.
        let report =
            unsafe { ExceptionDispatcher::build_arch_report(exception_type, arch_context) };

        // SAFETY: `report` and `arch_context` outlive `_cleanup` below, which calls
        // `exception.clear()` on all exit paths before `report` goes out of scope.
        let Some(exception) = (unsafe {
            ExceptionDispatcher::create(
                RefPtr::from_ref(self),
                exception_type,
                &report,
                core::ptr::from_ref(arch_context),
            )
        }) else {
            core::hint::cold_path();
            kprintln!(
                "KERN: failed to allocate memory for exception type {:u} in thread {:u}.{:u}",
                exception_type,
                self.process().get_koid(),
                self.get_koid()
            );
            return false;
        };

        // The handler may take arbitrarily long to respond, so destroy whatever is queued for
        // deferred destruction before sending it the exception (for example a peer-closed
        // exception channel endpoint dropped by an earlier single-shot notification), rather than
        // holding it, and the side effects of its destructor, across the wait.
        // SAFETY: Caller guarantees `self` is the current user thread in blockable thread context
        // (`!blocking_disallowed()`) with interrupts enabled, no dispatcher lock, thread lock,
        // spinlock, active `ChainLockTransaction`, or lock conflicting with queued object
        // destructors held, and no aliasing Rust reference to any active `DeferredDeleteScope`.
        unsafe { crate::kernel::deferred_deleter::drain_current() };

        // We're about to handle the exception (`handle_exception`). Install `arch_context` on the
        // current thread to make its user register state available to debuggers and exception
        // handlers while the thread is "in exception".
        // SAFETY: Caller guarantees `self` is the current user thread, `arch_context` (and any
        // non-null `arch_context.frame`) is valid without conflicting references, and no
        // dispatcher lock, thread lock, spinlock, or active `ChainLockTransaction` is held.
        unsafe {
            with_exception_context(arch_context, || {
                let _cleanup = zr::defer(|| exception.clear());
                self.handle_exception(exceptionate, &exception).was_delivered()
            })
        }
    }

    /// Schedules delivery of a `ZX_EXCP_USER` exception to job debuggers on syscall exit.
    ///
    /// Delivery is deferred to `process_pending_signals_slow()` so that general-purpose registers
    /// are available both while blocked in the exception and across any trailing suspension.
    ///
    /// # Errors
    ///
    /// * [`Status::INVALID_ARGS`]: If `options != ZX_EXCEPTION_TARGET_JOB_DEBUGGER` or
    ///   `exception_type != ZX_EXCP_USER`.
    ///
    /// # Panics
    ///
    /// Panics if called on a non-user thread or while holding `state().lock`.
    pub fn raise_user_exception(
        options: u32,
        exception_type: zx_excp_type_t,
        user_context: &zx_exception_context_t,
    ) -> Result<(), Status> {
        if options != ZX_EXCEPTION_TARGET_JOB_DEBUGGER || exception_type != ZX_EXCP_USER {
            return Err(Status::INVALID_ARGS);
        }

        Self::with_current(|thread| {
            {
                ksync::lock!(let mut guard = thread.state().lock_lock());
                let fields = guard.as_mut().fields_mut();
                *fields.user_exception_synth_code = user_context.synth_code;
                *fields.user_exception_synth_data = user_context.synth_data;
            }
            crate::kernel::thread::signal_user_exception();
        });
        Ok(())
    }

    /// Delivers the pending `ZX_EXCP_USER` exception recorded by [`Self::raise_user_exception`] to
    /// attached job debuggers.
    ///
    /// # Safety
    ///
    /// * `self` must be the currently executing user thread (`self.is_current()`), with interrupts
    ///   enabled, blocking permitted, and no dispatcher lock, thread lock, spinlock, active
    ///   `ChainLockTransaction`, or lock conflicting with queued deferred object destructors held.
    /// * The caller must have already installed `suspended_general_regs` on the current `Thread`
    ///   for the duration of the call.
    /// * No Rust reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling
    ///   thread.
    pub unsafe fn dispatch_user_exception_on_job_debugger(&self) {
        self.state().canary.assert();
        ltrace_entry_obj!(self);
        debug_assert!(self.is_current());

        let (synth_code, synth_data) = {
            ksync::lock!(let guard = self.state().lock_lock());
            let fields = guard.fields();
            (*fields.user_exception_synth_code, *fields.user_exception_synth_data)
        };
        let context = ArchExceptionContext {
            user_synth_code: synth_code,
            user_synth_data: synth_data,
            ..ArchExceptionContext::default()
        };

        // SAFETY: Caller guarantees `self` is the current user thread, interrupts are enabled,
        // blocking is permitted, no locks or `ChainLockTransaction` are held, no Rust reference
        // aliases any active `DeferredDeleteScope`, and `suspended_general_regs` is already
        // installed (`context.frame` is null so `arch_install_exception_context` preserves it).
        unsafe {
            self.process().on_user_exception_for_job_debugger(self, &context);
        }
    }

    /// Returns the thread's `Exceptionate`.
    #[inline]
    pub fn exceptionate(&self) -> &Exceptionate {
        self.assert_canary();
        &self.state().exceptionate
    }

    /// Fetches a consistent snapshot of the runtime stats, compensated for unaccumulated runtime
    /// in the ready or running state.
    pub fn get_compensated_task_runtime_stats(&self) -> TaskRuntimeStats {
        self.state().canary.assert();
        self.state().runtime_stats.get_compensated_task_runtime_stats()
    }
}

/// Lock class tag for a [`ThreadDispatcher`]'s state lock (`ThreadDispatcherState::lock`).
///
/// A [`LockToken`] of this class proves that *some* `ThreadDispatcher`'s state lock is held by
/// the current thread. Because a `LockToken` is per lock class rather than per lock instance, it
/// does not prove *which* `ThreadDispatcher`'s lock is held; methods taking such a token remain
/// `unsafe` and require the caller to guarantee that the token came from the lock of the instance
/// being operated on.
pub type ThreadDispatcherLockClass = ThreadDispatcherStateLockClass;

/// Optional RAII guard for a [`ThreadDispatcher`]'s critical mutex, which may hold no lock when
/// constructed with `None`.
pub struct NullableThreadDispatcherGuard<'a> {
    thread: Option<&'a ThreadDispatcher>,
    should_clear: bool,
    /// Prevents sending or sharing this guard across threads: `CriticalMutexPolicy::release`
    /// must run on the acquiring thread.
    _not_send_sync: core::marker::PhantomData<*mut ()>,
}

impl<'a> NullableThreadDispatcherGuard<'a> {
    /// Acquires `thread`'s dispatcher lock if `thread` is `Some`.
    ///
    /// # Safety
    ///
    /// If `thread` is `Some`, the calling thread must not already hold `thread`'s dispatcher
    /// lock (`ThreadDispatcherState::lock`) and must be in a thread context where blocking on
    /// a kernel critical mutex is permitted.
    #[inline]
    pub(super) unsafe fn new(thread: Option<&'a ThreadDispatcher>) -> Self {
        let mut should_clear = false;
        if let Some(t) = thread {
            // SAFETY: `t.state().lock` is an initialized `TrackedCriticalMutex`, and the caller
            // guarantees the calling thread does not already hold it and is in a blockable thread
            // context. `NullableThreadDispatcherGuard` is `!Send + !Sync` and releases the lock
            // on this thread in `release()` / `Drop`.
            unsafe {
                <CriticalMutexPolicy as LockPolicy<Mutex>>::acquire(
                    t.state().lock.raw_mutex(),
                    &mut should_clear,
                    (),
                );
            }
        }
        Self { thread, should_clear, _not_send_sync: core::marker::PhantomData }
    }

    /// Returns a [`LockToken`] proving that the guarded thread's dispatcher lock is held, or
    /// `None` if this guard does not currently hold a lock (it was created with `None` or has
    /// been released).
    ///
    /// The token borrows `self`, so the guard cannot be released while the token is alive. Note
    /// that the token only identifies the lock class; callers passing it to `unsafe` methods on a
    /// [`ThreadDispatcher`] must ensure that the `ThreadDispatcher` is the one this guard was
    /// created for.
    #[inline]
    pub fn token(&self) -> Option<LockToken<'_, ThreadDispatcherLockClass>> {
        // SAFETY: `self.thread` is `Some` exactly when `Self::new` acquired that thread's
        // dispatcher lock and it has not yet been released by `Self::release`. The returned token
        // borrows `self`, so it cannot outlive the lock hold (`release` needs `&mut self`).
        self.thread.map(|_| unsafe { LockToken::new() })
    }

    /// Releases the dispatcher lock early if currently held.
    #[inline]
    pub fn release(&mut self) {
        if let Some(t) = self.thread.take() {
            // SAFETY: `t.state().lock` was acquired by `Self::new` on this thread (this guard is
            // `!Send + !Sync`) with `self.should_clear` and has not yet been released.
            unsafe {
                <CriticalMutexPolicy as LockPolicy<Mutex>>::release(
                    t.state().lock.raw_mutex(),
                    &mut self.should_clear,
                );
            }
        }
    }
}

impl Drop for NullableThreadDispatcherGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.release();
    }
}

/// RAII observation of a [`ThreadDispatcher`]'s `core_thread` under
/// [`ThreadDispatcherState::core_thread_lock`].
pub struct CoreThreadObservation {
    core_thread: *mut Thread,
    lock: *const SpinLock,
}

impl Default for CoreThreadObservation {
    #[inline]
    fn default() -> Self {
        Self { core_thread: core::ptr::null_mut(), lock: core::ptr::null() }
    }
}

impl CoreThreadObservation {
    /// Acquires `lock` and records `core_thread` if `core_thread` is non-null.
    ///
    /// # Safety
    ///
    /// - Interrupts must already be disabled on the calling CPU, must remain disabled on the
    ///   calling CPU until this `CoreThreadObservation` is released or dropped, and the calling
    ///   CPU must not already hold `*lock`.
    /// - `*lock` must remain alive and pinned until this `CoreThreadObservation` is released or
    ///   dropped.
    /// - If `core_thread` is non-null, it must point to the valid kernel `Thread` protected by
    ///   `*lock`.
    #[inline]
    unsafe fn acquire(core_thread: *mut Thread, lock: *const SpinLock) -> Self {
        if core_thread.is_null() {
            return Self::default();
        }
        debug_assert!(!lock.is_null());
        // SAFETY: Caller guarantees interrupts are disabled on this CPU (and remain disabled
        // until release/drop), `*lock` is valid and unheld on this CPU, and `*lock` outlives
        // this observation until `release()` / `Drop`.
        unsafe { (*lock).acquire() };
        Self { core_thread, lock }
    }

    /// Returns the observed [`ThreadPtr`], if any.
    #[inline]
    pub fn core_thread(&self) -> Option<ThreadPtr> {
        // SAFETY: `self.core_thread` is either null or a valid `Thread*` observed under
        // `core_thread_lock`.
        unsafe { ThreadPtr::from_raw(self.core_thread) }
    }

    /// Releases `core_thread_lock` if an observation is active.
    #[inline]
    pub fn release(&mut self) {
        if !self.core_thread.is_null() {
            debug_assert!(!self.lock.is_null());
            // SAFETY: `self.lock` was acquired in `Self::acquire` on this CPU, has not been
            // released yet, and remains valid while interrupts remain disabled on the calling CPU
            // per `Self::acquire`'s `# Safety` contract.
            unsafe {
                let lock = &*self.lock;
                lock.assert_held();
                lock.release();
            }
            self.core_thread = core::ptr::null_mut();
            self.lock = core::ptr::null();
        } else {
            debug_assert!(self.lock.is_null());
        }
    }
}

impl Drop for CoreThreadObservation {
    #[inline]
    fn drop(&mut self) {
        self.release();
    }
}

/// When in a blocking syscall, or blocked in an exception, the blocking reason.
/// There is one of these for each syscall marked "blocking".
/// See `//zircon/vdso`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Blocked(u32);

impl Blocked {
    /// Not blocked.
    pub const NONE: Self = Self(0);
    /// The thread is blocked in an exception.
    pub const EXCEPTION: Self = Self(1);
    /// The thread is sleeping (`zx_nanosleep`).
    pub const SLEEPING: Self = Self(2);
    /// `zx_futex_wait`.
    pub const FUTEX: Self = Self(3);
    /// `zx_port_wait`.
    pub const PORT: Self = Self(4);
    /// `zx_channel_call`.
    pub const CHANNEL: Self = Self(5);
    /// `zx_object_wait_one`.
    pub const WAIT_ONE: Self = Self(6);
    /// `zx_object_wait_many`.
    pub const WAIT_MANY: Self = Self(7);
    /// `zx_interrupt_wait`.
    pub const INTERRUPT: Self = Self(8);
    /// Pager.
    pub const PAGER: Self = Self(9);
}

/// RAII helper that sets the current thread's `blocked_reason` and restores it on drop.
pub struct AutoBlocked {
    prev_reason: Blocked,
}

impl AutoBlocked {
    /// Sets the blocked reason on the current thread.
    #[inline]
    pub fn new(reason: Blocked) -> Self {
        debug_assert!(reason != Blocked::NONE);
        let prev_reason = ThreadDispatcher::set_blocked_reason(reason);
        Self { prev_reason }
    }
}

impl Drop for AutoBlocked {
    #[inline]
    fn drop(&mut self) {
        ThreadDispatcher::set_blocked_reason(self.prev_reason);
    }
}

zr::static_assert!(core::mem::size_of::<Blocked>() == 4);
zr::static_assert!(core::mem::align_of::<Blocked>() == 4);

/// Low-level LK entry point for a userspace thread.
extern "C" fn thread_start_routine(arg: *mut c_void) -> i32 {
    ltrace_entry!();

    // SAFETY: `arg` is the `ThreadDispatcher` pointer handed to `create_with_profile`, and the
    // core thread retains a `RefPtr<ThreadDispatcher>` via `set_usermode_thread` for its lifetime.
    let t = unsafe { &*arg.cast::<ThreadDispatcher>() };

    // SAFETY: `user_entry` and `is_initial_thread` were written in `make_runnable` before
    // `core_thread.resume()` started this thread and are never mutated again.
    let (user_entry, is_initial_thread) =
        unsafe { (&*t.state().user_entry.get(), *t.state().is_initial_thread.get()) };

    // IWBN to dump the values just before calling `arch_enter_uspace()` but at that point they're
    // in `iframe` and may have been modified by the debugger user, and fetching them out of the
    // iframe will require architecture-specific code. Instead just print them here. This is just
    // for tracing which is generally off, and the only time the values will have changed is if a
    // debugger user changes them. KISS.
    ltracef!(
        "arch_enter_uspace SP: {:#x} PC: {:#x}, ARG1: {:#x}, ARG2: {:#x}\n",
        user_entry.sp,
        user_entry.pc,
        user_entry.arg1,
        user_entry.arg2
    );

    // Initialize an iframe for entry into userspace.
    // We need all registers accessible from the ZX_EXCP_THREAD_STARTING exception handler (the
    // debugger wants the thread to look as if the thread is at the first instruction). For
    // architectural exceptions the general regs are left in the iframe for speed and simplicity.
    // To keep things simple we use the same scheme.
    let mut iframe = MaybeUninit::<Iframe>::uninit();
    // SAFETY: `user_entry` was validated in `make_runnable` and `iframe` points to valid stack
    // storage for `Iframe`.
    unsafe { arch_prepare_uspace(user_entry, iframe.as_mut_ptr()) };

    let context = ArchExceptionContext {
        frame: iframe.as_mut_ptr().cast(),
        ..ArchExceptionContext::default()
    };

    {
        // This function enters userspace without unwinding, so bound the scope with a block:
        // objects dropped while notifying debuggers are destroyed, and the scope is detached, at
        // the closing brace while interrupts are still enabled.
        let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
        // SAFETY: `delete_scope` is a fresh stack slot not active on any thread, this thread is
        // an initialized running user thread with interrupts enabled, blocking permitted, and no
        // locks held, and `_delete_guard` is dropped at the end of this block before
        // `delete_scope` goes out of scope and before `disable_ints()`.
        let _delete_guard = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };

        let process = t.process();

        // Notify job debugger if attached.
        if is_initial_thread {
            // SAFETY: `t` belongs to `process`, is the current user thread, interrupts are
            // enabled, blocking is permitted, no locks are held, `context.frame` points to our
            // live initialized `iframe`, and no Rust reference aliases `delete_scope`.
            unsafe {
                process.on_process_start_for_job_debugger(t, &context);
            }
        }

        // Notify debugger if attached.
        // SAFETY: Same as above.
        unsafe {
            t.handle_single_shot_exception(
                process.debug_exceptionate(),
                ZX_EXCP_THREAD_STARTING,
                &context,
            );
        }
    }

    disable_ints();
    // SAFETY: `t` is the running current user thread, interrupts are disabled, `iframe` is a
    // live, initialized, writable `Iframe` on this thread's kernel stack with no conflicting Rust
    // references, blocking is permitted, no locks or `ChainLockTransaction` are held, and
    // `_delete_guard` detached the `DeferredDeleteScope` above.
    unsafe {
        process_pending_signals(GeneralRegsSource::Iframe, iframe.as_mut_ptr().cast());
    }

    // Switch to user mode and start the process.
    // SAFETY: Interrupts are disabled, `iframe` was initialized by `arch_prepare_uspace` and
    // updated by any debugger/signal handlers, and no locks are held.
    unsafe { arch_enter_uspace(iframe.as_ptr()) }
}

/// In-tree kernel unit tests for `ThreadDispatcher`.
#[cfg(ktest)]
#[unittest::suite(name = "thread_dispatcher")]
mod tests {
    use super::super::channel_dispatcher::ChannelDispatcher;
    use super::super::dispatcher::Dispatcher;
    use super::super::exception_dispatcher::ExceptionDispatcher;
    use super::super::handle::HandleOwner;
    use super::super::job_dispatcher::JobDispatcher;
    use super::super::message_packet::MessagePacket;
    use super::super::process_dispatcher::ProcessDispatcher;
    use super::super::signal_observer::CallbackSignalObserver;
    use super::super::singleton::get_root_job_dispatcher;
    use super::super::wait_signal_observer::WaitSignalObserver;
    use super::{Blocked, Lifecycle, ThreadDispatcher};
    use crate::arch_rs::{ArchExceptionContext, InterruptDisableGuard, UserEntryState};
    use crate::kernel::event::Event;
    use crate::kernel::scheduler_state::{DEFAULT_PRIORITY, SchedulerStateBaseProfile};
    use crate::kernel::task_runtime_stats::TaskRuntimeStats;
    use crate::kernel::thread::{Interruptible, Thread};
    use crate::platform_rs::timer::{DurationMono, current_mono_time};
    use crate::user_copy::{UserInPtr, UserOutPtr};
    use crate::user_memory::UserMemory;
    use core::cell::Cell;
    use core::ffi::c_void;
    use core::pin::Pin;
    use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
    use fbl::{DoublyLinkedList, DoublyLinkedListContainable, RefPtr};
    use object_constants_rs as object_constants;
    use unittest::{assert_ok, expect_eq, expect_ok, expect_true, unwrap_ok, unwrap_some};
    use zerocopy::FromZeros;
    use zx_status::Status;
    use zx_types::{zx_info_task_runtime_t, zx_signals_t};

    /// Tests creating and destroying a thread without initializing it.
    #[test]
    fn test_create_destroy_thread_no_init() {
        let (job, _job_rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()), "job created");

        let (process, _process_rights, _vmar, _vmar_rights) = unwrap_ok!(
            ProcessDispatcher::create(job.dispatcher().clone(), b"k-ut-p0", 0),
            "process created"
        );

        let (thread, rights) = unwrap_ok!(
            ThreadDispatcher::create(process.dispatcher().clone(), 0, b"k-ut-t0"),
            "thread created"
        );
        expect_eq!(rights, ThreadDispatcher::default_rights());
        expect_eq!(thread.dispatcher().get_related_koid(), process.dispatcher().get_koid());
        expect_eq!(thread.dispatcher().process().get_koid(), process.dispatcher().get_koid());
        expect_eq!(thread.dispatcher().get_type(), zx_types::ZX_OBJ_TYPE_THREAD);
        expect_eq!(thread.dispatcher().is_current(), false);

        // Verify error paths when thread is in Initial state.
        expect_true!(
            thread
                .dispatcher()
                .set_base_profile(&SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, false))
                == Err(Status::BAD_STATE)
        );
        expect_true!(thread.dispatcher().set_soft_affinity(1) == Err(Status::BAD_STATE));

        thread.dispatcher().assert_canary();
    }

    /// Tests creating, initializing, and destroying a thread.
    #[test]
    fn test_create_init_destroy_thread() {
        let (job, _job_rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()), "job created");

        let (process, _process_rights, _vmar, _vmar_rights) = unwrap_ok!(
            ProcessDispatcher::create(job.dispatcher().clone(), b"k-ut-p1", 0),
            "process created"
        );

        let (thread, rights) = unwrap_ok!(
            ThreadDispatcher::create(process.dispatcher().clone(), 0, b"k-ut-t1"),
            "thread created"
        );
        expect_eq!(rights, ThreadDispatcher::default_rights());

        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread.dispatcher().initialize() }, "thread init");
        expect_eq!(thread.dispatcher().has_started(), false);
        expect_eq!(thread.dispatcher().is_dying_or_dead(), false);

        // Verify base profile setting.
        expect_ok!(
            thread
                .dispatcher()
                .set_base_profile(&SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, false))
        );

        // Verify userspace info on an initialized thread.
        let info = thread.dispatcher().get_info_for_userspace();
        expect_eq!(info.state, zx_types::ZX_THREAD_STATE_NEW);

        // Verify soft affinity setting.
        expect_ok!(thread.dispatcher().set_soft_affinity(1));
        let info_with_affinity = thread.dispatcher().get_info_for_userspace();
        expect_eq!(info_with_affinity.cpu_affinity_mask.mask[0], 1);

        // Verify that page fault and lock contention ticks are accumulated into the runtime
        // stats; the thread has never run, so its cpu and queue ticks stay at zero.
        let initial_ticks = thread.dispatcher().get_compensated_task_runtime_stats();
        expect_true!(initial_ticks == TaskRuntimeStats::default());
        thread.dispatcher().add_page_fault_ticks(1000);
        thread.dispatcher().add_lock_contention_ticks(2000);
        let tick_stats = thread.dispatcher().get_compensated_task_runtime_stats();
        expect_eq!(tick_stats.cpu_ticks, 0);
        expect_eq!(tick_stats.queue_ticks, 0);
        expect_eq!(tick_stats.page_fault_ticks, 1000);
        expect_eq!(tick_stats.lock_contention_ticks, 2000);
        let runtime_stats: zx_info_task_runtime_t =
            thread.dispatcher().get_compensated_task_runtime_stats().into();
        expect_eq!(runtime_stats.cpu_time, 0);
        expect_true!(runtime_stats.page_fault_time > 0);
        expect_true!(runtime_stats.lock_contention_time > 0);
        expect_true!(runtime_stats.lock_contention_time > runtime_stats.page_fault_time);

        // Verify stats for userspace query.
        let stats = thread.dispatcher().get_stats_for_userspace();
        expect_true!(stats.is_ok());

        // Verify that a thread that was never added to its process is not linked into the
        // process thread list.
        expect_true!(!thread.dispatcher().get_node().in_container());

        thread.dispatcher().assert_canary();
    }

    /// Size of the synthetic state topic used to exercise `read_state_generic` and
    /// `write_state_generic`.
    const FAKE_STATE_SIZE: usize = 64;

    /// The `Thread` most recently passed to `fake_get_state`.
    static FAKE_GET_STATE_THREAD: AtomicPtr<Thread> = AtomicPtr::new(core::ptr::null_mut());

    /// The `Thread` most recently passed to `fake_set_state`.
    static FAKE_SET_STATE_THREAD: AtomicPtr<Thread> = AtomicPtr::new(core::ptr::null_mut());

    /// Last byte buffer written through `fake_set_state`.
    static FAKE_SET_STATE_MATCHED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    /// Returns the byte `fake_get_state` writes at `index`.
    const fn fake_state_byte(index: usize) -> u8 {
        (index as u8) ^ 0xA5
    }

    /// Returns the byte `test_read_write_state_generic` stages in user memory at `index`.
    const fn fake_written_byte(index: usize) -> u8 {
        (index as u8).wrapping_mul(3) ^ 0x5C
    }

    /// Getter for the synthetic topic: records `thread` and fills `out` with `fake_state_byte`.
    fn fake_get_state(thread: *mut Thread, out: &mut [u8; FAKE_STATE_SIZE]) -> Result<(), Status> {
        FAKE_GET_STATE_THREAD.store(thread, Ordering::Relaxed);
        for (index, byte) in out.iter_mut().enumerate() {
            *byte = fake_state_byte(index);
        }
        Ok(())
    }

    /// Getter that fails without modifying `out`.
    fn fake_get_state_fail(
        _thread: *mut Thread,
        _out: &mut [u8; FAKE_STATE_SIZE],
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Setter for the synthetic topic: records `thread` and checks `in_` against
    /// `fake_written_byte`.
    fn fake_set_state(thread: *mut Thread, in_: &[u8]) -> Result<(), Status> {
        FAKE_SET_STATE_THREAD.store(thread, Ordering::Relaxed);
        let matched = in_.len() == FAKE_STATE_SIZE
            && in_.iter().enumerate().all(|(index, &byte)| byte == fake_written_byte(index));
        FAKE_SET_STATE_MATCHED.store(matched, Ordering::Relaxed);
        Ok(())
    }

    /// Setter that fails without modifying thread state.
    fn fake_set_state_fail(_thread: *mut Thread, _in: &[u8]) -> Result<(), Status> {
        Err(Status::INVALID_ARGS)
    }

    /// Tests register state topic size boundaries, SVE gating, and unknown topic rejection.
    #[test]
    fn test_thread_read_write_state_topics() {
        let (job, _job_rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()), "job created");
        let (process, _process_rights, _vmar, _vmar_rights) = unwrap_ok!(
            ProcessDispatcher::create(job.dispatcher().clone(), b"k-ut-p5", 0),
            "process created"
        );
        let (thread, _rights) = unwrap_ok!(
            ThreadDispatcher::create(process.dispatcher().clone(), 0, b"k-ut-t5"),
            "thread created"
        );
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread.dispatcher().initialize() }, "thread init");

        let topics: [(u32, usize); 5] = [
            (zx_types::ZX_THREAD_STATE_GENERAL_REGS, object_constants::kThreadStateGeneralRegsSize),
            (zx_types::ZX_THREAD_STATE_FP_REGS, object_constants::kThreadStateFpRegsSize),
            (zx_types::ZX_THREAD_STATE_VECTOR_REGS, object_constants::kThreadStateVectorRegsSize),
            (zx_types::ZX_THREAD_STATE_DEBUG_REGS, object_constants::kThreadStateDebugRegsSize),
            (zx_types::ZX_THREAD_STATE_SINGLE_STEP, object_constants::kThreadStateSingleStepSize),
        ];

        for (topic, size) in topics {
            for short_size in [0, size - 1] {
                expect_true!(
                    thread.dispatcher().read_state(
                        topic,
                        UserOutPtr::new(core::ptr::null_mut()),
                        short_size,
                    ) == Err(Status::BUFFER_TOO_SMALL)
                );
                expect_true!(
                    thread.dispatcher().write_state(
                        topic,
                        UserInPtr::new(core::ptr::null()),
                        short_size,
                    ) == Err(Status::BUFFER_TOO_SMALL)
                );
            }
            for valid_size in [size, size + 1] {
                expect_true!(
                    thread.dispatcher().read_state(
                        topic,
                        UserOutPtr::new(core::ptr::null_mut()),
                        valid_size,
                    ) == Err(Status::BAD_STATE)
                );
                expect_true!(
                    thread.dispatcher().write_state(
                        topic,
                        UserInPtr::new(core::ptr::null()),
                        valid_size,
                    ) == Err(Status::INVALID_ARGS)
                );
            }
        }

        // `#[unittest::suite]` drops `#[cfg]` on test functions, so exercise ARM64 SVE across all
        // architectures here: on aarch64 systems with SVE, size validation applies; otherwise
        // `NOT_SUPPORTED` takes precedence even over a zero-length buffer.
        #[cfg(target_arch = "aarch64")]
        let sve_size = if super::arch_arm64_sve_supported() {
            Some(object_constants::kThreadStateArm64SveSize)
        } else {
            None
        };
        #[cfg(not(target_arch = "aarch64"))]
        let sve_size: Option<usize> = None;

        if let Some(size) = sve_size {
            for short_size in [0, size - 1] {
                expect_true!(
                    thread.dispatcher().read_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserOutPtr::new(core::ptr::null_mut()),
                        short_size,
                    ) == Err(Status::BUFFER_TOO_SMALL)
                );
                expect_true!(
                    thread.dispatcher().write_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserInPtr::new(core::ptr::null()),
                        short_size,
                    ) == Err(Status::BUFFER_TOO_SMALL)
                );
            }
            for valid_size in [size, size + 1] {
                expect_true!(
                    thread.dispatcher().read_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserOutPtr::new(core::ptr::null_mut()),
                        valid_size,
                    ) == Err(Status::BAD_STATE)
                );
                expect_true!(
                    thread.dispatcher().write_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserInPtr::new(core::ptr::null()),
                        valid_size,
                    ) == Err(Status::INVALID_ARGS)
                );
            }
        } else {
            for size in [0, 4096] {
                expect_true!(
                    thread.dispatcher().read_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserOutPtr::new(core::ptr::null_mut()),
                        size,
                    ) == Err(Status::NOT_SUPPORTED)
                );
                expect_true!(
                    thread.dispatcher().write_state(
                        zx_types::ZX_THREAD_STATE_ARM64_SVE,
                        UserInPtr::new(core::ptr::null()),
                        size,
                    ) == Err(Status::NOT_SUPPORTED)
                );
            }
        }

        // Reserved gap topic 3 and out-of-range topics fail with INVALID_ARGS regardless of size.
        for invalid_topic in [3u32, 999u32] {
            expect_true!(
                thread.dispatcher().read_state(
                    invalid_topic,
                    UserOutPtr::new(core::ptr::null_mut()),
                    0,
                ) == Err(Status::INVALID_ARGS)
            );
            expect_true!(
                thread.dispatcher().write_state(
                    invalid_topic,
                    UserInPtr::new(core::ptr::null()),
                    0
                ) == Err(Status::INVALID_ARGS)
            );
        }

        thread.dispatcher().assert_canary();
    }

    /// Tests `read_state_generic` and `write_state_generic` user-copy, state gating, and errors.
    #[test]
    fn test_read_write_state_generic() {
        let mem = UserMemory::create(FAKE_STATE_SIZE * 2).expect("user memory created");
        let root_job = JobDispatcher::create_root_job();
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            ProcessDispatcher::create(root_job, b"k-ut-p6", 0).expect("process created");
        let (thread_handle, _rights) =
            ThreadDispatcher::create(proc_handle.dispatcher().clone(), 0, b"k-ut-t6")
                .expect("thread created");
        let thread = thread_handle.dispatcher();
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread.initialize() }, "thread init");

        let expected_core_thread = {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                let raw = thread.core_thread_locked(guard.token()).as_raw();
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Running);
                raw
            }
        };

        // Short caller buffers must be rejected before checking thread state or touching memory.
        expect_true!(
            thread.read_state_generic::<FAKE_STATE_SIZE, _>(
                fake_get_state,
                mem.user_out::<u8>(),
                FAKE_STATE_SIZE - 1,
            ) == Err(Status::BUFFER_TOO_SMALL)
        );
        expect_true!(
            thread.write_state_generic::<FAKE_STATE_SIZE, _>(
                fake_set_state,
                mem.user_in::<u8>(),
                FAKE_STATE_SIZE - 1,
            ) == Err(Status::BUFFER_TOO_SMALL)
        );

        // Running without an active exception must reject both reads and writes with BAD_STATE.
        expect_true!(
            thread.read_state_generic::<FAKE_STATE_SIZE, _>(
                fake_get_state,
                mem.user_out::<u8>(),
                FAKE_STATE_SIZE,
            ) == Err(Status::BAD_STATE)
        );
        expect_true!(
            thread.write_state_generic::<FAKE_STATE_SIZE, _>(
                fake_set_state,
                mem.user_in::<u8>(),
                FAKE_STATE_SIZE,
            ) == Err(Status::BAD_STATE)
        );

        // Transition to Suspended and verify user-memory read/write and oversize buffer handling.
        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Suspended);
            }
        }

        const SENTINEL: u8 = 0xEE;
        for i in 0..(FAKE_STATE_SIZE + 8) {
            unwrap_ok!(mem.put::<u8>(SENTINEL, i));
        }
        FAKE_GET_STATE_THREAD.store(core::ptr::null_mut(), Ordering::Relaxed);
        expect_ok!(thread.read_state_generic::<FAKE_STATE_SIZE, _>(
            fake_get_state,
            mem.user_out::<u8>(),
            FAKE_STATE_SIZE + 8,
        ));
        expect_true!(FAKE_GET_STATE_THREAD.load(Ordering::Relaxed) == expected_core_thread);
        for i in 0..FAKE_STATE_SIZE {
            expect_eq!(unwrap_ok!(mem.get::<u8>(i)), fake_state_byte(i));
        }
        // Bytes past `FAKE_STATE_SIZE` in an oversize caller buffer must remain untouched.
        for i in FAKE_STATE_SIZE..(FAKE_STATE_SIZE + 8) {
            expect_eq!(unwrap_ok!(mem.get::<u8>(i)), SENTINEL);
        }

        for i in 0..FAKE_STATE_SIZE {
            unwrap_ok!(mem.put::<u8>(fake_written_byte(i), i));
        }
        FAKE_SET_STATE_THREAD.store(core::ptr::null_mut(), Ordering::Relaxed);
        FAKE_SET_STATE_MATCHED.store(false, Ordering::Relaxed);
        expect_ok!(thread.write_state_generic::<FAKE_STATE_SIZE, _>(
            fake_set_state,
            mem.user_in::<u8>(),
            FAKE_STATE_SIZE + 8,
        ));
        expect_true!(FAKE_SET_STATE_THREAD.load(Ordering::Relaxed) == expected_core_thread);
        expect_true!(FAKE_SET_STATE_MATCHED.load(Ordering::Relaxed));

        // Arch getter and setter errors propagate directly to the caller.
        expect_true!(
            thread.read_state_generic::<FAKE_STATE_SIZE, _>(
                fake_get_state_fail,
                mem.user_out::<u8>(),
                FAKE_STATE_SIZE,
            ) == Err(Status::NOT_SUPPORTED)
        );
        expect_true!(
            thread.write_state_generic::<FAKE_STATE_SIZE, _>(
                fake_set_state_fail,
                mem.user_in::<u8>(),
                FAKE_STATE_SIZE,
            ) == Err(Status::INVALID_ARGS)
        );

        // User-memory copy failure after releasing the state lock propagates INVALID_ARGS.
        FAKE_GET_STATE_THREAD.store(core::ptr::null_mut(), Ordering::Relaxed);
        expect_true!(
            thread.read_state_generic::<FAKE_STATE_SIZE, _>(
                fake_get_state,
                UserOutPtr::new(core::ptr::null_mut()),
                FAKE_STATE_SIZE,
            ) == Err(Status::INVALID_ARGS)
        );
        expect_true!(FAKE_GET_STATE_THREAD.load(Ordering::Relaxed) == expected_core_thread);

        // Running while blocked in an active exception must also allow both reads and writes.
        let report = zx_types::zx_exception_report_t {
            header: zx_types::zx_exception_header_t {
                size: core::mem::size_of::<zx_types::zx_exception_report_t>() as u32,
                type_: zx_types::ZX_EXCP_GENERAL,
            },
            context: zx_types::zx_exception_context_t::new_zeroed(),
        };
        let arch_context = ArchExceptionContext::default();
        // SAFETY: `report` and `arch_context` remain valid on this stack frame until
        // `exception.clear()` is called below.
        let exception = unsafe {
            ExceptionDispatcher::create(
                thread.clone(),
                zx_types::ZX_EXCP_GENERAL,
                &raw const report,
                &raw const arch_context,
            )
        }
        .expect("exception created");

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            let token = guard.as_mut().token_mut();
            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            unsafe {
                thread.set_state_locked(token, Lifecycle::Running);
                thread.set_exception_dispatcher_locked(
                    token,
                    exception.clone(),
                    zx_types::ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER,
                );
            }
        }

        expect_ok!(thread.read_state_generic::<FAKE_STATE_SIZE, _>(
            fake_get_state,
            mem.user_out::<u8>(),
            FAKE_STATE_SIZE,
        ));
        expect_ok!(thread.write_state_generic::<FAKE_STATE_SIZE, _>(
            fake_set_state,
            mem.user_in::<u8>(),
            FAKE_STATE_SIZE,
        ));

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                expect_eq!(thread.clear_exception_locked(guard.as_mut().token_mut()), false);
            }
        }
        exception.clear();

        // Clean up the unstarted core thread and transition through Dying to Dead before drop.
        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dying);
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dead);
            }
            // SAFETY: `guard` holds `thread`'s state lock.
            if let Some(core_thread) = unsafe { thread.try_core_thread_locked(guard.token()) } {
                // SAFETY: `guard` holds `thread`'s state lock and `core_thread` is non-null.
                unsafe {
                    thread.reset_core_thread_locked(guard.token());
                }
                // SAFETY: `core_thread` was initialized but never started, so forgetting it cleans
                // up.
                unsafe { core_thread.forget() };
            }
        }
    }

    /// Tests mapping thread lifecycle and blocked reason to user-facing thread state.
    #[test]
    fn test_thread_lifecycle_to_state() {
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Initial, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_NEW
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Initialized, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_NEW
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_RUNNING
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::EXCEPTION),
            zx_types::ZX_THREAD_STATE_BLOCKED_EXCEPTION
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::SLEEPING),
            zx_types::ZX_THREAD_STATE_BLOCKED_SLEEPING
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::FUTEX),
            zx_types::ZX_THREAD_STATE_BLOCKED_FUTEX
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::PORT),
            zx_types::ZX_THREAD_STATE_BLOCKED_PORT
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::CHANNEL),
            zx_types::ZX_THREAD_STATE_BLOCKED_CHANNEL
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::WAIT_ONE),
            zx_types::ZX_THREAD_STATE_BLOCKED_WAIT_ONE
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::WAIT_MANY),
            zx_types::ZX_THREAD_STATE_BLOCKED_WAIT_MANY
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::INTERRUPT),
            zx_types::ZX_THREAD_STATE_BLOCKED_INTERRUPT
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Running, Blocked::PAGER),
            zx_types::ZX_THREAD_STATE_BLOCKED_PAGER
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Suspended, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_SUSPENDED
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Dying, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_DYING
        );
        expect_eq!(
            ThreadDispatcher::thread_lifecycle_to_state(Lifecycle::Dead, Blocked::NONE),
            zx_types::ZX_THREAD_STATE_DEAD
        );
    }

    /// Tests thread exception state, channel types, and clear_exception_locked.
    #[test]
    fn test_thread_exception_state() {
        let root_job = JobDispatcher::create_root_job();
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            ProcessDispatcher::create(root_job, b"k-ut-p2", 0).expect("process created");
        let (thread_handle, _rights) =
            ThreadDispatcher::create(proc_handle.dispatcher().clone(), 0, b"k-ut-t2")
                .expect("thread created");
        let thread = thread_handle.dispatcher();

        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        expect_ok!(unsafe { thread.initialize() });

        let report = zx_types::zx_exception_report_t {
            header: zx_types::zx_exception_header_t {
                size: core::mem::size_of::<zx_types::zx_exception_report_t>() as u32,
                type_: zx_types::ZX_EXCP_GENERAL,
            },
            context: zx_types::zx_exception_context_t::new_zeroed(),
        };
        let arch_context = ArchExceptionContext::default();
        // SAFETY: `report` and `arch_context` remain valid on this stack frame until
        // `exception.clear()` is called below.
        let exception = unsafe {
            ExceptionDispatcher::create(
                thread.clone(),
                zx_types::ZX_EXCP_GENERAL,
                &raw const report,
                &raw const arch_context,
            )
        }
        .expect("exception created");

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            let token = guard.as_mut().token_mut();

            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            unsafe {
                // Transition the state machine to Running before participating in exception
                // handling.
                thread.set_state_locked(token, Lifecycle::Running);

                // Initially not in exception or suspended.
                expect_eq!(thread.in_exception_locked(token), false);
                expect_eq!(thread.suspended_or_in_exception_locked(token), false);
                expect_true!(thread.state().exception.get(token).is_none());

                thread.set_exception_dispatcher_locked(
                    token,
                    exception.clone(),
                    zx_types::ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER,
                );

                expect_eq!(thread.in_exception_locked(token), true);
                expect_eq!(thread.suspended_or_in_exception_locked(token), true);
                // The installed dispatcher is the one handed to set_exception_dispatcher_locked.
                expect_true!(
                    thread
                        .state()
                        .exception
                        .get(token)
                        .as_deref()
                        .is_some_and(|e| core::ptr::eq(e, &*exception))
                );
            }
        }

        // Check get_info_for_userspace and get_exception_report while in exception.
        // The lock guard is released before calling these methods, which acquire it.
        let info = thread.get_info_for_userspace();
        expect_eq!(info.wait_exception_channel_type, zx_types::ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER);
        let fetched_report = unwrap_ok!(thread.get_exception_report(), "exception report fetched");
        expect_eq!(fetched_report.header.type_, zx_types::ZX_EXCP_GENERAL);

        // Transitioning to Suspended while in an active exception asserts ZX_THREAD_SUSPENDED
        // while keeping ZX_INFO_THREAD as ZX_THREAD_STATE_BLOCKED_EXCEPTION until the exception
        // handler closes the handle (`on_zero_handles()` signals `response_event`).
        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Suspended);
            }
        }
        let info_susp_excp = thread.get_info_for_userspace();
        expect_eq!(info_susp_excp.state, zx_types::ZX_THREAD_STATE_BLOCKED_EXCEPTION);
        expect_eq!(
            info_susp_excp.wait_exception_channel_type,
            zx_types::ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER
        );
        let susp_report = unwrap_ok!(thread.get_exception_report(), "report readable while active");
        expect_eq!(susp_report.header.type_, zx_types::ZX_EXCP_GENERAL);

        // Once the exception handle closes while still suspended, ZX_INFO_THREAD immediately
        // reports ZX_THREAD_STATE_SUSPENDED and get_exception_report() fails with BAD_STATE even
        // before clear_exception_locked() runs.
        exception.on_zero_handles();
        let info_susp_closed = thread.get_info_for_userspace();
        expect_eq!(info_susp_closed.state, zx_types::ZX_THREAD_STATE_SUSPENDED);
        expect_eq!(
            info_susp_closed.wait_exception_channel_type,
            zx_types::ZX_EXCEPTION_CHANNEL_TYPE_NONE
        );
        expect_true!(matches!(thread.get_exception_report(), Err(Status::BAD_STATE)));
        exception.discard_handle_close();

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            let token = guard.as_mut().token_mut();

            // clear_exception_locked returns false when thread is not dying/dead, and leaves
            // Lifecycle::Suspended intact.
            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            unsafe {
                expect_eq!(thread.clear_exception_locked(token), false);
                expect_eq!(thread.in_exception_locked(token), false);
                expect_eq!(thread.lifecycle_locked(token), Lifecycle::Suspended);
                expect_true!(thread.state().exception.get(token).is_none());
            }
        }

        let info_cleared = thread.get_info_for_userspace();
        expect_eq!(info_cleared.state, zx_types::ZX_THREAD_STATE_SUSPENDED);
        expect_eq!(
            info_cleared.wait_exception_channel_type,
            zx_types::ZX_EXCEPTION_CHANNEL_TYPE_NONE
        );

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            unsafe {
                thread.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Running);
            }
        }

        {
            ksync::lock!(let mut guard = thread.state().lock_lock());
            let token = guard.as_mut().token_mut();

            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            unsafe {
                // Transition to Dying so clear_exception_locked returns true.
                thread.set_state_locked(token, Lifecycle::Dying);

                thread.set_exception_dispatcher_locked(
                    token,
                    exception.clone(),
                    zx_types::ZX_EXCEPTION_CHANNEL_TYPE_THREAD,
                );
                // clear_exception_locked returns true when thread is dying or dead.
                expect_eq!(thread.clear_exception_locked(token), true);
            }
        }

        exception.clear();

        // Clean up the allocated core thread since it was never started.
        {
            ksync::lock!(let guard = thread.state().lock_lock());
            // SAFETY: `guard` holds `thread`'s state lock.
            if let Some(core_thread) = unsafe { thread.try_core_thread_locked(guard.token()) } {
                // SAFETY: `guard` holds `thread`'s state lock and `core_thread` is non-null.
                unsafe {
                    thread.reset_core_thread_locked(guard.token());
                }
                // SAFETY: `core_thread` was initialized but never started, so forgetting it is
                // safe.
                unsafe { core_thread.forget() };
            }
        }
    }

    /// Tests observing the core thread and resetting it under the state lock.
    #[test]
    fn test_observe_core_thread_and_reset() {
        let root_job = JobDispatcher::create_root_job();
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            ProcessDispatcher::create(root_job, b"k-ut-p3", 0).expect("process created");
        let (thread_handle, _rights) =
            ThreadDispatcher::create(proc_handle.dispatcher().clone(), 0, b"k-ut-t3")
                .expect("thread created");
        let thread = thread_handle.dispatcher();

        {
            ksync::lock!(let guard = thread.state().lock_lock());
            let token = guard.token();
            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            let core_thread = unsafe { thread.try_core_thread_locked(token) };
            expect_true!(core_thread.is_some());

            {
                let _irqd = InterruptDisableGuard::new();
                // SAFETY: `token` was obtained from locking `thread`'s own state lock, `_irqd`
                // keeps interrupts disabled on this CPU until after `obs` drops at block exit,
                // `thread` outlives `obs`, and no chain locks or `core_thread_lock` are held.
                let obs = unsafe { thread.observe_core_thread_locked(token) };
                expect_true!(obs.core_thread().is_some());
            }

            // Reset the core thread under the state lock. A CoreThreadObservation is only valid
            // while the thread still has a core thread, so the reset is verified through the plain
            // accessor rather than by observing again.
            // SAFETY: `token` holds `thread`'s state lock and `core_thread` is non-null.
            unsafe {
                thread.reset_core_thread_locked(token);
            }
            // SAFETY: `token` was obtained by locking `thread`'s state lock.
            expect_true!(unsafe { thread.try_core_thread_locked(token) }.is_none());

            if let Some(core_thread) = core_thread {
                // SAFETY: `core_thread` was initialized but never started, so forgetting it cleans
                // up.
                unsafe { core_thread.forget() };
            }
        }
    }

    /// Tests linking `ThreadDispatcher` nodes in standalone and `ProcessDispatcher` thread lists.
    #[test]
    fn test_thread_process_list_node() {
        let root_job = JobDispatcher::create_root_job();
        let (observer_proc, _obs_rights, _obs_vmar, _obs_vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(root_job.clone(), b"k-ut-obs", 0));
        let (proc_handle, proc_rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(root_job.clone(), b"k-ut-plist", 0));
        let process = proc_handle.dispatcher().clone();

        let (thread1_handle, _rights1) =
            unwrap_ok!(ThreadDispatcher::create(process.clone(), 0, b"k-ut-tl1"));
        let (thread2_handle, _rights2) =
            unwrap_ok!(ThreadDispatcher::create(process.clone(), 0, b"k-ut-tl2"));
        let thread1 = thread1_handle.dispatcher().clone();
        let thread2 = thread2_handle.dispatcher().clone();
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread1.initialize() }, "thread1 init");
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread2.initialize() }, "thread2 init");

        let koid1 = thread1.get_koid();
        let koid2 = thread2.get_koid();
        expect_true!(!thread1.get_node().in_container());
        expect_true!(!thread2.get_node().in_container());

        // Exercise the `DoublyLinkedListContainable` implementation on a standalone list first.
        pin_init::stack_pin_init!(let list = DoublyLinkedList::<RefPtr<ThreadDispatcher>>::new());
        list.as_mut().push_back(thread1.clone());
        list.as_mut().push_back(thread2.clone());
        expect_true!(thread1.get_node().in_container());
        expect_true!(thread2.get_node().in_container());
        let mut iter = list.iter();
        expect_eq!(iter.next().expect("iter thread1").get_koid(), koid1);
        expect_eq!(iter.next().expect("iter thread2").get_koid(), koid2);
        expect_true!(iter.next().is_none());

        let popped1 = list.as_mut().pop_front().expect("pop thread1");
        expect_eq!(popped1.get_koid(), koid1);
        expect_true!(!thread1.get_node().in_container());
        expect_true!(thread2.get_node().in_container());
        let popped2 = list.as_mut().pop_front().expect("pop thread2");
        expect_eq!(popped2.get_koid(), koid2);
        expect_true!(!thread2.get_node().in_container());
        expect_true!(list.is_empty());

        // Pre-suspend both threads and start them on `process`, linking their Rust nodes into
        // `ProcessDispatcherState::thread_list`.
        assert_ok!(thread1.suspend(), "thread1 suspend");
        assert_ok!(thread2.suspend(), "thread2 suspend");
        let entry = UserEntryState { pc: 0, sp: 0, arg1: 0, arg2: 0, tp: 0, abi_reg: 0 };
        assert_ok!(thread1.start(entry, true), "thread1 start");
        assert_ok!(thread2.start(entry, false), "thread2 start");

        expect_true!(thread1.get_node().in_container());
        expect_true!(thread2.get_node().in_container());
        expect_eq!(process.lookup_thread_by_id(koid1).expect("lookup thread1").get_koid(), koid1);
        expect_eq!(process.lookup_thread_by_id(koid2).expect("lookup thread2").get_koid(), koid2);
        let koids = unwrap_ok!(process.get_threads(), "process get_threads");
        expect_eq!(koids.len(), 2usize);
        expect_true!(koids.contains(&koid1));
        expect_true!(koids.contains(&koid2));

        // Watch `ZX_TASK_TERMINATED` from a separate handle table (`process` tears down its own
        // handle table before asserting `ZX_TASK_TERMINATED`) and kill `process` so both threads
        // unlink from `ProcessDispatcherState::thread_list`.
        let proc_hv = unwrap_ok!(
            observer_proc.dispatcher().make_and_add_handle_from_ref(process.clone(), proc_rights)
        );
        pin_init::stack_pin_init!(let terminated = Event::init_unsignaled());
        let terminated = terminated.into_ref();
        let wait_observer = core::pin::pin!(WaitSignalObserver::new());
        let wait_observer = wait_observer.into_ref();
        {
            let handle_table = observer_proc.dispatcher().handle_table();
            ksync::lock!(let guard = handle_table.read_lock());
            let handle = handle_table
                .get_handle_locked(guard.token(), observer_proc.dispatcher(), proc_hv)
                .expect("process handle in observer table");
            // SAFETY: `wait_observer` is freshly constructed (not registered), stack-pinned
            // strictly after `terminated`, and never leaked or forgotten; `handle.dispatcher()`'s
            // lock is not held; and `end` is called unconditionally below (with no locks held)
            // before `wait_observer` is dropped and before `terminated` is destroyed.
            let status = unsafe {
                wait_observer.begin(
                    guard.token(),
                    terminated.get_ref(),
                    &handle,
                    zx_types::ZX_TASK_TERMINATED,
                )
            };
            unwrap_ok!(status);
        }

        process.kill(0);
        expect_ok!(terminated.wait_infinite());
        let observed = wait_observer.end();
        expect_true!((observed & zx_types::ZX_TASK_TERMINATED) != 0);
        let _ = observer_proc.dispatcher().remove_handle(proc_hv);

        expect_true!(!thread1.get_node().in_container());
        expect_true!(!thread2.get_node().in_container());
        expect_true!(process.lookup_thread_by_id(koid1).is_none());
        expect_true!(process.lookup_thread_by_id(koid2).is_none());

        root_job.kill(0);
    }

    /// Returns the NUL-terminated prefix of a `ZX_MAX_NAME_LEN` name buffer.
    fn name_str(name_buf: &[u8; zx_types::ZX_MAX_NAME_LEN]) -> &[u8] {
        let nul_pos = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
        &name_buf[..nul_pos]
    }

    /// Tests get/set of the thread name, truncation, and BAD_STATE once the core thread is gone.
    #[test]
    fn test_set_get_name() {
        let root_job = JobDispatcher::create_root_job();
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            ProcessDispatcher::create(root_job, b"k-ut-p-name", 0).expect("process created");
        let (thread_handle, _thread_rights) =
            ThreadDispatcher::create(proc_handle.dispatcher().clone(), 0, b"k-ut-orig")
                .expect("thread created");
        let disp = thread_handle.dispatcher();
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        expect_ok!(unsafe { disp.initialize() });

        // The name passed to create() is visible through get_name().
        let mut name_buf = [0xffu8; zx_types::ZX_MAX_NAME_LEN];
        expect_ok!(disp.get_name(&mut name_buf));
        expect_true!(name_str(&name_buf) == b"k-ut-orig");

        // set_name() replaces the name and get_name() reflects it.
        expect_ok!(disp.set_name(b"new-name"));
        expect_ok!(disp.get_name(&mut name_buf));
        expect_true!(name_str(&name_buf) == b"new-name");

        // Embedded NUL bytes stop get_name() at the first NUL while leaving trailing bytes zeroed.
        expect_ok!(disp.set_name(b"ab\0cd"));
        name_buf = [0xffu8; zx_types::ZX_MAX_NAME_LEN];
        expect_ok!(disp.get_name(&mut name_buf));
        expect_true!(&name_buf[..2] == b"ab");
        expect_true!(name_buf[2..].iter().all(|&b| b == 0));

        // Names longer than ZX_MAX_NAME_LEN - 1 are truncated and still NUL-terminated.
        let long_name = [b'x'; zx_types::ZX_MAX_NAME_LEN + 8];
        expect_ok!(disp.set_name(&long_name));
        expect_ok!(disp.get_name(&mut name_buf));
        expect_eq!(name_str(&name_buf).len(), zx_types::ZX_MAX_NAME_LEN - 1);
        expect_eq!(name_buf[zx_types::ZX_MAX_NAME_LEN - 1], 0);

        // An empty name is accepted and read back as an empty string.
        expect_ok!(disp.set_name(b""));
        expect_ok!(disp.get_name(&mut name_buf));
        expect_true!(name_str(&name_buf).is_empty());

        // Release the core thread under the state lock; both accessors must now fail with
        // BAD_STATE, and get_name() must still zero the caller's buffer.
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            // SAFETY: `guard` holds `disp`'s state lock.
            let core_thread = unsafe { disp.try_core_thread_locked(guard.token()) };
            expect_true!(core_thread.is_some());
            // SAFETY: `guard` holds `disp`'s state lock and `core_thread` is non-null.
            unsafe {
                disp.reset_core_thread_locked(guard.token());
            }
            if let Some(core_thread) = core_thread {
                // SAFETY: `core_thread` was initialized but never started, so forgetting it
                // cleans up.
                unsafe { core_thread.forget() };
            }
        }
        expect_true!(disp.set_name(b"after-reset") == Err(Status::BAD_STATE));
        name_buf = [0xffu8; zx_types::ZX_MAX_NAME_LEN];
        expect_true!(disp.get_name(&mut name_buf) == Err(Status::BAD_STATE));
        expect_true!(name_buf.iter().all(|&b| b == 0));
    }

    /// Tests suspending/resuming transitions on a running thread and suspend rejection when dying.
    #[test]
    fn test_suspend_resume_and_dying() {
        let root_job = JobDispatcher::create_root_job();
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            ProcessDispatcher::create(root_job, b"k-ut-p-susp", 0).expect("process created");
        let (thread_handle, _thread_rights) =
            ThreadDispatcher::create(proc_handle.dispatcher().clone(), 0, b"k-ut-t-susp")
                .expect("thread created");
        let disp = thread_handle.dispatcher();
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        expect_ok!(unsafe { disp.initialize() });

        // Move the thread to Running so suspending() and try_resuming() drive real state
        // transitions.
        {
            ksync::lock!(let mut guard = disp.state().lock_lock());
            // SAFETY: `guard` holds `disp`'s state lock.
            unsafe { disp.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Running) };
        }
        expect_eq!(disp.get_info_for_userspace().state, zx_types::ZX_THREAD_STATE_RUNNING);

        disp.suspending();
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.lifecycle_locked(guard.token()) }, Lifecycle::Suspended);
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.suspended_or_in_exception_locked(guard.token()) }, true);
        }
        expect_eq!(disp.get_info_for_userspace().state, zx_types::ZX_THREAD_STATE_SUSPENDED);

        // If a suspend token is active (`suspend_count > 0`), `try_resuming()` must refuse to
        // transition out of `Lifecycle::Suspended`.
        {
            ksync::lock!(let mut guard = disp.state().lock_lock());
            *guard.as_mut().fields_mut().suspend_count = 1;
        }
        expect_eq!(disp.try_resuming(), false);
        expect_eq!(disp.get_info_for_userspace().state, zx_types::ZX_THREAD_STATE_SUSPENDED);
        {
            ksync::lock!(let mut guard = disp.state().lock_lock());
            *guard.as_mut().fields_mut().suspend_count = 0;
        }

        expect_eq!(disp.try_resuming(), true);
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.lifecycle_locked(guard.token()) }, Lifecycle::Running);
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.suspended_or_in_exception_locked(guard.token()) }, false);
        }
        expect_eq!(disp.get_info_for_userspace().state, zx_types::ZX_THREAD_STATE_RUNNING);

        // Once the thread is dying, suspending() is ignored and suspend() fails with BAD_STATE
        // while still recording the request so a matching resume() stays balanced.
        {
            ksync::lock!(let mut guard = disp.state().lock_lock());
            expect_eq!(*guard.fields().suspend_count, 0);
            // SAFETY: `guard` holds `disp`'s state lock.
            unsafe { disp.set_state_locked(guard.as_mut().token_mut(), Lifecycle::Dying) };
        }
        disp.suspending();
        expect_eq!(disp.get_info_for_userspace().state, zx_types::ZX_THREAD_STATE_DYING);

        expect_true!(disp.suspend() == Err(Status::BAD_STATE));
        expect_eq!(disp.try_resuming(), true);
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            expect_eq!(*guard.fields().suspend_count, 1);
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.lifecycle_locked(guard.token()) }, Lifecycle::Dying);
            // SAFETY: `guard` holds `disp`'s state lock.
            expect_eq!(unsafe { disp.suspended_or_in_exception_locked(guard.token()) }, false);
        }
        disp.resume();
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            expect_eq!(*guard.fields().suspend_count, 0);
        }

        // Clean up the allocated core thread since it was never started.
        {
            ksync::lock!(let guard = disp.state().lock_lock());
            // SAFETY: `guard` holds `disp`'s state lock.
            if let Some(core_thread) = unsafe { disp.try_core_thread_locked(guard.token()) } {
                // SAFETY: `guard` holds `disp`'s state lock and `core_thread` is non-null.
                unsafe {
                    disp.reset_core_thread_locked(guard.token());
                }
                // SAFETY: `core_thread` was initialized but never started, so forgetting it is
                // safe.
                unsafe { core_thread.forget() };
            }
        }
    }

    /// Kernel-test observer that, when its watched dispatcher asserts the registered signals,
    /// optionally records the handle count of a second dispatcher and then signals an [`Event`].
    ///
    /// The callback runs on the thread that asserts the signals, under the watched dispatcher's
    /// lock, so the recorded count is a snapshot taken at exactly that point in the signaling
    /// thread's execution.
    ///
    /// While registered, the callback may be running on another thread with shared borrows of
    /// `observer` and `state`, so a registered probe is only ever accessed through `&Self`:
    /// [`Self::begin`] returns a [`HandleCountProbeGuard`] that unregisters through
    /// [`Self::end`], and `Drop` (which takes `&mut self`) never unregisters.
    struct HandleCountProbe<'a> {
        observer: CallbackSignalObserver,
        registered: Cell<bool>,
        watched: &'a Dispatcher,
        state: HandleCountProbeState<'a>,
    }

    /// Callback context of a [`HandleCountProbe`].
    struct HandleCountProbeState<'a> {
        /// Dispatcher whose handle count the callback records, if any.
        sampled: Option<&'a Dispatcher>,
        handle_count: AtomicU32,
        fired: &'a Event,
    }

    /// Ends a [`HandleCountProbe`]'s observation when dropped.
    ///
    /// Holds only a shared reference to the probe, so dropping the guard forms no `&mut` to the
    /// state a callback in flight on another thread is borrowing.
    struct HandleCountProbeGuard<'p, 'a>(Pin<&'p HandleCountProbe<'a>>);

    impl Drop for HandleCountProbeGuard<'_, '_> {
        fn drop(&mut self) {
            self.0.end();
        }
    }

    impl<'a> HandleCountProbe<'a> {
        /// Handle count reported until the probe fires.
        const NOT_SAMPLED: u32 = u32::MAX;

        fn new(watched: &'a Dispatcher, sampled: Option<&'a Dispatcher>, fired: &'a Event) -> Self {
            /// # Safety
            ///
            /// `ctx` must point to a live `HandleCountProbeState`.
            unsafe fn on_match(ctx: *const c_void, _signals: zx_signals_t) {
                // SAFETY: `ctx` points to a live `HandleCountProbeState`.
                let state = unsafe { &*ctx.cast::<HandleCountProbeState<'_>>() };
                if let Some(sampled) = state.sampled {
                    // `Release` pairs with the `Acquire` load in `handle_count`, which runs on the
                    // test thread: a load that follows this store sees the recorded count. No
                    // stronger ordering is needed because nothing else is ordered against it.
                    state.handle_count.store(sampled.current_handle_count(), Ordering::Release);
                }
                state.fired.signal();
            }
            /// # Safety
            ///
            /// None; the probe registers without a handle and is never canceled.
            unsafe fn on_cancel(_ctx: *const c_void, _signals: zx_signals_t) {}

            Self {
                observer: CallbackSignalObserver::new(on_match, on_cancel),
                registered: Cell::new(false),
                watched,
                state: HandleCountProbeState {
                    sampled,
                    handle_count: AtomicU32::new(Self::NOT_SAMPLED),
                    fired,
                },
            }
        }

        /// Starts observing `signals` on the watched dispatcher. Fails with `BAD_STATE` if the
        /// probe is already registered.
        ///
        /// # Safety
        ///
        /// - The calling thread must not hold the watched dispatcher's lock.
        /// - If this returns `Ok(guard)`, `guard` must be dropped (not leaked or forgotten),
        ///   without the watched dispatcher's lock held, before `self` or the `Event` passed to
        ///   [`Self::new`] is destroyed.
        unsafe fn begin(
            self: Pin<&Self>,
            signals: zx_signals_t,
        ) -> Result<HandleCountProbeGuard<'_, 'a>, Status> {
            let this = self.get_ref();
            if this.registered.get() {
                return Err(Status::BAD_STATE);
            }
            this.observer.set_ctx(core::ptr::from_ref(&this.state).cast());
            // SAFETY: Upholds all `Dispatcher::add_observer` preconditions:
            // - `this.observer.as_signal_observer_ptr()` points to the offset-0 `SignalObserver`
            //   base of a valid, live, pinned `CallbackSignalObserver` (matching its packed
            //   `SignalObserverType`) with provenance over the whole `CallbackSignalObserver`, and
            //   is not already registered (checked above).
            // - Per `begin`'s caller contract, the returned guard unregisters the observer before
            //   `this`, the watched dispatcher (borrowed for `'a`), or the `Event` referenced by
            //   `this.state` is destroyed; until then `this` is only reachable via `&Self`
            //   (borrowed by the guard), so it is not mutably aliased while registered.
            // - All preconditions of `CallbackSignalObserver`'s `on_match` (including synchronous
            //   dispatch inside `add_observer`) and `on_cancel` callbacks hold because
            //   `this.observer.set_ctx` initialized the context to `&this.state` above and
            //   `this.state` remains live while registered.
            // - The calling thread does not hold the watched dispatcher's lock (per `begin`'s
            //   caller contract).
            unsafe {
                this.watched.add_observer(
                    this.observer.as_signal_observer_ptr(),
                    core::ptr::null(),
                    signals,
                )
            }?;
            this.registered.set(true);
            Ok(HandleCountProbeGuard(self))
        }

        /// Stops observing. Does nothing if the probe is not registered.
        ///
        /// Takes the watched dispatcher's lock, which the signaling thread holds for the whole
        /// callback, so once this returns no callback is running or can start. Must not be called
        /// with that lock held.
        fn end(self: Pin<&Self>) {
            let this = self.get_ref();
            if !this.registered.replace(false) {
                return;
            }
            // SAFETY: `this` is pinned, live, and reached only through `&Self`, so no `&mut` to
            // it exists while a callback may still be borrowing `this.observer` and `this.state`
            // on another thread. The observer pointer has provenance over the whole
            // `CallbackSignalObserver`, which was only ever registered with `this.watched`, and
            // `begin`'s caller guarantees that `this.watched`'s lock is not held here.
            unsafe {
                let _ = this.watched.remove_observer(this.observer.as_signal_observer_ptr());
            }
        }

        /// Returns the handle count recorded when the probe fired, or [`Self::NOT_SAMPLED`].
        fn handle_count(&self) -> u32 {
            // `Acquire` pairs with the `Release` store in the callback, which may have run on
            // another thread.
            self.state.handle_count.load(Ordering::Acquire)
        }
    }

    impl Drop for HandleCountProbe<'_> {
        fn drop(&mut self) {
            // `begin`'s contract has the guard run `end` first, so by now no callback can be
            // borrowing `self`. Unregistering here instead would be too late: `&mut self` already
            // exists, and a callback could still be in flight.
            debug_assert!(!self.registered.get(), "HandleCountProbe dropped while registered");
        }
    }

    /// Tests that a killed thread's exception channel is destroyed outside `Exceptionate::lock`.
    #[test]
    fn test_kill_thread_defers_exceptionate_channel_teardown() {
        // Exercises `thread_start_routine` debugger delivery followed by `THREAD_SIGNAL_KILL` in
        // `process_pending_signals_slow` -> `current_exit` when `thread.exceptionate()` holds the
        // sole endpoint of a channel whose queued message carries the only handle to an unstarted
        // `ProcessDispatcher`. Destroying that endpoint closes the queued handle, which runs
        // `ProcessDispatcher::on_zero_handles` -> `Exceptionate::shutdown` on the unstarted
        // process. Destroying the endpoint inside `thread.exceptionate().shutdown()` would nest
        // the two `Exceptionate` locks, so teardown must be deferred until the exiting thread has
        // left `exiting_current`.
        //
        // `exiting_current` removes the thread from its process right after
        // `exceptionate().shutdown()`, which terminates the (single-threaded) process. Sampling
        // the queued handle from a `ZX_TASK_TERMINATED` observer of that process therefore
        // observes, on the exiting thread itself, whether the endpoint has been destroyed by the
        // time `shutdown()` has returned.
        const TIMEOUT: DurationMono = DurationMono::from_seconds(60);

        let root_job = JobDispatcher::create_root_job();
        // Registered before the first assertion that can return early, so a failed run does not
        // leave the test's processes and thread behind.
        let _kill_root_job = zr::defer(|| {
            root_job.kill(0);
        });
        let (proc_handle, _proc_rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(root_job.clone(), b"k-ut-pkill", 0));
        let process = proc_handle.dispatcher().clone();

        let (thread_handle, _thread_rights) =
            unwrap_ok!(ThreadDispatcher::create(process.clone(), 0, b"k-ut-tkill"));
        let thread = thread_handle.dispatcher().clone();
        // SAFETY: The thread has not started running, and no chain lock transaction is active on
        // this CPU.
        assert_ok!(unsafe { thread.initialize() }, "thread init");

        // Queue the sole handle to an unstarted `ProcessDispatcher` inside `thr_exc_ch0` so
        // destroying `thr_exc_ch0` closes it.
        let (unstarted_proc, unstarted_rights, _unstarted_vmar, _unstarted_vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(root_job.clone(), b"k-ut-pinit", 0));
        let unstarted = unstarted_proc.dispatcher().clone();
        let unstarted_owner = unwrap_some!(HandleOwner::make(unstarted_proc, unstarted_rights));
        let (thr_exc_ch0, thr_exc_ch1, _ch_rights) = unwrap_ok!(ChannelDispatcher::create());
        let mut msg = unwrap_ok!(MessagePacket::create_from_kernel(&[0u8; 4], 1));
        // SAFETY: `msg` was allocated with `num_handles = 1`, so `handles_mut()` points to one
        // valid, aligned handle slot.
        unsafe {
            msg.handles_mut().write(unstarted_owner.release().as_ptr().cast());
        }
        msg.set_owns_handles(true);
        assert_ok!(thr_exc_ch1.dispatcher().write(zx_types::ZX_KOID_INVALID, msg));
        assert_ok!(thread.exceptionate().set_channel(thr_exc_ch0, 0, 0));
        drop(thr_exc_ch1);
        expect_eq!(unstarted.current_handle_count(), 1);

        // Bind a process debug exception channel so `thread_start_routine` blocks in
        // `ZX_EXCP_THREAD_STARTING` before `arch_enter_uspace`.
        let (dbg_ch0, dbg_ch1, _dbg_rights) = unwrap_ok!(ChannelDispatcher::create());
        assert_ok!(process.debug_exceptionate().set_channel(dbg_ch0, 0, 0));

        // Records the queued handle's count when the killed thread's process terminates, and
        // observes when closing that handle terminates the unstarted process.
        pin_init::stack_pin_init!(let killed_terminated = Event::init_unsignaled());
        let killed_terminated = killed_terminated.into_ref();
        let killed_probe = core::pin::pin!(HandleCountProbe::new(
            &process,
            Some(&unstarted),
            killed_terminated.get_ref()
        ));
        let killed_probe = killed_probe.into_ref();
        // SAFETY: No dispatcher lock is held here. `_killed_observing` is a local declared after
        // `killed_probe` and `killed_terminated` and is never leaked or forgotten, so on every
        // return path it is dropped, with no locks held, before either of them is destroyed.
        let _killed_observing =
            unwrap_ok!(unsafe { killed_probe.begin(zx_types::ZX_TASK_TERMINATED) });

        pin_init::stack_pin_init!(let unstarted_terminated = Event::init_unsignaled());
        let unstarted_terminated = unstarted_terminated.into_ref();
        let unstarted_probe = core::pin::pin!(HandleCountProbe::new(
            &unstarted,
            Some(&unstarted),
            unstarted_terminated.get_ref()
        ));
        let unstarted_probe = unstarted_probe.into_ref();
        // SAFETY: No dispatcher lock is held here. `_unstarted_observing` is a local declared
        // after `unstarted_probe` and `unstarted_terminated` and is never leaked or forgotten, so
        // on every return path it is dropped, with no locks held, before either of them is
        // destroyed.
        let _unstarted_observing =
            unwrap_ok!(unsafe { unstarted_probe.begin(zx_types::ZX_TASK_TERMINATED) });

        {
            // `thread_start_routine` writes the `ZX_EXCP_THREAD_STARTING` exception to `dbg_ch0`,
            // which asserts `ZX_CHANNEL_READABLE` on its peer `dbg_ch1`. This block ends the
            // probe's borrow of `dbg_ch1` before `dbg_ch1` is closed below.
            pin_init::stack_pin_init!(let dbg_readable = Event::init_unsignaled());
            let dbg_readable = dbg_readable.into_ref();
            let dbg_probe = core::pin::pin!(HandleCountProbe::new(
                dbg_ch1.dispatcher(),
                None,
                dbg_readable.get_ref()
            ));
            let dbg_probe = dbg_probe.into_ref();
            // SAFETY: No dispatcher lock is held here. `_dbg_observing` is a local declared after
            // `dbg_probe` and `dbg_readable` and is never leaked or forgotten, so on every path
            // out of this block it is dropped, with no locks held, before either of them is
            // destroyed.
            let _dbg_observing =
                unwrap_ok!(unsafe { dbg_probe.begin(zx_types::ZX_CHANNEL_READABLE) });

            let entry = UserEntryState { pc: 0, sp: 0, arg1: 0, arg2: 0, tp: 0, abi_reg: 0 };
            assert_ok!(thread.start(entry, true), "thread start");

            // Wait until `thread_start_routine` has sent `ZX_EXCP_THREAD_STARTING`.
            assert_ok!(
                dbg_readable.wait_deadline(current_mono_time() + TIMEOUT, Interruptible::No)
            );
        }

        // Kill `thread` and close the debugger's end of the channel so `thread_start_routine`
        // returns from the exception into `process_pending_signals` with `THREAD_SIGNAL_KILL`
        // asserted. No `DeferredDeleteScope` is active on the test thread, so closing `dbg_ch1`
        // closes its peer and destroys the queued exception before `drop` returns.
        thread.kill();
        drop(dbg_ch1);

        // When the killed thread's process terminated, `thread.exceptionate().shutdown()` had
        // already returned on the exiting thread. The handle queued in the dropped exception
        // channel must still have been open at that point: the endpoint's destruction is deferred
        // past `exiting_current`. (Destroying it synchronously would have closed the handle inside
        // `shutdown()`, and the probe would have recorded 0.)
        assert_ok!(
            killed_terminated.wait_deadline(current_mono_time() + TIMEOUT, Interruptible::No)
        );
        expect_eq!(killed_probe.handle_count(), 1);

        // The deferred destruction does run once the exiting thread leaves `exiting_current`:
        // the queued handle is closed, which terminates the unstarted process.
        assert_ok!(
            unstarted_terminated.wait_deadline(current_mono_time() + TIMEOUT, Interruptible::No)
        );
        expect_eq!(unstarted_probe.handle_count(), 0);
    }
}
