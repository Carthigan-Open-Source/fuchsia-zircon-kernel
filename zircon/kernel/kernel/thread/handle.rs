// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::lifecycle::{DEFAULT_PRIORITY, create_etc};
use super::preempt::preempt_hard_disabled;
use super::{Thread, ThreadPtr};
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{blocking_disallowed, curr_cpu_num, ints_disabled};
use crate::kconcurrent::assert_no_transaction_active;
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler;
use crate::platform_rs::timer::InstantMono;
use core::ffi::c_void;
use core::fmt;
use core::mem::{ManuallyDrop, align_of, size_of};
use core::ptr::NonNull;
use zx_status::Status;

/// Outlined cold panic path for context-assertion failures so callers avoid inline formatting
/// closures and SafeStack spills.
#[cold]
#[inline(never)]
fn panic_invalid_context(op: &str, reason: &str) -> ! {
    panic!("{op} {reason}");
}

/// Outlined cold panic path for unexpected `Status` failures so `ThreadHandle` and
/// `NewThreadHandle` transitions avoid SafeStack formatting spills on their happy paths.
#[cold]
#[inline(never)]
fn panic_unexpected_status(msg: &str, status: Status) -> ! {
    panic!("{msg}: {status:?}");
}

/// Verifies that the current CPU is in a blockable context with interrupts enabled and no
/// spinlocks or `ChainLockTransaction` held.
///
/// Cold lifecycle operations (`create`, `forget`, `join`, `detach`) acquire VM/PMM/heap mutexes,
/// block, or tear down thread resources (including `DeferredDeleter` draining), so safe APIs
/// enforce these preconditions in all builds rather than trusting callers.
///
/// # Safety-usable invariant
///
/// If this function returns normally:
///
/// - `!ints_disabled()`, `!blocking_disallowed()`, and `num_spinlocks_held() == 0` (so neither
///   `Thread::get_list_lock()` nor any scheduler `queue_lock_` is held on the current CPU).
/// - No `ChainLockTransaction` (and therefore no `Thread` chain lock) is active on the current CPU.
#[inline(never)]
pub(super) fn assert_blockable_context(op: &str) {
    if ints_disabled() || blocking_disallowed() || num_spinlocks_held() != 0 {
        core::hint::cold_path();
        panic_invalid_context(
            op,
            "called with interrupts disabled, blocking disallowed, or spinlocks held",
        );
    }
    // Interrupts are enabled above, which excludes any active `ChainLockTransaction` per
    // `KernelTransactionHooks`.
}

/// Verifies that no spinlocks or `ChainLockTransaction` are held and that local rescheduling is
/// permitted (either `!blocking_disallowed()` or local preemption is hard-disabled).
///
/// Used by scheduler operations such as [`NewThreadHandle::detach_and_resume`] that acquire a
/// scheduler `queue_lock_` (or require `TA_EXCL(get_list_lock())`) and may trigger a local
/// reschedule unless preemption is hard-disabled.
///
/// # Safety-usable invariant
///
/// If this function returns normally:
///
/// - `num_spinlocks_held() == 0` (so neither `Thread::get_list_lock()` nor any scheduler
///   `queue_lock_` is held on the current CPU).
/// - `!blocking_disallowed() || preempt_disable_count() != 0 || eager_resched_disable_count() != 0`
///   (an expiring timeslice extension alone does not satisfy this check).
/// - No `ChainLockTransaction` (and therefore no `Thread` chain lock) is active on the current CPU.
#[inline(never)]
fn assert_scheduler_op_context(op: &str) {
    if num_spinlocks_held() != 0 || (blocking_disallowed() && !preempt_hard_disabled()) {
        core::hint::cold_path();
        panic_invalid_context(
            op,
            "called while holding a spinlock or with blocking disallowed and preemption enabled",
        );
    }
    assert_no_transaction_active();
}

