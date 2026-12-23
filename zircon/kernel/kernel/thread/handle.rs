// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::lifecycle::{DEFAULT_PRIORITY, create_etc};
use super::preempt::preempt_hard_disabled;
use super::{ContextSwitchFn, MigrateFn, Thread, ThreadName, ThreadPtr};
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{blocking_disallowed, curr_cpu_num, ints_disabled};
use crate::backtrace::Backtrace;
use crate::kconcurrent::assert_no_transaction_active;
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::{HIGHEST_PRIORITY, LOWEST_PRIORITY};
use crate::kernel::types::{cpu_mask_t, cpu_num_t};
use crate::platform_rs::timer::{DurationMono, InstantMono};
use crate::vm::vm_aspace::VmAspace;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::fmt;
use core::mem::{ManuallyDrop, MaybeUninit, align_of, size_of};
use core::ptr::NonNull;
use kalloc::prelude::*;
use zx_status::Status;
use zx_types::zx_koid_t;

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

/// Verifies that a returning kernel thread entry point leaves the current CPU in normal blockable
/// thread context suitable for `rust_thread_trampoline` -> `current_exit`.
///
/// # Safety-usable invariant
///
/// If this function returns normally:
///
/// - `!ints_disabled()`, `!blocking_disallowed()`, and `num_spinlocks_held() == 0`.
/// - No `ChainLockTransaction` (and therefore no `Thread` chain lock) is active on the current CPU.
#[inline(never)]
pub(super) fn assert_thread_exit_context(op: &str) {
    if ints_disabled() || blocking_disallowed() || num_spinlocks_held() != 0 {
        core::hint::cold_path();
        panic_invalid_context(
            op,
            "returned with interrupts disabled, blocking disallowed, or spinlocks held",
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
pub(in crate::kernel) fn assert_scheduler_op_context(op: &str) {
    if num_spinlocks_held() != 0 || (blocking_disallowed() && !preempt_hard_disabled()) {
        core::hint::cold_path();
        panic_invalid_context(
            op,
            "called while holding a spinlock or with blocking disallowed and preemption enabled",
        );
    }
    assert_no_transaction_active();
}

/// Verifies that no CPU's scheduler `queue_lock_` is held on the current CPU.
#[inline]
pub(super) fn assert_no_queue_lock_held(op: &str) {
    if num_spinlocks_held() != 0 {
        core::hint::cold_path();
        assert_no_queue_lock_held_slow(op);
    }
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
// SAFETY: All `&self` methods access atomic fields lock-free or synchronize via `Thread`'s chain
// lock / `THREAD_LIST` lock, `attach_aspace` requires `&mut self`, the private `as_thread` exposes
// only `&Thread` (and `Thread: Sync`), and `raw` stays alive while `&self` is borrowed because all
// consuming transitions take `self` by value.
unsafe impl Sync for NewThreadHandle {}

impl NewThreadHandle {
    /// Shared non-generic core of [`ThreadBuilder::create_raw`]: checks blockable context and
    /// creates an unstarted kernel thread without spilling unused optional builder fields onto the
    /// caller's stack.
    ///
    /// Passing `custom_profile` as `Option<&scheduler::BaseProfile>` alongside `priority` keeps
    /// all arguments in scalar registers on both x86_64 and aarch64.
    ///
    /// # Safety
    ///
    /// Same as [`ThreadBuilder::create_raw`].
    ///
    /// If these preconditions hold and this function returns `Ok`, the returned `NewThreadHandle`
    /// is in `ThreadStateKind::Initial` with no migration or context-switch callback registered
    /// yet, and the current CPU remains in blockable context (`!ints_disabled()`,
    /// `!blocking_disallowed()`, `num_spinlocks_held() == 0`, no active `ChainLockTransaction`).
    #[inline(never)]
    unsafe fn create_raw(
        name: &[u8],
        priority: i32,
        custom_profile: Option<&scheduler::BaseProfile>,
        entry: unsafe extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> Result<Self, Status> {
        assert_blockable_context("ThreadBuilder::create_raw");

        let fair_profile;
        let profile = match custom_profile {
            Some(profile) => profile,
            None => {
                fair_profile = scheduler::BaseProfile::new_fair(priority);
                &fair_profile
            }
        };

        // SAFETY: `t` is null so `create_etc` allocates a `Thread` with
        // `THREAD_FLAG_FREE_STRUCT`; `entry` and `arg` are guaranteed valid by the caller;
        // `alt_trampoline` is `None`; and `assert_blockable_context` established
        // `!ints_disabled()`, `!blocking_disallowed()`, `num_spinlocks_held() == 0`, and no active
        // `ChainLockTransaction`.
        let ptr =
            unsafe { create_etc(core::ptr::null_mut(), name, Some(entry), arg, profile, None) }?;

        // `create_etc` with null `t` returned a uniquely owned heap-allocated `Thread` in
        // `ThreadStateKind::Initial` linked in `THREAD_LIST` with no attached `VmAspace` or
        // `ThreadDispatcher`, and the caller's `# Safety` contract guarantees `entry`/`arg` are
        // sound to execute and leave the thread in normal blockable context on return, satisfying
        // `NewThreadHandle`'s safety invariant.
        Ok(Self { raw: ptr.0 })
    }

    /// Returns a shared reference to the underlying `Thread`.
    ///
    /// Kept private for encapsulation so callers go through handle context checks. Sound because
    /// `self` owns a live `Thread` that cannot be destroyed while `&self` is borrowed, no `&mut
    /// Thread` exists while it is live, and every post-publication mutable field of `Thread` lives
    /// inside `UnsafeCell` (`KCell`, `zr::Opaque`) or atomics.
    #[inline]
    fn as_thread(&self) -> &Thread {
        // SAFETY: `self.raw` is non-null, aligned, and points to a live, initialized `Thread`
        // that stays alive for the entire `&self` borrow (all consuming transitions take `self`
        // by value). No `&mut Thread` exists while the thread is live, and every field mutated
        // after publication lives behind `UnsafeCell` or atomics, so concurrent `&mut` borrows of
        // interior-mutable subfields do not alias `&Thread`.
        unsafe { self.raw.as_ref() }
    }

    /// Attaches `aspace` as the active address space of this unstarted thread.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `aspace` meets the requirements that [`VmAspace::attach_to_thread`]'s `# Safety` section
    ///   places on `this`, for as long as it is assigned to the thread.
    /// - No spinlock or `ChainLockTransaction` is active on the current CPU.
    ///
    /// # Panics
    ///
    /// Panics if an address space is already attached to this thread.
    #[inline(never)]
    unsafe fn attach_aspace_inner(&mut self, aspace: NonNull<VmAspace>) {
        assert!(
            !self.as_thread().has_aspace(),
            "NewThreadHandle::attach_aspace called when an address space is already attached"
        );
        // SAFETY: `self.raw` points to a live `Thread` that has not started running
        // (`NewThreadHandle`'s field invariant) and `&mut self` excludes concurrent attachment;
        // `aspace` meets `VmAspace::attach_to_thread`'s requirements on `this`, and no
        // `ChainLockTransaction` is active on this CPU (both per this function's `# Safety`
        // contract).
        unsafe { VmAspace::attach_to_thread(aspace, ThreadPtr(self.raw)) };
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

    /// Returns the koid (thread ID) of this thread.
    #[inline]
    pub fn tid(&self) -> zx_koid_t {
        self.as_thread().tid()
    }

    /// Returns the process koid of this thread, or `ZX_KOID_INVALID` for kernel threads.
    #[inline]
    pub fn pid(&self) -> zx_koid_t {
        self.as_thread().pid()
    }

    /// Returns a snapshot of this thread's name.
    #[inline]
    pub fn name(&self) -> ThreadName {
        self.as_thread().name()
    }

    /// Sets this thread's name (truncated to `ZX_MAX_NAME_LEN - 1` bytes plus NUL).
    #[inline]
    pub fn set_name(&self, name: &[u8]) {
        self.as_thread().set_name(name);
    }

    /// Returns the last CPU this thread ran on (`INVALID_CPU` while unstarted).
    #[inline]
    pub fn last_cpu(&self) -> cpu_num_t {
        self.as_thread().last_cpu()
    }

    /// Returns the hard CPU affinity mask of this thread.
    #[inline]
    pub fn cpu_affinity(&self) -> cpu_mask_t {
        self.as_thread().get_cpu_affinity()
    }

    /// Returns the soft CPU affinity mask of this thread.
    #[inline]
    pub fn soft_cpu_affinity(&self) -> cpu_mask_t {
        self.as_thread().get_soft_cpu_affinity()
    }

    /// Returns a snapshot of this thread's scheduling base profile.
    #[inline]
    pub fn snapshot_base_profile(&self) -> scheduler::BaseProfile {
        self.as_thread().snapshot_base_profile()
    }

    /// Returns a snapshot of this thread's scheduling effective profile.
    #[inline]
    pub fn snapshot_effective_profile(&self) -> scheduler::EffectiveProfile {
        self.as_thread().snapshot_effective_profile()
    }

    /// Dumps diagnostic information about this thread to the kernel console.
    #[inline]
    pub fn dump(&self, full: bool) {
        self.as_thread().dump(full);
    }

    /// Sets the hard CPU affinity mask of this thread and returns its previous mask.
    pub fn set_cpu_affinity(&self, affinity: cpu_mask_t) -> cpu_mask_t {
        assert!(affinity != 0, "NewThreadHandle::set_cpu_affinity mask must be non-zero");
        assert_scheduler_op_context("NewThreadHandle::set_cpu_affinity");
        // SAFETY: `self` owns a live `Thread` and scheduler op context is verified above.
        unsafe { ThreadPtr(self.raw).set_cpu_affinity(affinity) }
    }

    /// Sets the soft CPU affinity mask of this thread and returns its previous mask.
    pub fn set_soft_cpu_affinity(&self, affinity: cpu_mask_t) -> cpu_mask_t {
        assert_scheduler_op_context("NewThreadHandle::set_soft_cpu_affinity");
        // SAFETY: `self` owns a live `Thread` and scheduler op context is verified above.
        unsafe { ThreadPtr(self.raw).set_soft_cpu_affinity(affinity) }
    }

    /// Sets the scheduling base profile of this thread.
    pub fn set_base_profile(&self, profile: &scheduler::BaseProfile) {
        self.as_thread().set_base_profile(profile);
    }

    /// Sets or clears the migration callback invoked when this thread migrates or exits.
    pub fn set_migrate_fn(&self, migrate_fn: Option<MigrateFn>) {
        assert_blockable_context("NewThreadHandle::set_migrate_fn");
        // SAFETY: `self` is an unstarted `Thread` in `THREAD_LIST` and context is blockable.
        unsafe { self.as_thread().set_migrate_fn_inner(migrate_fn, false) };
    }

    /// Sets or clears the context-switch callback for this thread.
    pub fn set_context_switch_fn(&self, context_switch_fn: Option<ContextSwitchFn>) {
        assert_blockable_context("NewThreadHandle::set_context_switch_fn");
        self.as_thread().set_context_switch_fn(context_switch_fn);
    }

    /// Attaches `aspace` as the active address space of this unstarted thread.
    ///
    /// # Safety
    ///
    /// Same lifetime and `VmAspace` type requirements as [`ThreadBuilder::attach_aspace`].
    pub unsafe fn attach_aspace(&mut self, aspace: NonNull<VmAspace>) {
        if num_spinlocks_held() != 0 {
            core::hint::cold_path();
            panic_invalid_context(
                "NewThreadHandle::attach_aspace",
                "called while holding a spinlock",
            );
        }
        assert_no_transaction_active();
        // SAFETY: `aspace` meets `attach_aspace_inner`'s contract per caller; context checked.
        unsafe { self.attach_aspace_inner(aspace) };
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
// SAFETY: All `&self` methods access atomic fields lock-free or synchronize via `Thread`'s chain
// lock, `set_migrate_fn` requires `&mut self`, no escaping `&Thread` reference is ever handed out,
// and `raw` stays alive while `&self` is borrowed because teardown requires consuming `self` by
// value and the thread is not detached.
unsafe impl Sync for ThreadHandle {}

impl ThreadHandle {
    /// Returns a shared reference to the underlying `Thread`.
    ///
    /// Kept private for encapsulation so callers go through handle context checks. Sound because
    /// `self` owns a live `Thread` that cannot be destroyed while `&self` is borrowed, no `&mut
    /// Thread` exists while it is live, and every post-publication mutable field of `Thread` lives
    /// inside `UnsafeCell` (`KCell`, `zr::Opaque`) or atomics.
    #[inline]
    fn as_thread(&self) -> &Thread {
        // SAFETY: `self.raw` is non-null, aligned, and points to a live, initialized `Thread`
        // that stays alive for the entire `&self` borrow (all consuming transitions take `self`
        // by value). No `&mut Thread` exists while the thread is live, and every field mutated
        // after publication lives behind `UnsafeCell` or atomics, so concurrent `&mut` borrows of
        // interior-mutable subfields do not alias `&Thread`.
        unsafe { self.raw.as_ref() }
    }

    /// Attaches `aspace` as the active address space of this unstarted thread.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `aspace` meets the requirements that [`VmAspace::attach_to_thread`]'s `# Safety` section
    ///   places on `this`, for as long as it is assigned to the thread.
    /// - No spinlock or `ChainLockTransaction` is active on the current CPU.
    ///
    /// # Panics
    ///
    /// Panics if an address space is already attached to this thread.
    #[inline(never)]
    unsafe fn attach_aspace_inner(&mut self, aspace: NonNull<VmAspace>) {
        assert!(
            !self.as_thread().has_aspace(),
            "NewThreadHandle::attach_aspace called when an address space is already attached"
        );
        // SAFETY: `self.raw` points to a live `Thread` that has not started running
        // (`NewThreadHandle`'s field invariant) and `&mut self` excludes concurrent attachment;
        // `aspace` meets `VmAspace::attach_to_thread`'s requirements on `this`, and no
        // `ChainLockTransaction` is active on this CPU (both per this function's `# Safety`
        // contract).
        unsafe { VmAspace::attach_to_thread(aspace, ThreadPtr(self.raw)) };
    }

    /// Returns a non-owning raw [`ThreadPtr`] to the underlying thread.
    ///
    /// Lifecycle ownership remains with `self`; callers must not pass the returned pointer to
    /// `join`, `detach`, or `forget` while `self` is alive.
    #[inline]
    pub const fn as_raw(&self) -> ThreadPtr {
        ThreadPtr(self.raw)
    }

    /// Returns the koid (thread ID) of this thread.
    #[inline]
    pub fn tid(&self) -> zx_koid_t {
        self.as_thread().tid()
    }

    /// Returns the process koid of this thread, or `ZX_KOID_INVALID` for kernel threads.
    #[inline]
    pub fn pid(&self) -> zx_koid_t {
        self.as_thread().pid()
    }

    /// Returns a snapshot of this thread's name.
    #[inline]
    pub fn name(&self) -> ThreadName {
        self.as_thread().name()
    }

    /// Sets this thread's name (truncated to `ZX_MAX_NAME_LEN - 1` bytes plus NUL).
    #[inline]
    pub fn set_name(&self, name: &[u8]) {
        self.as_thread().set_name(name);
    }

    /// Returns `true` if the thread is currently blocked in a wait queue.
    #[inline]
    pub fn is_blocked(&self) -> bool {
        self.as_thread().is_blocked()
    }

    /// Returns the last CPU this thread ran on, or `INVALID_CPU` if it has never run.
    #[inline]
    pub fn last_cpu(&self) -> cpu_num_t {
        self.as_thread().last_cpu()
    }

    /// Returns the total time this thread has spent running on a CPU.
    #[inline]
    pub fn runtime(&self) -> DurationMono {
        self.as_thread().runtime()
    }

    /// Returns both the thread's total runtime and the last CPU it ran on under one lock
    /// acquisition.
    #[inline]
    pub fn runtime_and_last_cpu(&self) -> (DurationMono, cpu_num_t) {
        self.as_thread().runtime_and_last_cpu()
    }

    /// Returns the hard CPU affinity mask of this thread.
    #[inline]
    pub fn cpu_affinity(&self) -> cpu_mask_t {
        self.as_thread().get_cpu_affinity()
    }

    /// Returns the soft CPU affinity mask of this thread.
    #[inline]
    pub fn soft_cpu_affinity(&self) -> cpu_mask_t {
        self.as_thread().get_soft_cpu_affinity()
    }

    /// Returns a snapshot of this thread's scheduling base profile.
    #[inline]
    pub fn snapshot_base_profile(&self) -> scheduler::BaseProfile {
        self.as_thread().snapshot_base_profile()
    }

    /// Returns a snapshot of this thread's scheduling effective profile.
    #[inline]
    pub fn snapshot_effective_profile(&self) -> scheduler::EffectiveProfile {
        self.as_thread().snapshot_effective_profile()
    }

    /// Dumps diagnostic information about this thread to the kernel console.
    #[inline]
    pub fn dump(&self, full: bool) {
        self.as_thread().dump(full);
    }

    /// Captures a backtrace for this thread into `out_bt` if it is blocked, sleeping, or
    /// suspended (otherwise resets `out_bt` to empty).
    #[inline]
    pub fn get_backtrace(&self, out_bt: &mut Backtrace) {
        self.as_thread().get_backtrace(out_bt);
    }

    /// Sets the hard CPU affinity mask of this thread and returns its previous mask.
    pub fn set_cpu_affinity(&self, affinity: cpu_mask_t) -> cpu_mask_t {
        assert!(affinity != 0, "ThreadHandle::set_cpu_affinity mask must be non-zero");
        assert_scheduler_op_context("ThreadHandle::set_cpu_affinity");
        // SAFETY: `self` owns a live `Thread` and scheduler op context is verified above.
        unsafe { ThreadPtr(self.raw).set_cpu_affinity(affinity) }
    }

    /// Sets the soft CPU affinity mask of this thread and returns its previous mask.
    pub fn set_soft_cpu_affinity(&self, affinity: cpu_mask_t) -> cpu_mask_t {
        assert_scheduler_op_context("ThreadHandle::set_soft_cpu_affinity");
        // SAFETY: `self` owns a live `Thread` and scheduler op context is verified above.
        unsafe { ThreadPtr(self.raw).set_soft_cpu_affinity(affinity) }
    }

    /// Sets the scheduling base profile of this thread.
    pub fn set_base_profile(&self, profile: &scheduler::BaseProfile) {
        self.as_thread().set_base_profile(profile);
    }

    /// Sets or clears the migration callback invoked when this thread migrates or exits.
    ///
    /// Requires clearing any existing callback with `None` before installing a new `Some`
    /// callback to avoid racing an in-progress CPU migration.
    pub fn set_migrate_fn(&mut self, migrate_fn: Option<MigrateFn>) {
        assert_blockable_context("ThreadHandle::set_migrate_fn");
        // SAFETY: `self` owns a live `Thread` in `THREAD_LIST` and context is blockable.
        unsafe { self.as_thread().set_migrate_fn_inner(migrate_fn, true) };
    }

    /// Sets or clears the context-switch callback for this thread.
    pub fn set_context_switch_fn(&self, context_switch_fn: Option<ContextSwitchFn>) {
        assert_blockable_context("ThreadHandle::set_context_switch_fn");
        self.as_thread().set_context_switch_fn(context_switch_fn);
    }

    /// Delivers a kill signal to this thread.
    #[inline(never)]
    pub fn kill(&self) {
        assert_no_preemptible_spinlock("ThreadHandle::kill");
        // SAFETY: `self` owns a live, non-idle `Thread` and reschedule context is verified above.
        unsafe { ThreadPtr(self.raw).kill() };
    }

    /// Delivers a suspend signal to this thread (`Err(Status::BAD_STATE)` if already exited).
    #[inline(never)]
    pub fn suspend(&self) -> Result<(), Status> {
        assert_no_preemptible_spinlock("ThreadHandle::suspend");
        // SAFETY: `self` owns a live, non-idle `Thread` and reschedule context is verified above.
        unsafe { ThreadPtr(self.raw).suspend() }
    }

    /// Resumes this thread if it was suspended with [`Self::suspend`].
    #[inline(never)]
    pub fn resume(&self) {
        assert_no_preemptible_spinlock("ThreadHandle::resume");
        // SAFETY: `self` owns a live, non-idle `Thread` and reschedule context is verified above.
        unsafe { ThreadPtr(self.raw).resume() };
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
        let tid = self.tid();
        panic!("ThreadHandle dropped without calling join(), detach(), or leak() (tid={})", tid);
    }
}

/// Outlined cold panic for internal invariants of the generic `ThreadBuilder::run` and
/// `ThreadBuilder::spawn_detached` trampolines, shared so each monomorphization does not carry
/// its own panic formatting.
#[cold]
#[inline(never)]
fn panic_run_task_invariant(msg: &str) -> ! {
    panic!("{msg}");
}

/// Builder for configuring and creating kernel threads.
///
/// Consolidates thread name, scheduling profile/priority, hard/soft CPU affinity, migration and
/// context-switch callbacks, and optional address space attachment behind a single typestate-safe
/// API.
#[must_use = "ThreadBuilder does nothing until create_raw, create_stateless, spawn_detached, \
              or run is called"]
pub struct ThreadBuilder<'a> {
    name: &'a [u8],
    priority: i32,
    custom_profile: Option<&'a scheduler::BaseProfile>,
    hard_affinity: Option<cpu_mask_t>,
    soft_affinity: Option<cpu_mask_t>,
    migrate_fn: Option<MigrateFn>,
    context_switch_fn: Option<ContextSwitchFn>,
    // Safety invariant: if `Some(aspace)`, the caller of `attach_aspace` guaranteed that `aspace`
    // points to a valid, live, initialized, undestroyed `Type::User` or `Type::LowKernel`
    // `VmAspace` that remains undestroyed and is statically allocated or kept alive by an external
    // strong `RefPtr<VmAspace>` until the created thread is forgotten unstarted, is joined after
    // exit, or (if detached) finishes its final context switch and destruction.
    aspace: Option<NonNull<VmAspace>>,
}

impl fmt::Debug for ThreadBuilder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadBuilder")
            .field("name", &self.name)
            .field("priority", &self.custom_profile.is_none().then_some(self.priority))
            .field("has_custom_profile", &self.custom_profile.is_some())
            .field("hard_affinity", &self.hard_affinity)
            .field("soft_affinity", &self.soft_affinity)
            .field("has_migrate_fn", &self.migrate_fn.is_some())
            .field("has_context_switch_fn", &self.context_switch_fn.is_some())
            .field("has_aspace", &self.aspace.is_some())
            .finish()
    }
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
        Self {
            name,
            priority: DEFAULT_PRIORITY,
            custom_profile: None,
            hard_affinity: None,
            soft_affinity: None,
            migrate_fn: None,
            context_switch_fn: None,
            aspace: None,
        }
    }

    /// Sets a fair scheduling profile with the given `priority` (`0..=31`).
    ///
    /// Replaces any profile set earlier with [`Self::profile`]: the last of the two calls wins.
    ///
    /// # Panics
    ///
    /// Panics if `priority` is outside [`LOWEST_PRIORITY`]..=[`HIGHEST_PRIORITY`].
    #[inline(always)]
    pub const fn priority(mut self, priority: i32) -> Self {
        assert!(
            priority >= LOWEST_PRIORITY && priority <= HIGHEST_PRIORITY,
            "ThreadBuilder::priority out of range"
        );
        self.priority = priority;
        self.custom_profile = None;
        self
    }

    /// Sets an explicit scheduling base `profile` (fair or deadline).
    ///
    /// Replaces any priority set earlier with [`Self::priority`]: the last of the two calls wins.
    #[inline(always)]
    pub const fn profile(mut self, profile: &'a scheduler::BaseProfile) -> Self {
        self.custom_profile = Some(profile);
        self
    }

    /// Sets the hard CPU affinity mask before the thread starts.
    ///
    /// # Panics
    ///
    /// Panics if `mask` is `0` (and thread creation/scheduling will also panic in debug builds or
    /// when the scheduler places the thread if `mask` contains no active CPUs).
    #[inline(always)]
    pub const fn cpu_affinity(mut self, mask: cpu_mask_t) -> Self {
        assert!(mask != 0, "ThreadBuilder::cpu_affinity mask must be non-zero");
        self.hard_affinity = Some(mask);
        self
    }

    /// Sets the soft CPU affinity mask before the thread starts.
    #[inline(always)]
    pub const fn soft_cpu_affinity(mut self, mask: cpu_mask_t) -> Self {
        self.soft_affinity = Some(mask);
        self
    }

    /// Installs a migration callback before the thread starts.
    #[inline(always)]
    pub fn migrate_fn(mut self, migrate_fn: MigrateFn) -> Self {
        self.migrate_fn = Some(migrate_fn);
        self
    }

    /// Installs a context-switch callback before the thread starts.
    #[inline(always)]
    pub fn context_switch_fn(mut self, context_switch_fn: ContextSwitchFn) -> Self {
        self.context_switch_fn = Some(context_switch_fn);
        self
    }

    /// Attaches `aspace` as the thread's active address space before the thread starts.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `aspace` points to a valid, live, initialized, undestroyed `Type::User` or
    ///   `Type::LowKernel` [`VmAspace`] (never `Type::Kernel` or `Type::GuestPhysical`, as
    ///   required by `vmm::context_switch`).
    /// - `aspace` remains undestroyed and is either statically allocated (e.g., a
    ///   `Type::LowKernel` EFI address space) or kept alive by an external strong
    ///   `fbl::RefPtr<VmAspace>` reference (so `VmAspace::clone_from_ptr` /
    ///   `Thread::get_aspace_ref` may soundly increment its reference count) until the created
    ///   thread is forgotten while unstarted, is joined after exit, or (if detached via
    ///   [`NewThreadHandle::detach_and_resume`], [`Self::spawn_detached`], or
    ///   [`ThreadHandle::detach`]) has completed its final context switch and been destroyed.
    #[inline(always)]
    pub const unsafe fn attach_aspace(mut self, aspace: NonNull<VmAspace>) -> Self {
        self.aspace = Some(aspace);
        self
    }

    /// Creates a [`NewThreadHandle`] executing raw entry point `entry(arg)`.
    ///
    /// Applies any configured affinity, callbacks, and address space before returning.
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
    // Always inline so LLVM constant-folds unused `None` builder options, eliminates spilling the
    // `ThreadBuilder` struct onto the caller's stack on x86_64/aarch64, and lets `--gc-sections`
    // drop unreferenced `#[inline(never)]` option setters (e.g. `set_migrate_fn_inner`).
    #[inline(always)]
    pub unsafe fn create_raw(
        self,
        entry: unsafe extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> Result<NewThreadHandle, Status> {
        // SAFETY: Forwarded from `ThreadBuilder::create_raw`'s `# Safety` contract;
        // `NewThreadHandle::create_raw` enforces blockable context at runtime.
        let mut thread = unsafe {
            NewThreadHandle::create_raw(self.name, self.priority, self.custom_profile, entry, arg)
        }?;

        // Every setter below acts on the live, unstarted `Thread` owned by the local `thread`,
        // which stays live and linked in `THREAD_LIST` (`NewThreadHandle`'s field invariant)
        // until `thread` is returned.
        if let Some(mask) = self.hard_affinity {
            // SAFETY: `thread.raw` points to the live `Thread` owned by `thread`.
            // `NewThreadHandle::create_raw` returned in blockable context (its postcondition), so
            // no spinlock (and therefore no scheduler queue lock) is held and no
            // `ChainLockTransaction` (and therefore no thread lock) is active.
            let _ = unsafe { ThreadPtr(thread.raw).set_cpu_affinity(mask) };
        }
        if let Some(mask) = self.soft_affinity {
            // SAFETY: `thread.raw` points to the live `Thread` owned by `thread` and has no
            // migration callback registered yet (`NewThreadHandle::create_raw`'s postcondition),
            // so by `ThreadPtr::set_cpu_affinity`'s postcondition the current CPU is still in
            // blockable context: no spinlock is held and no `ChainLockTransaction` is active.
            let _ = unsafe { ThreadPtr(thread.raw).set_soft_cpu_affinity(mask) };
        }
        if let Some(migrate_fn) = self.migrate_fn {
            // SAFETY: `thread` stays linked in `THREAD_LIST` (`NewThreadHandle`'s field
            // invariant) and has no migration callback registered yet
            // (`NewThreadHandle::create_raw`'s postcondition), so by the postconditions of
            // `ThreadPtr::set_cpu_affinity` and `ThreadPtr::set_soft_cpu_affinity` the current
            // CPU is still in blockable context: no lock, spinlock, or `ChainLockTransaction` is
            // held.
            unsafe { thread.as_thread().set_migrate_fn_inner(Some(migrate_fn), false) };
        }
        if let Some(context_switch_fn) = self.context_switch_fn {
            thread.as_thread().set_context_switch_fn(Some(context_switch_fn));
        }
        if let Some(aspace) = self.aspace {
            // SAFETY: `aspace` meets `ThreadBuilder::attach_aspace`'s `# Safety` contract (the
            // `aspace` field's safety invariant), which covers what `VmAspace::attach_to_thread`
            // requires of `this`. `Thread::set_context_switch_fn` replaced no existing callback,
            // so by its `# Safety-usable invariant` (and the postconditions of the setters above)
            // the current CPU is still in blockable context: no spinlock is held and no
            // `ChainLockTransaction` is active.
            unsafe { thread.attach_aspace_inner(aspace) };
        }

        Ok(thread)
    }

    /// Creates a [`NewThreadHandle`] executing a stateless Rust function `entry` with no
    /// additional heap allocation.
    ///
    /// # Errors
    ///
    /// Returns [`Status::NO_MEMORY`] (or the underlying `OwnedWaitQueuePool` / kernel stack
    /// initialization error) if thread allocation fails.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, if blocking is disallowed, if any spinlock is held, or
    /// if a `ChainLockTransaction` is active on the current CPU.
    ///
    /// The new thread panics if `entry` returns with interrupts disabled, blocking disallowed, or
    /// a spinlock held.
    #[inline(always)]
    pub fn create_stateless(self, entry: fn() -> i32) -> Result<NewThreadHandle, Status> {
        zr::static_assert!(size_of::<fn() -> i32>() == size_of::<*mut c_void>());

        /// # Safety
        ///
        /// `arg` must have been created by casting a valid `fn() -> i32` function pointer to
        /// `*mut c_void` in [`ThreadBuilder::create_stateless`].
        unsafe extern "C" fn stateless_trampoline(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` was cast from a valid `fn() -> i32` function pointer in
            // `ThreadBuilder::create_stateless` (this function's `# Safety` contract), so
            // transmuting it back yields that same non-null function pointer. The `fn` primitive
            // documentation permits transmuting between raw pointers and function pointers where
            // the two have the same size, which is asserted above.
            let entry: fn() -> i32 =
                unsafe { core::mem::transmute::<*mut c_void, fn() -> i32>(arg) };
            let ret = entry();
            assert_thread_exit_context("ThreadBuilder::create_stateless entry");
            ret
        }

        let arg = (entry as *const ()).cast_mut().cast::<c_void>();
        // SAFETY: `arg` is `entry` cast to `*mut c_void`, as `stateless_trampoline`'s `# Safety`
        // requires, and a `fn() -> i32` is `'static`. For `create_raw`'s return-context clause:
        // `stateless_trampoline` returns only after `assert_thread_exit_context`, whose
        // safety-usable invariant gives interrupts enabled, blocking permitted, no spinlock held,
        // and no active `ChainLockTransaction`; and `entry` is safe code, while activating a
        // `DeferredDeleteScope` requires `unsafe` (`DeferredDeleteGuard::enter`).
        unsafe { self.create_raw(stateless_trampoline, arg) }
    }

    /// Creates, detaches, and resumes a kernel thread running `'static` closure `f`.
    ///
    /// Zero-sized closures (including function items and non-capturing closures) incur no extra
    /// heap allocation beyond the `Thread` itself. Capturing closures are moved into a fallible
    /// `kalloc::Box` that is freed before `f` executes (so forever-looping closures do not retain
    /// the box).
    ///
    /// # Errors
    ///
    /// Returns [`Status::NO_MEMORY`] (or the underlying thread/stack creation error) on allocation
    /// failure, freeing any allocated closure box cleanly.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, if blocking is disallowed, if any spinlock is held, or
    /// if a `ChainLockTransaction` is active on the current CPU.
    ///
    /// The new thread panics if `f` returns with interrupts disabled, blocking disallowed, or a
    /// spinlock held.
    #[inline(always)]
    pub fn spawn_detached<F>(self, f: F) -> Result<(), Status>
    where
        F: FnOnce() + Send + 'static,
    {
        if const { size_of::<F>() == 0 } {
            /// # Safety
            ///
            /// `F` must be zero-sized (`size_of::<F>() == 0`) and logical ownership of one `F`
            /// value must have been transferred to this thread by
            /// [`ThreadBuilder::spawn_detached`] (which forgets its `F` without dropping it)
            /// before this thread is resumed.
            unsafe extern "C" fn detached_zst_trampoline<F: FnOnce() + Send + 'static>(
                _arg: *mut c_void,
            ) -> i32 {
                if const { size_of::<F>() != 0 } {
                    core::hint::cold_path();
                    panic_run_task_invariant("detached_zst_trampoline called with non-ZST closure");
                }
                // SAFETY: `F` is zero-sized (`size_of::<F>() == 0`, enforced above),
                // `NonNull::<F>::dangling()` is non-null and aligned for `F` (valid for a
                // zero-sized read), and logical ownership of one initialized `F` value was
                // transferred without dropping it in `spawn_detached::<F>`.
                let func = unsafe { NonNull::<F>::dangling().as_ptr().read() };
                func();
                assert_thread_exit_context("ThreadBuilder::spawn_detached closure");
                0
            }

            // SAFETY: `detached_zst_trampoline::<F>`'s `# Safety` holds: `F` is zero-sized
            // (checked above), and ownership of `f` is transferred with `core::mem::forget`
            // below, before the thread is resumed. For `create_raw`'s return-context clause: the
            // trampoline returns only after `assert_thread_exit_context`, whose safety-usable
            // invariant gives interrupts enabled, blocking permitted, no spinlock held, and no
            // active `ChainLockTransaction`; and `F` is safe code, while activating a
            // `DeferredDeleteScope` requires `unsafe` (`DeferredDeleteGuard::enter`).
            let thread = match unsafe {
                self.create_raw(detached_zst_trampoline::<F>, core::ptr::null_mut())
            } {
                Ok(thread) => thread,
                Err(status) => {
                    core::hint::cold_path();
                    // No thread was created, so `f` is dropped here as an ordinary value.
                    return Err(status);
                }
            };
            // The unstarted thread now owns `f`: `detached_zst_trampoline::<F>` materializes and
            // consumes one `F` when it runs.
            core::mem::forget(f);
            thread.detach_and_resume();
            return Ok(());
        }

        assert_blockable_context("ThreadBuilder::spawn_detached");

        /// # Safety
        ///
        /// `arg` must be a uniquely owned pointer produced by `kalloc::Box::into_raw` on a
        /// `kalloc::Box<F>` (using `DefaultAllocator`) in [`ThreadBuilder::spawn_detached`].
        unsafe extern "C" fn detached_trampoline<F: FnOnce() + Send + 'static>(
            arg: *mut c_void,
        ) -> i32 {
            // SAFETY: `arg` was produced by `kalloc::Box::into_raw` on `Box<F>` in
            // `spawn_detached::<F>` and uniquely transferred to this thread. `MaybeUninit<F>` has
            // identical layout to `F`, so reading `F` out and dropping `boxed` frees the heap
            // allocation immediately before `f()` runs (so infinite loops do not retain it)
            // without running `F`'s destructor twice, and before `rust_thread_trampoline` enters
            // `current_exit` (which does not unwind).
            let mut boxed = unsafe { kalloc::Box::from_raw(arg.cast::<MaybeUninit<F>>()) };
            // SAFETY: `boxed` holds an initialized `F` and will not drop it because it is wrapped
            // in `MaybeUninit`.
            let func = unsafe { boxed.as_mut_ptr().read() };
            drop(boxed);
            func();
            assert_thread_exit_context("ThreadBuilder::spawn_detached closure");
            0
        }

        let boxed = kalloc::Box::try_new(f).map_err(|_| {
            core::hint::cold_path();
            Status::NO_MEMORY
        })?;
        let raw_f = kalloc::Box::into_raw(boxed);

        // SAFETY: `raw_f` is the uniquely owned `kalloc::Box::into_raw` pointer that
        // `detached_trampoline::<F>`'s `# Safety` requires, and `F: Send + 'static` lets the new
        // thread own it for as long as it runs; if `create_raw` returns `Err`, the thread never
        // starts and `raw_f` is reclaimed below. For `create_raw`'s return-context clause: the
        // trampoline returns only after `assert_thread_exit_context`, whose safety-usable
        // invariant gives interrupts enabled, blocking permitted, no spinlock held, and no active
        // `ChainLockTransaction`; and `F` is safe code, while activating a `DeferredDeleteScope`
        // requires `unsafe` (`DeferredDeleteGuard::enter`).
        let thread = match unsafe { self.create_raw(detached_trampoline::<F>, raw_f.cast()) } {
            Ok(thread) => thread,
            Err(status) => {
                core::hint::cold_path();
                // SAFETY: `create_raw` failed, so no thread ever observed `raw_f`.
                drop(unsafe { kalloc::Box::from_raw(raw_f) });
                return Err(status);
            }
        };

        thread.detach_and_resume();
        Ok(())
    }

    /// Runs closure `f` on a newly configured kernel thread, waits synchronously for it to exit,
    /// and returns its result.
    ///
    /// Stores the closure and return slot directly on the caller's stack with zero extra heap
    /// allocation, so `f` may borrow stack state from the caller without `'static`.
    ///
    /// # Errors
    ///
    /// Returns [`Status::NO_MEMORY`] (or the underlying thread/stack creation error) if thread
    /// creation fails.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are disabled, if blocking is disallowed, if any spinlock is held, or
    /// if a `ChainLockTransaction` is active on the current CPU.
    ///
    /// The new thread panics if `f` returns with interrupts disabled, blocking disallowed, or a
    /// spinlock held.
    pub fn run<F, R>(self, f: F) -> Result<R, Status>
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        zr::static_assert!(cfg!(panic = "abort"));

        struct RunTask<F, R> {
            // Safety invariant: written once before `resume()`, taken once by `run_trampoline`.
            func: UnsafeCell<Option<F>>,
            // Safety invariant: written once by `run_trampoline` before exit, read once by `run`
            // after `ThreadHandle::join()` returns (worker write happens-before join completion).
            result: UnsafeCell<Option<R>>,
        }

        /// # Safety
        ///
        /// `arg` must point to a pinned, live `RunTask<F, R>` on [`ThreadBuilder::run`]'s stack
        /// frame whose `func` and `result` cells are accessed exclusively by this worker until
        /// `ThreadHandle::join()` returns.
        unsafe extern "C" fn run_trampoline<F: FnOnce() -> R + Send, R: Send>(
            arg: *mut c_void,
        ) -> i32 {
            // SAFETY: `arg` points to `task` on `ThreadBuilder::run`'s stack frame, which stays
            // live and pinned until `ThreadHandle::join()` returns; all fields are `UnsafeCell`.
            let task = unsafe { &*arg.cast::<RunTask<F, R>>() };
            // SAFETY: Only this worker thread accesses `task.func` between `resume()` and
            // `join()`.
            let Some(func) = (unsafe { (*task.func.get()).take() }) else {
                core::hint::cold_path();
                panic_run_task_invariant("run_trampoline invoked with empty task");
            };
            let res = func();
            // SAFETY: Only this worker thread accesses `task.result` between `resume()` and
            // `join()`.
            unsafe { *task.result.get() = Some(res) };
            assert_thread_exit_context("ThreadBuilder::run closure");
            0
        }

        let task = RunTask { func: UnsafeCell::new(Some(f)), result: UnsafeCell::new(None) };
        let task_ptr = core::ptr::from_ref(&task).cast_mut().cast::<c_void>();

        // SAFETY: `task_ptr` points to `task`, which stays pinned on this stack frame until
        // `handle.join()` completes (kernel builds use `panic = "abort"`, so unwinding cannot pop
        // `task` early), and `run_trampoline::<F, R>` only accesses `task` between `resume()` and
        // `join()`, as its `# Safety` requires. For `create_raw`'s return-context clause: the
        // trampoline returns only after `assert_thread_exit_context`, whose safety-usable
        // invariant gives interrupts enabled, blocking permitted, no spinlock held, and no active
        // `ChainLockTransaction`; and `F` is safe code, while activating a `DeferredDeleteScope`
        // requires `unsafe` (`DeferredDeleteGuard::enter`).
        let unstarted = unsafe { self.create_raw(run_trampoline::<F, R>, task_ptr) }?;
        let handle = unstarted.resume();
        let _ = handle.join();

        // SAFETY: All worker writes to `task.result` happen-before `handle.join()` returns, so
        // this thread now has exclusive access to `task.result`.
        let Some(res) = (unsafe { (*task.result.get()).take() }) else {
            core::hint::cold_path();
            panic_run_task_invariant("run_trampoline always populates result");
        };
        Ok(res)
    }
}