#[cold]
#[inline(never)]
fn assert_no_queue_lock_held_slow(op: &str) {
    if !ints_disabled() {
        panic_invalid_context(op, "called with spinlocks held while interrupts are enabled");
    }
    let curr_cpu = curr_cpu_num();
    for (_, percpu) in PerCpu::iter() {
        if percpu.scheduler.queue_lock().raw_mutex().holder_cpu() == curr_cpu {
            panic_invalid_context(op, "called while holding a scheduler queue_lock_");
        }
    }
}

/// Verifies that local rescheduling is safe and no scheduler `queue_lock_` or
/// `ChainLockTransaction` is held on the current CPU.
///
/// Scheduler wake/signal operations such as [`NewThreadHandle::resume`] may trigger a local
/// reschedule when their `ChainLockTransaction` ends unless local preemption is hard-disabled, and
/// may acquire a scheduler `queue_lock_` when unblocking a thread.
///
/// # Safety-usable invariant
///
/// If this function returns normally:
///
/// - `(!blocking_disallowed() && num_spinlocks_held() == 0) || preempt_disable_count() != 0 ||
///   eager_resched_disable_count() != 0` (which also implies `!preempt_is_enabled()` and prevents
///   an expiring timeslice extension from triggering a local reschedule).
/// - No CPU's scheduler `queue_lock_` is held by the current CPU.
/// - No `ChainLockTransaction` (and therefore no `Thread` chain lock) is active on the current CPU.
#[inline(never)]
fn assert_no_preemptible_spinlock(op: &str) {
    let spinlocks = num_spinlocks_held();
    if (blocking_disallowed() || spinlocks != 0) && !preempt_hard_disabled() {
        core::hint::cold_path();
        panic_invalid_context(
            op,
            "called with blocking disallowed or spinlocks held while preemption is enabled",
        );
    }
    if spinlocks != 0 {
        core::hint::cold_path();
        assert_no_queue_lock_held_slow(op);
    }
    assert_no_transaction_active();
}

/// Error returned by timed thread join operations when the caller's wait exceeds `deadline` before
/// the thread is reaped.
///
/// This indicates that the join wait timed out (`Status::TIMED_OUT`), not that the target thread
/// entered a timed-out state. The target thread continues unaffected: it may be running, ready,
/// blocked, suspended, or may even exit into `ThreadStateKind::Death` immediately after the wait
/// expires (remaining unjoined until reaped).
///
/// Preserves ownership of the unjoined thread handle `H` so the caller must explicitly retry,
/// store it back, join indefinitely, or otherwise consume it without leaking or double-joining.
#[must_use = "contains an unjoined thread handle that must still be consumed"]
#[derive(Debug)]
pub struct TimedOut<H = ThreadHandle>(H);

impl<H> fmt::Display for TimedOut<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("timed out waiting for thread to join")
    }
}

impl<H: fmt::Debug> core::error::Error for TimedOut<H> {}

impl<H> TimedOut<H> {
    /// Wraps an unjoined handle whose timed join expired.
    #[inline]
    pub(super) const fn new(handle: H) -> Self {
        Self(handle)
    }

    /// Consumes the timeout error and returns the unjoined thread handle.
    #[inline]
    pub fn into_handle(self) -> H {
        self.0
    }

    /// Borrows the unjoined thread handle.
    #[inline]
    pub fn handle(&self) -> &H {
        &self.0
    }

    /// Returns [`Status::TIMED_OUT`].
    #[inline]
    pub const fn status(&self) -> Status {
        Status::TIMED_OUT
    }
}

/// Owning handle to a newly created, heap-allocated kernel thread in `ThreadStateKind::Initial`.
///
/// A `NewThreadHandle` has not been scheduled yet and must be transitioned by value via
/// [`Self::resume`], [`Self::detach_and_resume`], or [`Self::into_raw`], or discarded via
/// [`Self::forget`] (or `Drop`).
///
/// Dropping a `NewThreadHandle` automatically tears it down via [`ThreadPtr::forget`], so early
/// returns between creation and [`Self::resume`] cannot leak thread resources. Attempting to join
/// an unstarted thread is prevented at compile time.
#[repr(transparent)]
#[must_use = "an unstarted thread is immediately forgotten if dropped"]
#[derive(Debug)]
pub struct NewThreadHandle {
    // Safety invariant: `raw` uniquely owns a heap-allocated (`THREAD_FLAG_FREE_STRUCT`),
    // non-idle kernel `Thread` strictly in `ThreadStateKind::Initial` that has never been
    // resumed, killed, suspended, detached, joined, or forgotten, is linked in `THREAD_LIST`, and
    // has a valid `TaskState` (`entry`, `arg`, and trampoline) sound to execute when resumed.
    raw: NonNull<Thread>,
}

zr::static_assert!(size_of::<NewThreadHandle>() == size_of::<*mut Thread>());
zr::static_assert!(align_of::<NewThreadHandle>() == align_of::<*mut Thread>());
zr::static_assert!(size_of::<Option<NewThreadHandle>>() == size_of::<*mut Thread>());
zr::static_assert!(align_of::<Option<NewThreadHandle>>() == align_of::<*mut Thread>());

// SAFETY: `NewThreadHandle` uniquely owns a heap-allocated (`kalloc::DefaultAllocator`) kernel
// `Thread` in `ThreadStateKind::Initial` containing no thread-local state bound to its creating
// thread (its `entry`/`arg` contract is safe to execute on any thread), and `Drop`
// (`ThreadPtr::forget`) may be invoked from any blockable kernel thread.
unsafe impl Send for NewThreadHandle {}
// SAFETY: `NewThreadHandle` has no interior mutability; its only `&self` operations (`as_raw` and
// `Debug::fmt`) copy/format the `NonNull<Thread>` pointer without dereferencing `self.raw`, and
// `raw` stays alive while `&self` is borrowed because all consuming transitions take `self` by
// value.
unsafe impl Sync for NewThreadHandle {}

impl NewThreadHandle {
    /// Shared core of [`ThreadBuilder::create_raw`]: checks blockable context and creates an
    /// unstarted kernel thread with [`DEFAULT_PRIORITY`].
    ///
    /// # Safety
    ///
    /// Same as [`ThreadBuilder::create_raw`].
    #[inline(never)]
    unsafe fn create_raw(
        name: &[u8],
        entry: unsafe extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> Result<Self, Status> {
        assert_blockable_context("ThreadBuilder::create_raw");

        const DEFAULT_PROFILE: scheduler::BaseProfile =
            scheduler::BaseProfile::new_fair(DEFAULT_PRIORITY);

        // SAFETY: `t` is null so `create_etc` allocates a `Thread` with
        // `THREAD_FLAG_FREE_STRUCT`; `entry` and `arg` are guaranteed valid by the caller;
        // `alt_trampoline` is `None`; and `assert_blockable_context` established
        // `!ints_disabled()`, `!blocking_disallowed()`, `num_spinlocks_held() == 0`, and no active
        // `ChainLockTransaction`.
        let ptr = unsafe {
            create_etc(core::ptr::null_mut(), name, Some(entry), arg, &DEFAULT_PROFILE, None)
        }?;

        // `create_etc` with null `t` returned a uniquely owned heap-allocated `Thread` in
        // `ThreadStateKind::Initial` linked in `THREAD_LIST` with no attached `VmAspace` or
        // `ThreadDispatcher`, and the caller's `# Safety` contract guarantees `entry`/`arg` are
        // sound to execute and leave the thread in normal blockable context on return, satisfying
        // `NewThreadHandle`'s safety invariant.
        Ok(Self { raw: ptr.0 })
    }

    /// Returns a non-owning raw [`ThreadPtr`] to the underlying thread.
    ///
    /// Lifecycle ownership remains with `self`; callers must not pass the returned pointer to
    /// lifecycle-mutating `unsafe` methods (`resume`, `join`, `detach`, `forget`, `kill`,
    /// `suspend`, `set_usermode_thread`) while `self` is alive.
    #[inline]
    pub const fn as_raw(&self) -> ThreadPtr {
        ThreadPtr(self.raw)
    }

    /// Starts scheduling this thread and returns an owning [`ThreadHandle`].
    ///
    /// # Panics
    ///
    /// Panics if blocking is disallowed or spinlocks are held while local preemption is enabled,
    /// if any scheduler `queue_lock_` is held, or if a `ChainLockTransaction` is active on the
    /// current CPU.
    #[inline(never)]
    pub fn resume(self) -> ThreadHandle {
        assert_no_preemptible_spinlock("NewThreadHandle::resume");
        let raw = self.into_raw();
        // SAFETY: `raw` was uniquely owned by `self` in `Initial` (non-idle, non-detached, not
        // joined or destroyed, with valid `TaskState`), and `assert_no_preemptible_spinlock`
        // established `(!blocking_disallowed() && num_spinlocks_held() == 0) ||
        // preempt_hard_disabled()` (implying `!preempt_is_enabled()` without relying on expiring
        // timeslice extensions), no scheduler `queue_lock_` held, and no active
        // `ChainLockTransaction`.
        unsafe { raw.resume() };
        ThreadHandle { raw: raw.0 }
    }

    /// Marks this thread detached and starts scheduling it.
    ///
    /// The thread frees its own resources asynchronously via `FreeDpc` upon exit. Because the
    /// thread is still in `Initial`, this transition cannot fail.
    ///
    /// # Panics
    ///
    /// Panics if any spinlock or active `ChainLockTransaction` is held, or if blocking is
    /// disallowed while local preemption is enabled.
    #[inline(never)]
    pub fn detach_and_resume(self) {
        assert_scheduler_op_context("NewThreadHandle::detach_and_resume");
        let raw = self.into_raw();
        // SAFETY: `raw` was uniquely owned by `self` in `Initial` (non-idle, non-detached, nothing
        // else can concurrently start or free it, with valid `TaskState`),
        // `assert_scheduler_op_context` established `num_spinlocks_held() == 0` (excluding
        // `get_list_lock()` and scheduler `queue_lock_`), `!blocking_disallowed() ||
        // preempt_hard_disabled()`, and no active `ChainLockTransaction`, and `raw` is not used
        // afterwards.
        if let Err(status) = unsafe { raw.detach_and_resume() } {
            core::hint::cold_path();
            panic_unexpected_status("detach_and_resume on an unstarted thread failed", status);
        }
    }

    /// Tears down this unstarted thread immediately without running it.
    ///
    /// Equivalent to `drop(self)`, provided as a named method for clarity.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, blocking is disallowed, any spinlock is held, or a
    /// `ChainLockTransaction` is active on the current CPU.
    #[inline]
    pub fn forget(self) {
        drop(self);
    }

    /// Releases RAII ownership and returns the underlying raw [`ThreadPtr`] without starting or
    /// forgetting the thread.
    ///
    /// The caller becomes responsible for tearing down the thread via `forget()`, `resume()` +
    /// `join()`/`detach()`, or transferring ownership via [`ThreadPtr::set_usermode_thread`].
    #[must_use = "the returned ThreadPtr must be started, forgotten, or transferred to avoid \
                  leaking the thread"]
    #[inline]
    pub fn into_raw(self) -> ThreadPtr {
        let this = ManuallyDrop::new(self);
        ThreadPtr(this.raw)
    }
}

impl Drop for NewThreadHandle {
    #[inline(never)]
    fn drop(&mut self) {
        assert_blockable_context("NewThreadHandle::drop");
        // SAFETY: By type invariant, `self.raw` is a uniquely owned, unstarted (`Initial`),
        // non-idle `Thread` not in any wait queue, not the current thread, and never used after
        // `drop`. `assert_blockable_context` established `!ints_disabled()`,
        // `!blocking_disallowed()`, `num_spinlocks_held() == 0`, and no active
        // `ChainLockTransaction`.
        unsafe { ThreadPtr(self.raw).forget() };
    }
}

/// Owning handle to a started, non-detached kernel thread.
///
/// A `ThreadHandle` has the exact same size, alignment, and niche layout as `NonNull<Thread>`
/// (`size_of::<Option<ThreadHandle>>() == size_of::<*mut Thread>()`), so it can be stored directly
/// in `#[repr(C)]` kernel structs.
///
/// A `ThreadHandle` must be explicitly consumed before it is dropped by calling [`Self::join`],
/// [`Self::join_deadline`] (until `Ok`), [`Self::detach`], or [`Self::leak`]. Dropping an
/// unconsumed `ThreadHandle` panics rather than silently blocking inside a spinlock or
/// IRQ-off context, deadlocking on an unsignaled stop condition, or leaking the thread.
#[repr(transparent)]
#[must_use = "a ThreadHandle must be joined, detached, or leaked before being dropped"]
#[derive(Debug)]
pub struct ThreadHandle {
    // Safety invariant: `raw` uniquely owns a heap-allocated (`THREAD_FLAG_FREE_STRUCT`),
    // non-idle kernel `Thread` that has already been resumed (never in `Initial`), has not been
    // detached, joined, or forgotten, and stays linked in `THREAD_LIST` until consumed.
    raw: NonNull<Thread>,
}

zr::static_assert!(size_of::<ThreadHandle>() == size_of::<*mut Thread>());
zr::static_assert!(align_of::<ThreadHandle>() == align_of::<*mut Thread>());
zr::static_assert!(size_of::<Option<ThreadHandle>>() == size_of::<*mut Thread>());
zr::static_assert!(align_of::<Option<ThreadHandle>>() == align_of::<*mut Thread>());

// SAFETY: `ThreadHandle` uniquely owns a started, non-detached, heap-allocated
// (`kalloc::DefaultAllocator`) kernel `Thread` containing no thread-local state bound to the
// handle's current thread; joining, detaching, or leaking the handle may happen from any kernel
// thread (other than the thread itself for `join`/`join_deadline`, which panics).
unsafe impl Send for ThreadHandle {}
// SAFETY: `ThreadHandle` has no interior mutability; its only `&self` operations (`as_raw` and
// `Debug::fmt`) copy/format the `NonNull<Thread>` pointer without dereferencing `self.raw`, and
// `raw` stays alive while `&self` is borrowed because teardown requires consuming `self` by value
// and the thread is not detached.
unsafe impl Sync for ThreadHandle {}

impl ThreadHandle {
    /// Returns a non-owning raw [`ThreadPtr`] to the underlying thread.
    ///
    /// Lifecycle ownership remains with `self`; callers must not pass the returned pointer to
    /// `join`, `detach`, or `forget` while `self` is alive.
    #[inline]
    pub const fn as_raw(&self) -> ThreadPtr {
        ThreadPtr(self.raw)
    }

    /// Waits indefinitely for the thread to exit, releases its resources, and returns its exit
    /// code.
    ///
    /// Because a `ThreadHandle` exclusively owns a started, non-detached thread and
    /// `TaskState::join` waits uninterruptibly, an infinite join cannot fail unless an `unsafe`
    /// bypass detached the thread externally (in which case this panics).
    ///
    /// # Panics
    ///
    /// Panics if called on the thread itself, if interrupts are disabled, if blocking is
    /// disallowed, if any spinlock or active `ChainLockTransaction` is held, or if the thread was
    /// detached externally via `unsafe`.
    #[inline(never)]
    pub fn join(self) -> i32 {
        assert_blockable_context("ThreadHandle::join");
        if self.raw.as_ptr() == current_get() {
            core::hint::cold_path();
            panic_invalid_context("ThreadHandle::join", "called on current thread");
        }
        let raw = self.leak();
        // SAFETY: `raw` was uniquely owned by `self` (started, non-detached, not joined or
        // forgotten), is not the current thread (asserted above), no `&Thread` borrow exists, and
        // `assert_blockable_context` established `!ints_disabled()`, `!blocking_disallowed()`,
        // `num_spinlocks_held() == 0` (excluding `get_list_lock()`), and no active
        // `ChainLockTransaction` or thread lock.
        match unsafe { raw.join(InstantMono::INFINITE) } {
            Ok(retcode) => retcode,
            Err(status) => {
                core::hint::cold_path();
                panic_unexpected_status(
                    "infinite join on a non-detached ThreadHandle failed",
                    status,
                );
            }
        }
    }

    /// Waits until `deadline` for the thread to exit, releasing its resources and returning its
    /// exit code on success.
    ///
    /// If `deadline` expires before the thread exits, returns `Err(TimedOut(self))` with
    /// ownership of the still-live `ThreadHandle` intact.
    ///
    /// # Panics
    ///
    /// Panics if called on the thread itself, if interrupts are disabled, if blocking is
    /// disallowed, if any spinlock or active `ChainLockTransaction` is held, or if the thread was
    /// detached externally via `unsafe`.
    #[inline(never)]
    pub fn join_deadline(self, deadline: InstantMono) -> Result<i32, TimedOut<Self>> {
        assert_blockable_context("ThreadHandle::join_deadline");
        // SAFETY: `assert_blockable_context` established `!ints_disabled()`,
        // `!blocking_disallowed()`, `num_spinlocks_held() == 0`, and no active
        // `ChainLockTransaction`.
        unsafe { self.join_deadline_unchecked(deadline, "ThreadHandle::join_deadline") }
    }

    /// Like [`Self::join_deadline`], for callers that have already verified blockable context
    /// (`!ints_disabled()`, `!blocking_disallowed()`, `num_spinlocks_held() == 0`, no active
    /// `ChainLockTransaction`).
    ///
    /// # Safety
    ///
    /// The caller must be in a blockable context (`!ints_disabled()`, `!blocking_disallowed()`,
    /// `num_spinlocks_held() == 0`, and no active `ChainLockTransaction`).
    ///
    /// # Panics
    ///
    /// Panics if called on the thread itself, or if the thread was detached externally via
    /// `unsafe`.
    #[inline]
    pub(super) unsafe fn join_deadline_unchecked(
        self,
        deadline: InstantMono,
        op: &str,
    ) -> Result<i32, TimedOut<Self>> {
        if self.raw.as_ptr() == current_get() {
            core::hint::cold_path();
            panic_invalid_context(op, "called on current thread");
        }
        let raw = ThreadPtr(self.raw);
        let this = ManuallyDrop::new(self);
        // SAFETY: `raw` was uniquely owned by `self` (started, non-detached, not joined or
        // forgotten), is not the current thread (asserted above), no `&Thread` borrow exists, and
        // caller guarantees `!ints_disabled()`, `!blocking_disallowed()`,
        // `num_spinlocks_held() == 0` (excluding `get_list_lock()`), and no active
        // `ChainLockTransaction` or thread lock. If `join` returns `Err(Status::TIMED_OUT)`, the
        // thread was not freed and remains uniquely owned by `this`.
        match unsafe { raw.join(deadline) } {
            Ok(retcode) => Ok(retcode),
            Err(Status::TIMED_OUT) => {
                core::hint::cold_path();
                Err(TimedOut::new(ManuallyDrop::into_inner(this)))
            }
            Err(status) => {
                core::hint::cold_path();
                panic_unexpected_status(
                    "timed join on a non-detached ThreadHandle failed with unexpected status",
                    status,
                );
            }
        }
    }

    /// Detaches the thread so its resources are released automatically once it exits.
    ///
    /// If the thread has already exited, this synchronously frees its resources before returning.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, if blocking is disallowed, if any spinlock or active
    /// `ChainLockTransaction` is held, or if the thread was detached externally via `unsafe`.
    #[inline(never)]
    pub fn detach(self) {
        assert_blockable_context("ThreadHandle::detach");
        let raw = self.leak();
        // SAFETY: `raw` was uniquely owned by `self` (non-detached, not joined or forgotten),
        // `assert_blockable_context` established `!ints_disabled()`, `!blocking_disallowed()`,
        // `num_spinlocks_held() == 0` (excluding `get_list_lock()`), and no active
        // `ChainLockTransaction` or thread lock (required if the thread has already exited and
        // `detach` synchronously frees it), and `raw` is not used afterwards.
        if let Err(status) = unsafe { raw.detach() } {
            core::hint::cold_path();
            panic_unexpected_status("detach on a uniquely owned ThreadHandle failed", status);
        }
    }

    /// Consumes this handle without joining or detaching the thread and returns the raw
    /// [`ThreadPtr`].
    ///
    /// Intended for forever-running kernel singletons whose `ThreadPtr` is retained for crash
    /// dumps (e.g. `MemoryWatchdog`, `Scanner`) or FFI ownership handoff.
    #[inline]
    pub fn leak(self) -> ThreadPtr {
        let this = ManuallyDrop::new(self);
        ThreadPtr(this.raw)
    }
}

impl Drop for ThreadHandle {
    #[cold]
    #[inline(never)]
    fn drop(&mut self) {
        // SAFETY: By type invariant, `self.raw` points to a valid, live, non-detached `Thread`
        // that cannot be destroyed while `self` is alive; `ThreadPtr::tid` reads `tid` via
        // `Thread::tid_ptr` without forming a whole-struct `&Thread`.
        let tid = unsafe { self.as_raw().tid() };
        panic!("ThreadHandle dropped without calling join(), detach(), or leak() (tid={})", tid);
    }
}

/// Builder for configuring and creating kernel threads.
#[must_use = "ThreadBuilder does nothing until create_raw is called"]
#[derive(Debug)]
pub struct ThreadBuilder<'a> {
    name: &'a [u8],
}

impl<'a> ThreadBuilder<'a> {
    /// Starts configuring a new kernel thread with UTF-8 `name` and [`DEFAULT_PRIORITY`].
    #[inline(always)]
    pub const fn new(name: &'a str) -> Self {
        Self::new_bytes(name.as_bytes())
    }

    /// Starts configuring a new kernel thread with raw byte `name` and [`DEFAULT_PRIORITY`].
    #[inline(always)]
    pub const fn new_bytes(name: &'a [u8]) -> Self {
        Self { name }
    }

    /// Creates a [`NewThreadHandle`] executing raw entry point `entry(arg)`.
    ///
    /// # Errors
    ///
    /// Returns [`Status::NO_MEMORY`] (or the underlying `OwnedWaitQueuePool` / kernel stack
    /// initialization error) if thread allocation fails.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `entry` and `arg` are valid and sound to execute on the newly created kernel thread when
    ///   it is later resumed.
    /// - Any state referenced by `arg` remains valid for as long as the thread executes: until the
    ///   thread is joined (if resumed via [`NewThreadHandle::resume`]), or until the thread
    ///   finishes accessing it if detached (via [`NewThreadHandle::detach_and_resume`] or
    ///   [`ThreadHandle::detach`]), leaked (via [`ThreadHandle::leak`] or `core::mem::forget`), or
    ///   transferred via [`NewThreadHandle::into_raw`].
    /// - If `entry` returns (rather than diverging or calling `current_exit` itself), it returns
    ///   in normal running kernel thread context with interrupts enabled, blocking permitted
    ///   (`!blocking_disallowed()`), no locks, spinlocks, or `ChainLockTransaction` held, and no
    ///   aliasing references to an active `DeferredDeleteScope` (as required by `current_exit`).
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, if blocking is disallowed, if any spinlock is held, or
    /// if a `ChainLockTransaction` is active on the current CPU.
    #[inline(always)]
    pub unsafe fn create_raw(
        self,
        entry: unsafe extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> Result<NewThreadHandle, Status> {
        // SAFETY: Forwarded from the caller; `NewThreadHandle::create_raw` checks blockable
        // context.
        unsafe { NewThreadHandle::create_raw(self.name, entry, arg) }
    }
}
