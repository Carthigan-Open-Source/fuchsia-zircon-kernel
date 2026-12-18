// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel timer subsystem.
//!
//! The timer subsystem allows functions to be scheduled for later execution.  Each timer object is
//! used to cause one function to be executed at a later time.
//!
//! Timer callback functions are called in interrupt context.
//!
//! Rules for Timers:
//! - Timer callbacks occur from interrupt context.
//! - Timers may be programmed or canceled from interrupt or thread context.
//! - Timers may be canceled or reprogrammed from within their callback.
//! - Setting and canceling timers is not thread safe and cannot be done concurrently.
//! - [`Timer::cancel`] may spin waiting for a pending timer to complete on another cpu.
//! - Timers aren't permanently bound to a particular CPU and may fire on a CPU other than the one
//!   on which they were set.

// TODO(https://fxbug.dev/581987928): Remove `#![coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#![coverage(off)]

use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use core::fmt::Write;
use core::mem::{align_of, size_of};
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use affine::{Ratio, Round};
use debug::ltracef;
use fbl::{DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode};
use ksync::{KCell, LockToken, kcell_init, source_tag};
use libarch::device_memory_barrier;
use libc::stdio::StringFile;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zr::static_assert;
use zx_status::Status;
use zx_types::{ZX_TIME_INFINITE, zx_duration_mono_t};

use super::deadline::{Deadline, DurationUnknown, InstantUnknown, SlackMode};
use crate::arch_rs::{curr_cpu_num, ints_disabled};
use crate::counters::define_kcounter;
use crate::kconcurrent::{ChainLock, ChainLockTransaction};
use crate::kernel::mp::{INVALID_CPU, is_cpu_online};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler;
use crate::kernel::stats::{inc_timer_ints, inc_timers};
use crate::kernel::types::cpu_num_t;
use crate::ksync_kernel::{NoIrqSavePolicy, declare_singleton_monitored_spinlock};
use crate::platform_rs::timer::{
    InstantBoot, InstantMono, InstantMonoTicks, current_boot_time, current_mono_time,
    platform_set_oneshot_timer, platform_stop_timer, timer_convert_mono_to_raw_ticks,
    timer_get_boot_ticks_offset, timer_get_ticks_to_time_ratio,
};

const LOCAL_TRACE: u32 = 0;

/// The monotonic clock (`ZX_CLOCK_MONOTONIC`); a timer on this clock is set with monotonic
/// instants.
pub const ZX_CLOCK_MONOTONIC: u32 = 0;
/// The boot clock (`ZX_CLOCK_BOOT`); a timer on this clock is set with boot instants.
pub const ZX_CLOCK_BOOT: u32 = 1;

// Total number of timers set. Always increasing.
define_kcounter!(TIMER_CREATED_COUNTER, "timer.created", Sum);

// Number of timers merged into an existing timer because of slack.
define_kcounter!(TIMER_COALESCED_COUNTER, "timer.coalesced", Sum);

// Number of timers that have fired (i.e. callback was invoked).
define_kcounter!(TIMER_FIRED_COUNTER, "timer.fired", Sum);

// Number of timers that were successfully canceled. Attempts to cancel a timer that is currently
// firing are not counted.
define_kcounter!(TIMER_CANCELED_COUNTER, "timer.canceled", Sum);

// TODO(https://fxbug.dev/575806167): Rust singleton spinlocks have no spin-tracing lock name, so
// spin traces do not show "timer_lock".
declare_singleton_monitored_spinlock!(
    /// The global lock guarding every [`TimerQueue`]'s timer lists and the lock-guarded state of
    /// every [`Timer`].
    TimerLock,
    cpu_align_exclusive
);
// `cpu_align_exclusive` aligns `TimerLock` to 64 bytes, which must be a full cache line.
static_assert!(crate::arch_rs::MAX_CACHE_LINE == 64);

/// The function invoked when a [`Timer`] fires.
///
/// The timer function is declared as:
///   `unsafe extern "C" fn callback(timer: *mut Timer, now: i64, arg: *mut c_void) { ... }`
// TODO(https://fxbug.dev/575806167): Drop `extern "C"` once Rust callers are updated now that
// `timer.h` and `timer_ffi.cc` are retired.
pub type Callback = unsafe extern "C" fn(timer: *mut Timer, now: i64, arg: *mut c_void);

const MAGIC: u32 = fbl::magic(b"timr");

/// The atomic types wrapped by [`TimerSyncVar`].
trait SyncVarAtomic {
    type Value: Copy;
    fn load(&self, order: Ordering) -> Self::Value;
    fn store(&self, val: Self::Value, order: Ordering);
}

impl SyncVarAtomic for AtomicU32 {
    type Value = u32;
    #[inline]
    fn load(&self, order: Ordering) -> u32 {
        AtomicU32::load(self, order)
    }
    #[inline]
    fn store(&self, val: u32, order: Ordering) {
        AtomicU32::store(self, val, order)
    }
}

impl SyncVarAtomic for AtomicBool {
    type Value = bool;
    #[inline]
    fn load(&self, order: Ordering) -> bool {
        AtomicBool::load(self, order)
    }
    #[inline]
    fn store(&self, val: bool, order: Ordering) {
        AtomicBool::store(self, val, order)
    }
}

/// `TimerSyncVar` is a small helper type used to help us follow some of the trickier rules when
/// it comes to synchronization and timer operations.  Most of timer and timer queue state is
/// protected by the global [`TimerLock`], which guarantees ordering.  There are some examples
/// which are a bit more complicated.  Consider the cancel operation.
///
/// When a timer needs to fire, the global lock is held and the timer's deadline is evaluated.  If
/// the deadline has arrived, the timer tick code will remove the timer from the appropriate
/// pending list, and then indicate that there is a callback-in-flight by setting the `active_cpu`
/// atomic to the current CPU value.  Then it drops the lock and performs the callback.  Both
/// dropping the lock and recording which cpu is handling the callback are important here because
/// the callback can choose to call into the timer's methods during the callback.  Calling "set" is
/// a good example of something someone might want to do from the timer callback.
///
/// Now consider another CPU attempting to cancel a timer T when there is a callback already in
/// flight.  Cancel is supposed to return a boolean:
///
/// 1) True means that the cancel succeeded.  The timer was canceled before any callback was made,
///    and now there is a guarantee that no callback will be made and that the timer's owner is
///    free to destroy the Timer.
/// 2) False means that the cancel failed.  When control is returned to the caller, the callback is
///    guaranteed to have finished.
///
/// So, when cancel runs, it grabs the lock and checks to see if the callback has already started.
/// If it has, then it need to drop the lock (so the timer tick code can reacquire the lock and
/// mark the callback done via `active_cpu`), _and wait for the callback to finish_.  It does this
/// by spinning on the `active_cpu` variable, read using atomic loads.
///
/// It is important, however, that when the callback has finished, that the cancel CPU is
/// guaranteed that not only is the callback done, but that all of the side effects of the callback
/// are visible to the cancel CPU.  So, it needs to load with acquire, and writes of the state (who
/// always hold the lock) need to store with release.  Anyone else reading the variable from
/// _inside_ of the lock, however, do not need to load with acquire.  The lock is already
/// satisfying any ordering requirements.
///
/// So: `TimerSyncVar` lets us control access to the two variables (`cancel` and `active_cpu`) we
/// have which are sometimes are called upon to provide synchronization guarantees without relying
/// on the guarantees provided by the lock.  It enforces the following rules, using a
/// [`TimerLock`] [`LockToken`] parameter to prove that the lock is held.
///
/// 1) Whenever a `TimerSyncVar` is written, it is always stored with release semantics, and also
///    demands that we hold the lock.
/// 2) Whenever a `TimerSyncVar` is read from inside of the lock, it is loaded with relaxed
///    semantics.  The fact that #1 happened with the lock held provides our synchronization
///    guarantees.
/// 3) Whenever a `TimerSyncVar` is read from outside of the lock, it is read using acquire
///    semantics, which should syncronize-with the release-store performed in #1.
///
/// Wrapping this all up in a type provides a good place for these rules, in addition to
/// guaranteeing that no one can make a mistake by directly accessing the actual atomic with the
/// wrong semantics.
#[repr(transparent)]
struct TimerSyncVar<A: SyncVarAtomic> {
    val: A,
}

impl<A: SyncVarAtomic> TimerSyncVar<A> {
    /// No default constructor.  Explicitly initialize your PODs folks!
    #[inline]
    const fn new(val: A) -> Self {
        Self { val }
    }

    #[inline]
    fn load_locked(&self, _token: &LockToken<'_, TimerLock>) -> A::Value {
        self.val.load(Ordering::Relaxed)
    }

    /// Loads the value with acquire semantics, for use outside of [`TimerLock`]. Calling this with
    /// the lock held is not unsound, but the acquire is redundant; use [`Self::load_locked`].
    #[inline]
    fn load_unlocked(&self) -> A::Value {
        self.val.load(Ordering::Acquire)
    }

    #[inline]
    fn store_locked(&self, val: A::Value, _token: &LockToken<'_, TimerLock>) {
        self.val.store(val, Ordering::Release);
    }
}

/// An atomically accessed, nullable [`Callback`].
#[repr(transparent)]
struct AtomicCallback(AtomicPtr<()>);

impl AtomicCallback {
    #[inline]
    fn new(callback: Option<Callback>) -> Self {
        Self(AtomicPtr::new(Self::to_ptr(callback)))
    }

    #[inline]
    fn to_ptr(callback: Option<Callback>) -> *mut () {
        callback.map_or(ptr::null_mut(), |f| f as *mut ())
    }

    #[inline]
    fn load(&self, order: Ordering) -> Option<Callback> {
        let callback = self.0.load(order);
        if callback.is_null() {
            None
        } else {
            // SAFETY: Every non-null value stored in `self.0` was converted from a valid
            // `Callback` by `to_ptr`, and function and data pointers have the same size and
            // representation on every architecture the kernel supports.
            Some(unsafe { core::mem::transmute::<*mut (), Callback>(callback) })
        }
    }

    #[inline]
    fn store(&self, callback: Option<Callback>, order: Ordering) {
        self.0.store(Self::to_ptr(callback), order);
    }

    /// Returns the address of the callback, or 0 if there is none.
    #[inline]
    fn addr(&self, order: Ordering) -> usize {
        self.0.load(order).addr()
    }
}

/// The tag of the [`TimerQueue`] lists. It is private, so a [`Timer`] can only ever be linked into
/// a [`TimerList`].
struct TimerQueueTag;

/// A kernel timer.
///
/// Timers may be removed from an arbitrary [`TimerQueue`], so they are removed from their list
/// with [`fbl::remove_from_container`].
#[derive(DoublyLinkedListContainable)]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct Timer {
    #[pin]
    #[dll_node(tag = TimerQueueTag)]
    node: DoublyLinkedListNode<Timer>,

    magic: u32,

    /// This field should be interpreted differently depending on the `clock_id` field.
    /// If `clock_id` is set to [`ZX_CLOCK_MONOTONIC`], this is a monotonic instant.
    /// If `clock_id` is set to [`ZX_CLOCK_BOOT`], this is a boot instant.
    scheduled_time: KCell<Cell<InstantUnknown>, TimerLock>,

    /// Stores the applied slack adjustment from the ideal `scheduled_time`.
    slack: KCell<Cell<DurationUnknown>, TimerLock>,

    /// `callback` and `arg` are written under [`TimerLock`] by [`Timer::set_deadline`] and
    /// [`Timer::set_oneshot_or_rearm`], snapshotted under [`TimerLock`] in
    /// [`TimerQueue::tick_internal`], and cleared without the lock at the end of [`Timer::cancel`],
    /// so they are relaxed atomics.
    callback: AtomicCallback,
    arg: AtomicPtr<c_void>,

    /// The clock this timer is set on.
    clock_id: u32,

    /// [`INVALID_CPU`], if inactive.
    active_cpu: TimerSyncVar<AtomicU32>,

    /// true if cancel is pending
    cancel: TimerSyncVar<AtomicBool>,

    /// True if a concurrent [`Timer::set_oneshot_or_rearm`] requested that this timer be re-armed
    /// once its currently executing callback returns.
    rearm: KCell<Cell<bool>, TimerLock>,
}

// `struct percpu` reserves `OpaqueStorage<72, 8>` for its `Timer` fields; `percpu.rs` also checks
// this size and alignment against the bindgen view of `struct percpu`.
static_assert!(size_of::<Timer>() == 72);
static_assert!(align_of::<Timer>() == 8);

// SAFETY: All interior mutability in `Timer` is synchronized across CPUs by `TimerLock`
// (`node`, `scheduled_time`, `slack`, `rearm`) or atomic operations (`callback`, `arg`,
// `active_cpu`, `cancel`), so transferring a `Timer` across threads is safe.
unsafe impl Send for Timer {}

// SAFETY: All interior mutability accessible through a shared `&Timer` reference is
// synchronized across CPUs: `scheduled_time`, `slack`, and `rearm` are `KCell`s guarded by
// `TimerLock`; `callback`, `arg`, `active_cpu`, and `cancel` are atomics; `magic` and `clock_id`
// are immutable after initialization; and `node` (whose `UnsafeCell`s make `Timer` `!Sync` by
// default) is private, with a private `TimerQueueTag` so external code cannot invoke
// `DoublyLinkedListContainable::get_node(&timer)` to access `node` outside `TimerLock`. Within
// this module, `node` is only modified or traversed under `TimerLock`, except for the
// `in_container()` reads during destruction in `PinnedDrop::drop` and the immediately following
// `DoublyLinkedListNode::drop`. Those drop-time reads cannot race with a remote CPU traversing
// `node` through a raw `NonNull<Timer>` in a `TimerList` because safe callers cannot link `node`,
// and `set_deadline`/`set_oneshot`/`set_oneshot_or_rearm`'s `# Safety` contract forbids dropping a
// scheduled or active `Timer` until `Timer::cancel` called from outside the callback completes
// (which establishes a happens-before edge from `TimerLock` unlinking and the `active_cpu`
// Release->Acquire synchronization). All public safe `&Timer` methods (`cancel` and `#[cfg(ktest)]
// scheduled_time_and_slack_for_test`) therefore synchronize all shared state accesses via
// `TimerLock` or atomics.
unsafe impl Sync for Timer {}

impl Timer {
    /// Creates an in-place initializer for a `Timer` on the clock `clock_id`.
    pub fn init(clock_id: u32) -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            node: DoublyLinkedListNode::new(),
            magic: MAGIC,
            scheduled_time: KCell::new(Cell::new(InstantUnknown(0))),
            slack: KCell::new(Cell::new(DurationUnknown(0))),
            callback: AtomicCallback::new(None),
            arg: AtomicPtr::new(ptr::null_mut()),
            clock_id,
            active_cpu: TimerSyncVar::new(AtomicU32::new(INVALID_CPU)),
            cancel: TimerSyncVar::new(AtomicBool::new(false)),
            rearm: KCell::new(Cell::new(false)),
        })
    }

    #[inline]
    fn as_ptr(&self) -> NonNull<Timer> {
        NonNull::from(self)
    }

    #[inline]
    fn scheduled_time<'a>(
        &'a self,
        token: &'a LockToken<'_, TimerLock>,
    ) -> &'a Cell<InstantUnknown> {
        // SAFETY: `TimerLock` is a singleton, so `token` proves that the lock guarding
        // `scheduled_time` is held.
        unsafe { self.scheduled_time.get(token) }
    }

    #[inline]
    fn slack<'a>(&'a self, token: &'a LockToken<'_, TimerLock>) -> &'a Cell<DurationUnknown> {
        // SAFETY: `TimerLock` is a singleton, so `token` proves that the lock guarding `slack` is
        // held.
        unsafe { self.slack.get(token) }
    }

    #[inline]
    fn rearm<'a>(&'a self, token: &'a LockToken<'_, TimerLock>) -> &'a Cell<bool> {
        // SAFETY: `TimerLock` is a singleton, so `token` proves that the lock guarding `rearm` is
        // held.
        unsafe { self.rearm.get(token) }
    }

    /// Programs `self` and inserts it into the current CPU's [`TimerQueue`] while holding
    /// [`TimerLock`].
    ///
    /// # Safety
    ///
    /// - `self` must be pinned in memory and not currently linked in any timer list.
    /// - Interrupts must be disabled (guaranteed by `TimerLock::lock`).
    /// - The caller must uphold the lifetime, pinning, callback, and cancellation preconditions
    ///   documented on [`Self::set_deadline`].
    unsafe fn enqueue_locked(
        &self,
        token: &mut LockToken<'_, TimerLock>,
        when: InstantUnknown,
        earliest_deadline: InstantUnknown,
        latest_deadline: InstantUnknown,
        callback: Callback,
        arg: *mut c_void,
    ) {
        // Set up the structure.
        self.scheduled_time(token).set(when);
        self.callback.store(Some(callback), Ordering::Relaxed);
        self.arg.store(arg, Ordering::Relaxed);
        self.cancel.store_locked(false, token);
        self.rearm(token).set(false);
        // We don't need to modify active_cpu because it is managed by timer_tick().

        ltracef!("scheduled time {}\n", self.scheduled_time(token).get().0);

        let timer_queue = &PerCpu::get_current().timer_queue;
        // SAFETY: `self` is not in any list, and the caller's `# Safety` contract guarantees that
        // it remains pinned, initialized, live, and free of `&mut Timer` aliases until
        // `Timer::cancel` called from outside `callback` returns (which cannot happen while `self`
        // is still linked in a list).
        unsafe { timer_queue.insert(token, self, earliest_deadline, latest_deadline) };

        match self.clock_id {
            ZX_CLOCK_MONOTONIC => {
                let timer_list = TimerQueue::list(&timer_queue.monotonic_timer_list, token);
                if timer_list.front().is_some_and(|t| ptr::eq(t, self)) {
                    // SAFETY: `timer_queue` is the current CPU's queue, and the caller guarantees
                    // interrupts are disabled while `TimerLock` is held.
                    unsafe { timer_queue.update_platform_timer_mono(InstantMono(when.0)) };
                }
            }
            ZX_CLOCK_BOOT => {
                let timer_list = TimerQueue::list(&timer_queue.boot_timer_list, token);
                if timer_list.front().is_some_and(|t| ptr::eq(t, self)) {
                    // SAFETY: `timer_queue` is the current CPU's queue, and the caller guarantees
                    // interrupts are disabled while `TimerLock` is held.
                    unsafe { timer_queue.update_platform_timer_boot(InstantBoot(when.0)) };
                }
            }
            _ => {}
        }
        TIMER_CREATED_COUNTER.add(1);
    }

    /// Set up a timer that executes once
    ///
    /// This function specifies a callback function to be run after a specified
    /// deadline passes. The function will be called one time.
    ///
    /// - `deadline`: specifies when the timer should be executed
    /// - `callback`: the [`Callback`] function to call when the timer expires
    /// - `arg`: the argument to pass to the callback
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `self` remains pinned in memory, initialized, live (not dropped, moved, or deallocated),
    ///   and free of any `&mut Timer` or `Pin<&mut Timer>` aliases either for `'static` or until
    ///   [`Self::cancel`] called from outside `callback` returns (extending across any re-arming
    ///   performed from within `callback`). Calling [`Self::cancel`] from inside `callback`
    ///   returns `false` without waiting for `TimerQueue::tick_internal` to finish clearing
    ///   `active_cpu` after `callback` returns, so it does not end this obligation.
    /// - `(callback, arg)` is sound to invoke as `callback(self_ptr, now, arg)` on any CPU in
    ///   interrupt context when the timer fires (this type never dereferences `arg` and forwards
    ///   it verbatim). In particular, whatever validity, liveness, alignment, initialization, and
    ///   cross-CPU synchronization invariants `callback` requires of `arg` must hold whenever
    ///   `callback` may execute, and `callback` must:
    ///   - leave interrupts disabled upon return;
    ///   - not leave [`TimerLock`] held or a [`ChainLockTransaction`] active upon return;
    ///   - not unwind across the `extern "C"` boundary;
    ///   - not create an `&mut Timer` reference from `timer`, mutate non-`UnsafeCell` bytes of
    ///     `timer`, or drop or move `timer`.
    /// - Neither [`Self::set_deadline`], [`Self::set_oneshot`], nor [`Self::cancel`] is called
    ///   concurrently on `self` (except from within `callback` itself; in particular, an
    ///   in-callback [`Self::set_deadline`] or [`Self::set_oneshot`] may run concurrently with an
    ///   external [`Self::cancel`]).
    ///
    /// If these preconditions hold, when the timer fires `callback` is invoked once for `self` in
    /// interrupt context with interrupts and preemption disabled, [`TimerLock`] not held on the
    /// current CPU, and no [`ChainLockTransaction`] active on the current CPU. It receives `self`
    /// as its first argument (non-null, properly aligned for [`Timer`], initialized, and live for
    /// the duration of the callback with no active mutable references) and `arg` as its third
    /// argument. All memory accesses preceding this call happen-before `callback` executes. If
    /// entered with interrupts disabled, this call keeps interrupts disabled throughout and leaves
    /// [`TimerLock`] unlocked upon return. If every callback invocation on `self` also keeps
    /// interrupts disabled throughout, no two callback invocations execute concurrently for the
    /// same `Timer` (including when re-armed from within a callback).
    pub unsafe fn set_deadline(
        self: Pin<&Self>,
        deadline: &Deadline,
        callback: Callback,
        arg: *mut c_void,
    ) {
        let this = self.get_ref();
        ltracef!(
            "timer {:p} deadline.when {} deadline.slack.amount {} deadline.slack.mode {} \
             callback {} arg {:p}\n",
            this,
            deadline.when().0,
            deadline.slack().amount().0,
            deadline.slack().mode() as u32,
            PrintfPtr((callback as *const ()).addr()),
            arg
        );

        debug_assert!(this.magic == MAGIC);
        debug_assert!(deadline.slack().mode() as u32 <= SlackMode::Late as u32);
        debug_assert!(deadline.slack().amount().0 >= 0);

        let latest_deadline = deadline.latest();
        let earliest_deadline = deadline.earliest();

        ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
        let token = guard.as_mut().token_mut();

        if this.node.in_container() {
            panic!("timer {:p} already in list\n", this);
        }

        let cpu = curr_cpu_num();
        let active_cpu = this.active_cpu.load_locked(token);

        let currently_active = active_cpu == cpu;
        if currently_active {
            // The timer is active on our own cpu, we must be inside the callback.
            if this.cancel.load_locked(token) {
                return;
            }
        } else if active_cpu != INVALID_CPU {
            panic!("timer {:p} currently active on a different cpu {}\n", this, active_cpu);
        }

        // SAFETY: `this` is pinned (`Pin<&Self>`), not in any list (checked above), `TimerLock`
        // keeps interrupts disabled, and the caller upholds `set_deadline`'s `# Safety` contract.
        unsafe {
            this.enqueue_locked(
                token,
                deadline.when(),
                earliest_deadline,
                latest_deadline,
                callback,
                arg,
            )
        };
    }

    /// Equivalent to [`Self::set_deadline`] with no slack.
    ///
    /// The deadline parameter should be interpreted differently depending on the clock of the
    /// timer. If the clock is [`ZX_CLOCK_MONOTONIC`], deadline is a monotonic instant. If the
    /// clock is [`ZX_CLOCK_BOOT`], deadline is a boot instant.
    ///
    /// # Safety
    ///
    /// Same as [`Self::set_deadline`].
    #[inline]
    pub unsafe fn set_oneshot(
        self: Pin<&Self>,
        deadline: i64,
        callback: Callback,
        arg: *mut c_void,
    ) {
        let dl = Deadline::no_slack(InstantUnknown(deadline));
        // SAFETY: The caller guarantees the safety preconditions of `set_deadline`.
        unsafe {
            self.set_deadline(&dl, callback, arg);
        }
    }

    /// Arms a oneshot timer with no slack if it is idle, coalesces if it is already queued, or
    /// records a deferred re-arm under [`TimerLock`] if its callback is currently active on any
    /// CPU.
    ///
    /// Unlike [`Self::set_deadline`] and [`Self::set_oneshot`], this method is safe to call
    /// concurrently from multiple CPUs or while `callback` is executing (or returning) on another
    /// CPU:
    ///
    /// - If `self` is already queued in a [`TimerQueue`], the pending firing is guaranteed to run
    ///   after this call returns, so this call is a no-op (preserving the existing queued deadline,
    ///   callback, and argument).
    /// - If `self` is currently active on any CPU (`active_cpu != INVALID_CPU`), `TimerQueue`
    ///   re-queues `self` under [`TimerLock`] as soon as the active callback returns (unless
    ///   canceled first), clamping any already-elapsed deadline to `now + 1` so the current tick
    ///   loop can exit and reprogram the platform timer. If another re-arm is already pending, the
    ///   earlier deadline is retained.
    /// - Otherwise (`self` is idle), `self` is queued on the current CPU's [`TimerQueue`].
    ///
    /// # Safety
    ///
    /// The caller must uphold the lifetime, pinning, and `(callback, arg)` preconditions of
    /// [`Self::set_deadline`] (extending across any deferred re-arm until [`Self::cancel`] called
    /// from outside `callback` returns). Multiple concurrent calls to
    /// [`Self::set_oneshot_or_rearm`] on `self` are permitted, but neither [`Self::set_deadline`],
    /// [`Self::set_oneshot`], nor [`Self::cancel`] (from outside `callback`) may be called
    /// concurrently with [`Self::set_oneshot_or_rearm`] on `self`.
    pub unsafe fn set_oneshot_or_rearm(
        self: Pin<&Self>,
        deadline: i64,
        callback: Callback,
        arg: *mut c_void,
    ) {
        let this = self.get_ref();
        ltracef!(
            "timer {:p} rearm deadline {} callback {} arg {:p}\n",
            this,
            deadline,
            PrintfPtr((callback as *const ()).addr()),
            arg
        );
        debug_assert!(this.magic == MAGIC);

        ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
        let token = guard.as_mut().token_mut();

        if this.node.in_container() {
            // Already queued and has not started executing yet; coalesce with the pending firing.
            return;
        }

        if this.active_cpu.load_locked(token) != INVALID_CPU {
            // The callback is currently executing (or returning to `tick_internal` before clearing
            // `active_cpu`). Request a re-arm once it returns, unless the timer is being canceled.
            if this.cancel.load_locked(token) {
                return;
            }
            if this.rearm(token).get() {
                let prev = this.scheduled_time(token).get().0;
                if deadline < prev {
                    this.scheduled_time(token).set(InstantUnknown(deadline));
                }
            } else {
                this.scheduled_time(token).set(InstantUnknown(deadline));
                this.callback.store(Some(callback), Ordering::Relaxed);
                this.arg.store(arg, Ordering::Relaxed);
                this.rearm(token).set(true);
            }
            return;
        }

        let when = InstantUnknown(deadline);
        // SAFETY: `this` is pinned (`Pin<&Self>`), not in any list, and inactive (`active_cpu ==
        // INVALID_CPU`); `TimerLock` keeps interrupts disabled, and the caller upholds
        // `set_oneshot_or_rearm`'s `# Safety` contract.
        unsafe { this.enqueue_locked(token, when, when, when, callback, arg) };
    }

    /// Cancel a pending timer
    ///
    /// Returns true if the timer was canceled before it was scheduled in a cpu and false otherwise
    /// or if the timer was not scheduled at all.
    ///
    /// # Safety-usable invariant
    ///
    /// When called from outside `self`'s callback without concurrent calls to
    /// [`Self::set_deadline`], [`Self::set_oneshot`], [`Self::set_oneshot_or_rearm`], or
    /// [`Self::cancel`] from outside the callback, and assuming every callback invocation keeps
    /// interrupts disabled throughout, upon return `self` is neither queued in any timer list nor
    /// active on any CPU (including if an in-flight callback attempted to re-arm `self` or a
    /// deferred re-arm was pending), no further callback invocation will start until `self` is
    /// armed again, and all side effects of any prior callback invocation happen-before return.
    pub fn cancel(&self) -> bool {
        debug_assert!(self.magic == MAGIC);

        ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
        let token = guard.as_mut().token_mut();

        let cpu = curr_cpu_num();

        // Mark the timer as canceled and suppress any pending re-arm. This visible state change
        // allows other CPUs (e.g., in trylock_or_cancel) to detect that the timer is being
        // cancelled and abort operations early.
        self.cancel.store_locked(true, token);
        self.rearm(token).set(false);
        // TODO(https://fxbug.dev/42142666): Consider whether this DeviceMemoryBarrier
        // is required
        device_memory_barrier();

        // Check if we are attempting to cancel the timer from within its own callback
        // on the current CPU. If so, we cannot wait for the timer to become un-busy
        // (as that would deadlock). Instead, we clear the callback and return false,
        // indicating that the callback was running.
        if self.active_cpu.load_locked(token) == cpu {
            // Zero out as defense-in-depth so that incorrect reuse results in a null
            // dereference rather than executing stale code.
            self.callback.store(None, Ordering::Relaxed);
            self.arg.store(ptr::null_mut(), Ordering::Relaxed);

            // We're done, so return back to the callback.
            return false;
        }

        let callback_not_running;

        // If this Timer is in a queue, remove it and adjust hardware timers if
        // needed.
        if self.node.in_container() {
            callback_not_running = true;

            let timer_queue = &PerCpu::get_current().timer_queue;

            // Save the old head of the *current* CPU's queue so later we can see if we
            // modified the head of that queue and need to update the local hardware
            // timer.
            let mut oldhead: Option<NonNull<Timer>> = None;
            let timer_list = if self.clock_id == ZX_CLOCK_MONOTONIC {
                &timer_queue.monotonic_timer_list
            } else {
                &timer_queue.boot_timer_list
            };
            if !TimerQueue::list(timer_list, token).is_empty() {
                oldhead = TimerQueue::list(timer_list, token).front().map(NonNull::from);
            }

            // Remove this Timer from whatever TimerQueue it's on, which may not be the
            // current CPU's queue.
            // SAFETY: `Timer`'s list node uses the private `TimerQueueTag`, so `self` can only be
            // in a `TimerList` (`NonTrackingSize`, guarded by `TimerLock`, which is held), and no
            // reference into any timer list is live.
            let _: Option<NonNull<Timer>> =
                unsafe { fbl::remove_from_container::<Timer, TimerQueueTag, _>(self) };
            TIMER_CANCELED_COUNTER.add(1);

            // TODO(cpu): If, after removing |timer| there is one other single Timer with
            // the same scheduled_time and slack non-zero, then it is possible to return
            // that timer to the ideal scheduled_time.

            // If the timer was the head of the *current* CPU's queue, we need to update
            // the hardware timer for this CPU.
            //
            // Note on cross-CPU cancellation: If the timer was on *another* CPU's
            // queue, we do not update that CPU's hardware timer here. The hardware
            // timer on that CPU will still fire at the scheduled time. When it does,
            // the tick handler will notice the queue head has changed (or is empty) and
            // will update the hardware timer accordingly. This "lazy" update avoids the
            // need to IPI the other CPU to update its hardware timer.
            if oldhead == Some(self.as_ptr()) {
                // The Timer we're canceling was at head of this queue, so see if we
                // should update platform timer.
                if !TimerQueue::list(timer_list, token).is_empty() {
                    // SAFETY: `timer_queue` is the current CPU's queue, and holding `TimerLock`
                    // (acquired with `IrqSavePolicy`) keeps interrupts disabled.
                    unsafe { timer_queue.update_platform_timer_locked(token) };
                } else {
                    // SAFETY: As above, `timer_queue` is the current CPU's queue and interrupts
                    // are disabled.
                    let next_timer_deadline = unsafe { timer_queue.next_timer_deadline() };
                    if next_timer_deadline == ZX_TIME_INFINITE {
                        ltracef!(
                            "clearing old hw timer, preempt timer not set, nothing in the queue\n"
                        );
                        platform_stop_timer();
                    }
                }
            }
        } else {
            // The timer was not in a queue. This means it either has already fired,
            // or is currently firing on another CPU.
            callback_not_running = false;
        }

        guard.as_mut().release();

        // Wait for the timer to become un-busy in case a callback is currently active
        // on another cpu. This ensures that after cancel() returns, it is safe to
        // destroy the timer or its arguments.
        while self.active_cpu.load_unlocked() != INVALID_CPU {
            libarch::r#yield();
        }

        // Zero out as defense-in-depth so that incorrect reuse results in a null
        // dereference rather than executing stale code.
        self.callback.store(None, Ordering::Relaxed);
        self.arg.store(ptr::null_mut(), Ordering::Relaxed);

        callback_not_running
    }

    /// Special helper routine to simultaneously try to acquire a [`ChainLock`] and check for timer
    /// cancel, which is needed in a few special cases. Returns `Ok(())` if `lock` was acquired, or
    /// `Err(Status::TIMED_OUT)` if the timer was canceled.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - This method is called from within `self`'s own currently executing timer callback.
    /// - [`TimerLock`] is not held by the current CPU.
    /// - A [`ChainLockTransaction`] is currently active on the current CPU and has not yet been
    ///   finalized.
    /// - `lock` is not already held by the current transaction.
    /// - If `Ok(())` is returned, the caller assumes responsibility for releasing `lock`.
    pub unsafe fn trylock_or_cancel(&self, lock: &ChainLock) -> Result<(), Status> {
        // SAFETY: The caller guarantees that a `ChainLockTransaction` is active on the current CPU
        // for the duration of this call.
        let clt_token = unsafe { ChainLockTransaction::mark_active() };

        // Used by the wait queue timeout mechanism. Keep attempting to acquire the lock, yielding
        // in between attempts, and bailing out in the case that we notice that the cancel flag has
        // been set.
        while !lock.try_acquire(&clt_token) {
            if self.cancel_pending() {
                return Err(Status::TIMED_OUT);
            }
            libarch::r#yield();
        }

        Ok(())
    }

    /// Returns true if a cancel of this timer is pending.
    ///
    /// This is meant to be called outside of [`TimerLock`].
    #[inline]
    fn cancel_pending(&self) -> bool {
        self.cancel.load_unlocked()
    }

    /// Returns `(scheduled_time, slack)` under [`TimerLock`] for timer tests, asserting that the
    /// timer uses `expected_clock_id` (`ZX_CLOCK_MONOTONIC` or `ZX_CLOCK_BOOT`). `scheduled_time`
    /// is a monotonic instant if `expected_clock_id` is `ZX_CLOCK_MONOTONIC` and a boot instant if
    /// `expected_clock_id` is `ZX_CLOCK_BOOT`.
    #[cfg(ktest)]
    pub fn scheduled_time_and_slack_for_test(
        &self,
        expected_clock_id: u32,
    ) -> (InstantUnknown, DurationUnknown) {
        debug_assert!(self.clock_id == expected_clock_id);
        ksync::lock!(let guard = TimerLock::lock(source_tag!()));
        let token = guard.token();
        (self.scheduled_time(token).get(), self.slack(token).get())
    }
}

#[pinned_drop]
impl PinnedDrop for Timer {
    fn drop(self: Pin<&mut Self>) {
        // Ensure that we are not on any TimerQueue's list.
        debug_assert!(!self.node.in_container());
        // Ensure that we are not active on some cpu.
        debug_assert!(self.active_cpu.load_unlocked() == INVALID_CPU);
    }
}

type TimerList = DoublyLinkedList<NonNull<Timer>, TimerQueueTag>;

/// Preemption Timers
///
/// Each CPU has a dedicated preemption timer that's managed using specialized functions (prefixed
/// with `preempt_`).
///
/// Preemption timers are different from general timers. Preemption timers:
///
/// - are reset frequently by the scheduler so performance is important
/// - should not be migrated off their CPU when the CPU is shutdown
///
/// Note: A preemption timer may fire even after it has been canceled.
///
/// `TimerQueue`s are constructed in place in [`PerCpu`] and live there for the lifetime of the
/// system, so they are never moved.
#[pin_data]
#[repr(C)]
pub struct TimerQueue {
    /// Timers on the monotonic timeline are placed in this list.
    #[pin]
    monotonic_timer_list: KCell<TimerList, TimerLock>,

    /// Timers on the boot timeline are placed in this list.
    #[pin]
    boot_timer_list: KCell<TimerList, TimerLock>,

    /// This TimerQueue's preemption deadline. `ZX_TIME_INFINITE` means not set.
    ///
    /// Only accessed by the owning CPU with interrupts disabled (or, by
    /// [`TimerQueue::transition_off_cpu`], while the owning CPU is offline).
    preempt_timer_deadline: UnsafeCell<InstantMono>,

    /// This TimerQueue's deadline for its platform timer or `ZX_TIME_INFINITE` if not set.
    /// The deadline is stored in raw platform ticks, as that is the unit used by the
    /// `platform_set_oneshot_timer` API.
    ///
    /// Only accessed by the owning CPU with interrupts disabled (or, by
    /// [`TimerQueue::transition_off_cpu`], while the owning CPU is offline).
    next_timer_deadline: UnsafeCell<i64>,
}

// `struct percpu` reserves `OpaqueStorage<32, 8>` for `timer_queue`; `percpu.rs` also checks this
// size and alignment against the bindgen view of `struct percpu`.
static_assert!(size_of::<TimerQueue>() == 32);
static_assert!(align_of::<TimerQueue>() == 8);

/// Snapshot of the calling CPU's armed hardware timer comparator deadline produced by
/// [`TimerQueue::peek_next_deadline`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct NextTimerDeadline {
    /// Duration in nanoseconds until the hardware comparator deadline (`ZX_TIME_INFINITE` when no
    /// timer is armed, or `0` if already due).
    pub(super) remaining_ns: zx_duration_mono_t,
    /// Armed hardware comparator deadline on the boot clock (`InstantBoot(ZX_TIME_INFINITE)` when
    /// none is armed; may be in the past if already due).
    pub(super) boot_deadline: InstantBoot,
    /// Boot-clock timestamp sampled while computing `remaining_ns`.
    pub(super) now_boot: InstantBoot,
}

impl TimerQueue {
    /// Constructs a new empty `TimerQueue` in place.
    #[inline]
    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            monotonic_timer_list <- kcell_init(TimerList::new()),
            boot_timer_list <- kcell_init(TimerList::new()),
            preempt_timer_deadline: UnsafeCell::new(InstantMono(ZX_TIME_INFINITE)),
            next_timer_deadline: UnsafeCell::new(ZX_TIME_INFINITE),
        })
    }

    /// Returns `timer_list` for reading.
    #[inline]
    fn list<'a>(
        timer_list: &'a KCell<TimerList, TimerLock>,
        token: &'a LockToken<'_, TimerLock>,
    ) -> &'a TimerList {
        // SAFETY: `TimerLock` is a singleton, so `token` proves that the lock guarding every timer
        // list is held.
        unsafe { timer_list.get(token) }
    }

    /// Returns `timer_list` for mutation.
    #[inline]
    fn list_mut<'a>(
        timer_list: &'a KCell<TimerList, TimerLock>,
        token: &'a mut LockToken<'_, TimerLock>,
    ) -> Pin<&'a mut TimerList> {
        // SAFETY: `TimerLock` is a singleton, so `token` proves that the lock guarding every timer
        // list is held. Timer lists only live in `TimerQueue`s, which are never moved.
        unsafe { timer_list.get_pinned_mut_locked(token) }
    }

    /// Returns the timer following `entry` in `timer_list`, or `None` if `entry` is the last one.
    ///
    /// # Safety
    ///
    /// `entry` must be a member of `timer_list`.
    #[inline]
    unsafe fn next_in_list(
        token: &mut LockToken<'_, TimerLock>,
        timer_list: &KCell<TimerList, TimerLock>,
        entry: &Timer,
    ) -> Option<NonNull<Timer>> {
        // SAFETY: The caller guarantees that `entry` is a member of `timer_list`.
        let mut cursor = unsafe { Self::list_mut(timer_list, token).cursor_at(entry) };
        cursor.move_next();
        cursor.get().map(NonNull::from)
    }

    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled, or the
    /// owning CPU must be offline.
    #[inline]
    unsafe fn preempt_timer_deadline(&self) -> InstantMono {
        // SAFETY: The caller guarantees exclusive access to the owning CPU's state.
        unsafe { *self.preempt_timer_deadline.get() }
    }

    /// Returns the current preemption timer deadline (for testing).
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled, or the
    /// owning CPU must be offline.
    #[cfg(ktest)]
    #[inline]
    pub unsafe fn preempt_timer_deadline_for_testing(&self) -> InstantMono {
        // SAFETY: Preconditions are forwarded from the caller.
        unsafe { self.preempt_timer_deadline() }
    }

    /// # Safety
    ///
    /// Same as [`Self::preempt_timer_deadline`].
    #[inline]
    unsafe fn set_preempt_timer_deadline(&self, deadline: InstantMono) {
        // SAFETY: The caller guarantees exclusive access to the owning CPU's state.
        unsafe { *self.preempt_timer_deadline.get() = deadline };
    }

    /// # Safety
    ///
    /// Same as [`Self::preempt_timer_deadline`].
    #[inline]
    unsafe fn next_timer_deadline(&self) -> i64 {
        // SAFETY: The caller guarantees exclusive access to the owning CPU's state.
        unsafe { *self.next_timer_deadline.get() }
    }

    /// # Safety
    ///
    /// Same as [`Self::preempt_timer_deadline`].
    #[inline]
    unsafe fn set_next_timer_deadline(&self, deadline: i64) {
        // SAFETY: The caller guarantees exclusive access to the owning CPU's state.
        unsafe { *self.next_timer_deadline.get() = deadline };
    }

    /// Converts the given monotonic timestamp to the raw ticks value it corresponds to.
    /// Returns `None` if the monotonic clock is paused.
    fn convert_monotonic_time_to_raw_ticks(mono: InstantMono) -> Option<i64> {
        // Do not attempt to convert the sentinel value of ZX_TIME_INFINITE.
        if mono.0 == ZX_TIME_INFINITE {
            return Some(ZX_TIME_INFINITE);
        }
        let deadline_mono_ticks =
            timer_get_ticks_to_time_ratio().inverse().scale::<{ Round::UP }>(mono.0);
        timer_convert_mono_to_raw_ticks(InstantMonoTicks(deadline_mono_ticks))
    }

    /// Converts the given boot timestamp to the raw ticks value it corresponds to.
    fn convert_boot_time_to_raw_ticks(boot: InstantBoot) -> i64 {
        // Do not attempt to convert the sentinel value of ZX_TIME_INFINITE.
        if boot.0 == ZX_TIME_INFINITE {
            return ZX_TIME_INFINITE;
        }
        let deadline_boot_ticks =
            timer_get_ticks_to_time_ratio().inverse().scale::<{ Round::UP }>(boot.0);
        deadline_boot_ticks.saturating_sub(timer_get_boot_ticks_offset())
    }

    fn raw_ticks_to_next_deadline(
        raw_ticks: i64,
        boot_ticks_offset: i64,
        now_boot: InstantBoot,
        ticks_to_time: Ratio,
    ) -> NextTimerDeadline {
        if raw_ticks == ZX_TIME_INFINITE {
            return NextTimerDeadline {
                remaining_ns: ZX_TIME_INFINITE,
                boot_deadline: InstantBoot(ZX_TIME_INFINITE),
                now_boot,
            };
        }

        let boot_ticks = raw_ticks.saturating_add(boot_ticks_offset).max(0);
        let boot_deadline_ns = ticks_to_time.scale::<{ Round::UP }>(boot_ticks);
        let remaining_ns = if boot_deadline_ns == ZX_TIME_INFINITE {
            ZX_TIME_INFINITE
        } else {
            boot_deadline_ns.saturating_sub(now_boot.0).max(0)
        };

        NextTimerDeadline { remaining_ns, boot_deadline: InstantBoot(boot_deadline_ns), now_boot }
    }

    /// Queries the calling CPU's armed hardware timer comparator deadline (`next_timer_deadline`)
    /// without acquiring [`TimerLock`] or reprogramming hardware.
    ///
    /// Because `next_timer_deadline` is not raised when `preempt_reset` moves the preemption
    /// deadline later or to `INFINITE`, or when a cross-CPU or list-emptying `Timer::cancel`
    /// removes the earliest timer, the hardware comparator may be armed earlier than the current
    /// timer list heads and preemption deadline; sizing idle residency against
    /// `next_timer_deadline` matches when the hardware timer will actually wake this CPU while
    /// avoiding global `TimerLock` contention on every idle entry.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    pub(super) unsafe fn peek_next_deadline(&self) -> NextTimerDeadline {
        debug_assert!(ints_disabled());
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        let raw_ticks = unsafe { self.next_timer_deadline() };
        Self::raw_ticks_to_next_deadline(
            raw_ticks,
            timer_get_boot_ticks_offset(),
            current_boot_time(),
            timer_get_ticks_to_time_ratio(),
        )
    }

    /// Re-arms (or stops) the calling CPU's platform timer directly from its cached
    /// `next_timer_deadline` without acquiring [`TimerLock`].
    ///
    /// Intended for idle-exit paths that temporarily suspended or powered down the local
    /// architectural timer without modifying this CPU's timer queues. Because
    /// `next_timer_deadline` is updated only on the owning CPU with interrupts disabled (and is
    /// always `<=` every queued timer and the preemption deadline), reprogramming the hardware
    /// comparator from the cached tick value restores the exact wakeup deadline `TimerQueue`
    /// expects without global `TimerLock` contention; if the deadline passed while idle, the
    /// comparator fires as soon as interrupts are re-enabled.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    #[cfg(any(target_arch = "aarch64", ktest))]
    pub(crate) unsafe fn rearm_platform_timer_from_cache(&self) {
        // SAFETY: Caller guarantees running on the owning CPU with interrupts disabled.
        unsafe {
            self.rearm_platform_timer_from_cache_with(
                |raw_ticks| {
                    let _ = platform_set_oneshot_timer(raw_ticks);
                },
                platform_stop_timer,
            );
        }
    }

    /// Testable core of [`Self::rearm_platform_timer_from_cache`].
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    #[cfg(any(target_arch = "aarch64", ktest))]
    unsafe fn rearm_platform_timer_from_cache_with(
        &self,
        set_oneshot: impl FnOnce(i64),
        stop: impl FnOnce(),
    ) {
        debug_assert!(ints_disabled());
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        let raw_ticks = unsafe { self.next_timer_deadline() };
        if raw_ticks < ZX_TIME_INFINITE {
            set_oneshot(raw_ticks);
        } else {
            stop();
        }
    }

    /// `update_platform_timer` updates the platform's oneshot timer to the minimum of:
    /// 1. The scheduled time of the head of the monotonic timer queue.
    /// 2. The scheduled time of the head of the boot timer queue.
    /// 3. The preemption timer deadline.
    ///
    /// This can only be called when interrupts are disabled.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled, and must
    /// not hold [`TimerLock`].
    pub(crate) unsafe fn update_platform_timer(&self) {
        ksync::lock!(let mut guard = TimerLock::lock_policy::<NoIrqSavePolicy>(source_tag!()));
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        unsafe { self.update_platform_timer_locked(guard.as_mut().token_mut()) };
    }

    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    unsafe fn update_platform_timer_locked(&self, token: &mut LockToken<'_, TimerLock>) {
        debug_assert!(ints_disabled());
        let mut timer_deadline: i64 = ZX_TIME_INFINITE;

        // The monotonic deadline should be the minimum of the preemption timer and the front of
        // the monotonic timer list.
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        let mut mono_time_deadline = unsafe { self.preempt_timer_deadline() };
        let monotonic_timer_list = Self::list(&self.monotonic_timer_list, token);
        if let Some(front) = monotonic_timer_list.front() {
            mono_time_deadline =
                mono_time_deadline.min(InstantMono(front.scheduled_time(token).get().0));
        }
        let mono_ticks_deadline = Self::convert_monotonic_time_to_raw_ticks(mono_time_deadline);
        if let Some(mono_ticks_deadline) = mono_ticks_deadline {
            timer_deadline = mono_ticks_deadline;
        }

        // Check if we have a boot timer with a sooner scheduled time and update the timer deadline
        // accordingly.
        let boot_timer_list = Self::list(&self.boot_timer_list, token);
        if let Some(front) = boot_timer_list.front() {
            let boot_deadline = Self::convert_boot_time_to_raw_ticks(InstantBoot(
                front.scheduled_time(token).get().0,
            ));
            timer_deadline = timer_deadline.min(boot_deadline);
        }

        // Update the platform oneshot timer to the resulting timer deadline.
        ltracef!("rescheduling timer for {} ticks from update_platform_timer\n", timer_deadline);
        let _ = platform_set_oneshot_timer(timer_deadline);
        // SAFETY: As above.
        unsafe { self.set_next_timer_deadline(timer_deadline) };
    }

    /// The `update_platform_timer_*` methods are used to update the platform's oneshot timer to
    /// the minimum of the existing deadline (stored in `next_timer_deadline`) and the given
    /// `new_deadline`. The two separate variations of this method are provided for convenience,
    /// so that callers can provide either a montonic or a boot timestamp depending on the context
    /// they're operating in. Using one of these functions is a bit more efficient than calling
    /// [`Self::update_platform_timer`], as they do not need to check the head of both the boot
    /// and monotonic timer queues before updating the platform oneshot timer.
    ///
    /// These can only be called when interrupts are disabled.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    unsafe fn update_platform_timer_boot(&self, new_deadline: InstantBoot) {
        debug_assert!(ints_disabled());

        // Do not set the platform timer if we were passed an infinite deadline.
        if new_deadline.0 == ZX_TIME_INFINITE {
            return;
        }

        let deadline_raw_ticks = Self::convert_boot_time_to_raw_ticks(new_deadline);
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        let next_timer_deadline = unsafe { self.next_timer_deadline() };
        if deadline_raw_ticks < next_timer_deadline {
            ltracef!(
                "rescheduling timer for {} ticks from update_platform_timer_boot, next: {} \n",
                deadline_raw_ticks,
                next_timer_deadline
            );
            let _ = platform_set_oneshot_timer(deadline_raw_ticks);
            // SAFETY: As above.
            unsafe { self.set_next_timer_deadline(deadline_raw_ticks) };
        }
    }

    /// The `update_platform_timer_*` methods are used to update the platform's oneshot timer to
    /// the minimum of the existing deadline (stored in `next_timer_deadline`) and the given
    /// `new_deadline`. The two separate variations of this method are provided for convenience,
    /// so that callers can provide either a montonic or a boot timestamp depending on the context
    /// they're operating in. Using one of these functions is a bit more efficient than calling
    /// [`Self::update_platform_timer`], as they do not need to check the head of both the boot
    /// and monotonic timer queues before updating the platform oneshot timer.
    ///
    /// These can only be called when interrupts are disabled.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    unsafe fn update_platform_timer_mono(&self, new_deadline: InstantMono) {
        debug_assert!(ints_disabled());

        // Do not set the platform timer if we were passed an infinite deadline.
        if new_deadline.0 == ZX_TIME_INFINITE {
            return;
        }

        // Convert from monotonic time to a raw ticks value to set the platform timer to.
        let deadline_raw_ticks = Self::convert_monotonic_time_to_raw_ticks(new_deadline);
        // Return early if the monotonic clock is paused.
        let Some(deadline_raw_ticks) = deadline_raw_ticks else {
            return;
        };

        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        let next_timer_deadline = unsafe { self.next_timer_deadline() };
        if deadline_raw_ticks < next_timer_deadline {
            ltracef!(
                "rescheduling timer for {} ticks from update_platform_timer_mono, next: {}\n",
                deadline_raw_ticks,
                next_timer_deadline
            );
            let _ = platform_set_oneshot_timer(deadline_raw_ticks);
            // SAFETY: As above.
            unsafe { self.set_next_timer_deadline(deadline_raw_ticks) };
        }
    }

    /// Add `timer` to this TimerQueue, possibly coalescing deadlines as well.
    ///
    /// # Safety
    ///
    /// `timer` must not be in any list, and must stay pinned and alive until it is removed from
    /// the list.
    unsafe fn insert(
        &self,
        token: &mut LockToken<'_, TimerLock>,
        timer: &Timer,
        earliest_deadline: InstantUnknown,
        latest_deadline: InstantUnknown,
    ) {
        debug_assert!(ints_disabled());
        ltracef!(
            "timer {:p}, cpu {}, scheduled {}\n",
            timer,
            curr_cpu_num(),
            timer.scheduled_time(token).get().0
        );
        let timer_list = if timer.clock_id == ZX_CLOCK_MONOTONIC {
            &self.monotonic_timer_list
        } else {
            &self.boot_timer_list
        };
        // SAFETY: The caller upholds the requirements on `timer`.
        unsafe {
            Self::insert_into_timer_list(
                token,
                timer_list,
                timer,
                earliest_deadline,
                latest_deadline,
            )
        };
    }

    /// A helper function for [`Self::insert`] that inserts the given timer into the given timer
    /// list.
    ///
    /// # Safety
    ///
    /// Same as [`Self::insert`].
    unsafe fn insert_into_timer_list(
        token: &mut LockToken<'_, TimerLock>,
        timer_list: &KCell<TimerList, TimerLock>,
        timer: &Timer,
        earliest_deadline: InstantUnknown,
        latest_deadline: InstantUnknown,
    ) {
        // For inserting the timer we consider several cases. In general we
        // want to coalesce with the current timer unless we can prove that
        // either that:
        //  1- there is no slack overlap with current timer OR
        //  2- the next timer is a better fit.
        //
        // In diagrams that follow
        // - Let |e| be the current (existing) timer deadline
        // - Let |t| be the deadline of the timer we are inserting
        // - Let |n| be the next timer deadline if any
        // - Let |x| be the end of the list (not a timer)
        // - Let |(| and |)| the earliest_deadline and latest_deadline.

        let mut iter = Self::list(timer_list, token).front().map(NonNull::from);
        while let Some(entry) = iter {
            // SAFETY: `entry` is a member of `timer_list`, which is guarded by `TimerLock` (held),
            // so it stays alive while it is linked.
            let entry = unsafe { entry.as_ref() };
            // SAFETY: `entry` is a member of `timer_list`.
            let next = unsafe { Self::next_in_list(token, timer_list, entry) };
            iter = next;

            if entry.scheduled_time(token).get() > latest_deadline {
                // New timer latest is earlier than the current timer.
                // Just add upfront as is, without slack.
                //
                //   ---------t---)--e-------------------------------> time
                timer.slack(token).set(DurationUnknown(0));
                // SAFETY: `entry` is a member of `timer_list`, and the caller upholds the
                // requirements on `timer`.
                unsafe {
                    Self::list_mut(timer_list, token)
                        .cursor_at(entry)
                        .insert_before_raw(timer.as_ptr());
                }
                return;
            }

            if entry.scheduled_time(token).get() >= timer.scheduled_time(token).get() {
                //  New timer slack overlaps and is to the left (or equal). We
                //  coalesce with current by scheduling late.
                //
                //  --------(----t---e-)----------------------------> time
                timer
                    .slack(token)
                    .set(entry.scheduled_time(token).get() - timer.scheduled_time(token).get());
                timer.scheduled_time(token).set(entry.scheduled_time(token).get());
                TIMER_COALESCED_COUNTER.add(1);
                // SAFETY: `entry` is a member of `timer_list`, and the caller upholds the
                // requirements on `timer`.
                unsafe {
                    Self::list_mut(timer_list, token)
                        .cursor_at(entry)
                        .insert_after_raw(timer.as_ptr());
                }
                return;
            }

            if entry.scheduled_time(token).get() < earliest_deadline {
                // new timer earliest is later than the current timer. This case
                // is handled in a future iteration.
                //
                //   ----------------e--(---t-----------------------> time
                continue;
            }

            // New timer is to the right of current timer and there is overlap
            // with the current timer, but could the next timer (if any) be
            // a better fit?
            //
            //  -------------(--e---t-----?-------------------> time

            if let Some(next) = next {
                // SAFETY: `next` is a member of `timer_list`, which is guarded by `TimerLock`
                // (held), so it stays alive while it is linked.
                let next = unsafe { next.as_ref() };
                if next.scheduled_time(token).get() <= timer.scheduled_time(token).get() {
                    // The new timer is to the right of the next timer. There is no
                    // chance the current timer is a better fit.
                    //
                    //  -------------(--e---n---t----------------------> time
                    continue;
                }

                if next.scheduled_time(token).get() < latest_deadline {
                    // There is slack overlap with the next timer, and also with the
                    // current timer. Which coalescing is a better match?
                    //
                    //  --------------(-e---t---n-)-----------------------> time
                    let delta_entry =
                        timer.scheduled_time(token).get() - entry.scheduled_time(token).get();
                    let delta_next =
                        next.scheduled_time(token).get() - timer.scheduled_time(token).get();
                    if delta_next < delta_entry {
                        // New timer is closer to the next timer, handle it in the
                        // next iteration.
                        continue;
                    }
                }
            }

            // Handles the remaining cases, note that there is overlap with
            // the current timer.
            //
            //  1- this is the last timer (next == None) or
            //  2- there is no overlap with the next timer, or
            //  3- there is overlap with both current and next but
            //     current is closer.
            //
            //  So we coalesce by scheduling early.
            timer
                .slack(token)
                .set(entry.scheduled_time(token).get() - timer.scheduled_time(token).get());
            timer.scheduled_time(token).set(entry.scheduled_time(token).get());
            TIMER_COALESCED_COUNTER.add(1);
            // SAFETY: `entry` is a member of `timer_list`, and the caller upholds the requirements
            // on `timer`.
            unsafe {
                let mut cursor = Self::list_mut(timer_list, token).cursor_at(entry);
                cursor.insert_after_raw(timer.as_ptr());
            }
            return;
        }

        // Walked off the end of the list and there was no overlap.
        timer.slack(token).set(DurationUnknown(0));
        // SAFETY: The caller upholds the requirements on `timer`.
        unsafe { Self::list_mut(timer_list, token).push_back_raw(timer.as_ptr()) };
    }

    /// Set/reset/cancel the preemption timer.
    ///
    /// When the preemption timer fires, [`scheduler::timer_tick`] is called. Set the deadline to
    /// `ZX_TIME_INFINITE` to cancel the preemption timer. The scheduler's timer tick may be called
    /// spuriously after cancellation.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    pub(crate) unsafe fn preempt_reset(&self, deadline: InstantMono) {
        debug_assert!(ints_disabled());
        ltracef!("preempt timer cpu {} deadline {}\n", curr_cpu_num(), deadline.0);
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        unsafe { self.set_preempt_timer_deadline(deadline) };
        // SAFETY: As above.
        unsafe { self.update_platform_timer_mono(deadline) };
    }

    /// Returns true if the preemption deadline is set and will definitely fire in the future. A
    /// false value does not definitively mean the preempt timer will not fire, as a spurious
    /// expiration is allowed.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self` with interrupts disabled.
    pub(crate) unsafe fn preempt_armed(&self) -> bool {
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        unsafe { self.preempt_timer_deadline() }.0 != ZX_TIME_INFINITE
    }

    /// This is called periodically by [`timer_tick`], which itself is invoked periodically by
    /// some hardware timer.
    ///
    /// # Safety
    ///
    /// The caller must be running on CPU `cpu`, which owns `self`, with interrupts disabled, and
    /// must not hold [`TimerLock`].
    unsafe fn tick(&self, cpu: cpu_num_t) {
        let now = current_mono_time();
        let boot_now = current_boot_time();
        ltracef!("cpu {} now {}\n", cpu, now.0);

        // The platform timer has fired, so no deadline is set.
        // SAFETY: The caller guarantees that this runs on the CPU that owns `self` with interrupts
        // disabled.
        unsafe { self.set_next_timer_deadline(ZX_TIME_INFINITE) };

        // Service the preemption timer before acquiring the timer lock.
        // SAFETY: As above.
        if now >= unsafe { self.preempt_timer_deadline() } {
            // SAFETY: As above.
            unsafe { self.set_preempt_timer_deadline(InstantMono::INFINITE) };
            // SAFETY: `tick` only runs from `timer_tick`, in the current CPU's timer interrupt with
            // interrupts disabled, which is where `scheduler::timer_tick` must be called once the
            // preemption deadline has passed.
            unsafe { scheduler::timer_tick() };
        }

        // Tick both of the timer lists.
        Self::tick_internal(now.into(), cpu, &self.monotonic_timer_list);
        Self::tick_internal(boot_now.into(), cpu, &self.boot_timer_list);

        // Update the platform timer.
        // SAFETY: As above, and `TimerLock` is not held.
        unsafe { self.update_platform_timer() };
    }

    /// This is called by [`Self::tick`], and processes all timers with scheduled times less than
    /// `now`, which is either a monotonic or a boot instant depending on the timeline
    /// `timer_list` is operating on.
    fn tick_internal(
        now: InstantUnknown,
        cpu: cpu_num_t,
        timer_list: &KCell<TimerList, TimerLock>,
    ) {
        ksync::lock!(let mut guard = TimerLock::lock_policy::<NoIrqSavePolicy>(source_tag!()));

        loop {
            let token = guard.as_mut().token_mut();

            // See if there's an event to process.
            let Some(front) = Self::list(timer_list, token).front() else {
                break;
            };

            // SAFETY: `front` is a member of `timer_list`. Once it is removed from the list below,
            // it is marked active on this CPU, so `Timer::cancel` waits for the callback to finish
            // (and the timer to be marked inactive) before the timer may be destroyed.
            let timer = unsafe { NonNull::from(front).as_ref() };
            let scheduled_time = timer.scheduled_time(token).get();

            ltracef!(
                "next item on timer queue {:p} at {} now {} ({}, arg {:p})\n",
                timer,
                scheduled_time.0,
                now.0,
                PrintfPtr(timer.callback.addr(Ordering::Relaxed)),
                timer.arg.load(Ordering::Relaxed)
            );
            if now < scheduled_time {
                break;
            }

            // Process it.
            ltracef!("timer {:p}\n", timer);
            debug_assert!(
                timer.magic == MAGIC,
                "ASSERT: timer failed magic check: timer {:p}, magic {:#x}\n",
                timer,
                timer.magic
            );
            // SAFETY: `timer` is a member of `timer_list`.
            let _ = unsafe { Self::list_mut(timer_list, token).erase(timer) };

            // Snapshot `callback` and `arg` under `TimerLock` before releasing the lock, so a
            // concurrent `Timer::set_oneshot_or_rearm` updating them for a subsequent re-arm
            // cannot race with invoking this callback.
            let callback =
                timer.callback.load(Ordering::Relaxed).expect("timer fired with no callback");
            let arg = timer.arg.load(Ordering::Relaxed);

            // Mark the timer busy.
            timer.active_cpu.store_locked(cpu, token);
            // Unlocking the spinlock in call_unlocked acts as a release fence.

            // Now that the timer is off of the list, release the spinlock to handle
            // the callback, then re-acquire in case it is requeued.
            guard.as_mut().call_unlocked(|| {
                ltracef!("dequeued timer {:p}, scheduled {}\n", timer, scheduled_time.0);

                inc_timers();
                TIMER_FIRED_COUNTER.add(1);

                ltracef!(
                    "timer {:p} firing callback {}, arg {:p}\n",
                    timer,
                    PrintfPtr((callback as *const ()).addr()),
                    arg
                );
                // SAFETY: `callback` and `arg` were provided together by the timer's owner, which
                // guarantees that the callback is safe to invoke with them until the timer is
                // canceled, and `Timer::cancel` waits for this callback to finish.
                unsafe { callback(timer.as_ptr().as_ptr(), now.0, arg) };

                debug_assert!(ints_disabled());
            });

            let token = guard.as_mut().token_mut();
            if timer.rearm(token).replace(false)
                && !timer.cancel.load_locked(token)
                && !timer.node.in_container()
            {
                // Clamp the re-armed deadline to at least `now + 1` so `tick_internal` exits the
                // current loop (upholding the `front.scheduled_time > now` invariant and avoiding
                // IRQ livelock under continuous cross-CPU re-arms); `TimerQueue::tick` reprograms
                // the platform timer immediately after `tick_internal` returns.
                let rearm_time = InstantUnknown(
                    timer.scheduled_time(token).get().0.max(now.0.saturating_add(1)),
                );
                timer.scheduled_time(token).set(rearm_time);
                // SAFETY: `timer` is not in any list (checked above), `active_cpu` is still `cpu`
                // (so `Timer::cancel` has not completed), and `set_oneshot_or_rearm`'s `# Safety`
                // contract guarantees `timer` remains pinned, initialized, live, and free of
                // `&mut Timer` aliases until `Timer::cancel` called from outside `callback`
                // returns.
                unsafe {
                    Self::insert_into_timer_list(token, timer_list, timer, rearm_time, rearm_time)
                };
                TIMER_CREATED_COUNTER.add(1);
            }

            // Mark it not busy.
            timer.active_cpu.store_locked(INVALID_CPU, token);
            // TODO(https://fxbug.dev/42142666): Consider whether this DeviceMemoryBarrier is
            // required
            device_memory_barrier();
        }

        // Verify that the head of the timer queue has a scheduled time after now.
        let token = guard.as_mut().token_mut();
        let timer_list = Self::list(timer_list, token);
        if !timer_list.is_empty() {
            debug_assert!(timer_list.front().is_some_and(|t| t.scheduled_time(token).get() > now));
        }
    }

    /// A helper function for [`Self::transition_off_cpu`] that moves all timers from the
    /// `src_list` to the `dst_list`. Returns the Timer at the head of the `dst_list` if it
    /// changed, otherwise returns `None`.
    fn transition_timer_list(
        token: &mut LockToken<'_, TimerLock>,
        src_list: &KCell<TimerList, TimerLock>,
        dst_list: &KCell<TimerList, TimerLock>,
    ) -> Option<NonNull<Timer>> {
        // Keep track of what the first timer in the dst_list was.
        let mut old_head: Option<NonNull<Timer>> = None;
        if !Self::list(dst_list, token).is_empty() {
            old_head = Self::list(dst_list, token).front().map(NonNull::from);
        }

        // Move all the timers from the src_list to the dst_list.
        while let Some(timer) = Self::list_mut(src_list, token).pop_front() {
            // SAFETY: `timer` was a member of `src_list`, so it is alive and pinned until it is
            // removed from a timer list or canceled, which requires `TimerLock` (held).
            let timer = unsafe { timer.as_ref() };
            // We lost the original asymmetric slack information so when we combine them
            // with the other timer queue they are not coalesced again.
            // TODO(cpu): figure how important this case is.
            let deadline = timer.scheduled_time(token).get();
            // SAFETY: `timer` was just removed from `src_list`, so it is not in any list, and it
            // stays pinned and alive as described above.
            unsafe { Self::insert_into_timer_list(token, dst_list, timer, deadline, deadline) };
            // Note, we do not increment the "created" counter here because we are simply moving
            // these timers from one queue to another and we already counted them when they were
            // first created.
        }
        let mut new_head: Option<NonNull<Timer>> = None;
        if !Self::list(dst_list, token).is_empty() {
            new_head = Self::list(dst_list, token).front().map(NonNull::from);
        }

        // If the head of the timer list changed, then we need to return the new head.
        if new_head.is_some() && new_head != old_head {
            return new_head;
        }
        None
    }

    /// Internal routine used when bringing cpus online/offline.
    ///
    /// Moves `source`'s timers (except its preemption timer) to this TimerQueue.
    ///
    /// # Safety
    ///
    /// The caller must be running on the CPU that owns `self`, the CPU that owns `source` must be
    /// offline, and `source` must not be `self`.
    // TODO(https://fxbug.dev/575806167): The caller in idle_power_thread.rs picks `self` with
    // `PerCpu::get_current()` while preemption is enabled, so it may migrate before `TimerLock` is
    // taken. A follow-up should resolve the destination queue inside the lock.
    pub(crate) unsafe fn transition_off_cpu(&self, source: &TimerQueue) {
        assert!(!ptr::eq(self, source));
        ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
        let token = guard.as_mut().token_mut();

        // Transition both timer lists. This may update the platform timer.
        let new_mono_head = Self::transition_timer_list(
            token,
            &source.monotonic_timer_list,
            &self.monotonic_timer_list,
        );
        if let Some(new_mono_head) = new_mono_head {
            // SAFETY: `new_mono_head` is the head of `self.monotonic_timer_list`, which is guarded
            // by `TimerLock` (held).
            let scheduled_time = unsafe { new_mono_head.as_ref() }.scheduled_time(token).get();
            // SAFETY: The caller guarantees that this runs on the CPU that owns `self`, and
            // holding `TimerLock` (acquired with `IrqSavePolicy`) keeps interrupts disabled.
            unsafe { self.update_platform_timer_mono(InstantMono(scheduled_time.0)) };
        }
        let new_boot_head =
            Self::transition_timer_list(token, &source.boot_timer_list, &self.boot_timer_list);
        if let Some(new_boot_head) = new_boot_head {
            // SAFETY: `new_boot_head` is the head of `self.boot_timer_list`, which is guarded by
            // `TimerLock` (held).
            let scheduled_time = unsafe { new_boot_head.as_ref() }.scheduled_time(token).get();
            // SAFETY: As above.
            unsafe { self.update_platform_timer_boot(InstantBoot(scheduled_time.0)) };
        }

        // The old TimerQueue has no tasks left, so reset the deadlines.
        // SAFETY: The caller guarantees that the CPU that owns `source` is offline.
        unsafe { source.set_preempt_timer_deadline(InstantMono::INFINITE) };
        // SAFETY: As above.
        unsafe { source.set_next_timer_deadline(ZX_TIME_INFINITE) };
    }

    /// A helper function for [`Self::print_timer_queues`] that prints all of the timers in the
    /// given `timer_list` into the given buffer. Also takes in the current time, which is either a
    /// monotonic or a boot instant depending on the timeline the `timer_list` is operating on.
    fn print_timer_list(
        token: &LockToken<'_, TimerLock>,
        now: InstantUnknown,
        timer_list: &KCell<TimerList, TimerLock>,
        buffer: &mut StringFile<'_>,
    ) {
        let mut last = now;
        for t in Self::list(timer_list, token).iter() {
            let scheduled_time = t.scheduled_time(token).get();
            let delta_now = scheduled_time - now;
            let delta_last = scheduled_time - last;
            let _ = writeln!(
                buffer,
                "\ttime {} delta_now {} delta_last {} func {} arg {}",
                scheduled_time.0,
                delta_now.0,
                delta_last.0,
                PrintfPtr(t.callback.addr(Ordering::Relaxed)),
                PrintfPtr(t.arg.load(Ordering::Relaxed).addr())
            );
            last = scheduled_time;
        }
    }

    /// Prints the contents of all timer queues into `buf` and null terminates `buf`.
    fn print_timer_queues(buf: &mut [u8]) {
        let mut buffer = StringFile::new(buf);
        ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
        let token = guard.as_mut().token_mut();
        for (i, percpu) in PerCpu::iter() {
            if is_cpu_online(i) {
                let _ = writeln!(buffer, "cpu {}:", i);
                Self::print_timer_list(
                    token,
                    current_mono_time().into(),
                    &percpu.timer_queue.monotonic_timer_list,
                    &mut buffer,
                );
                let _ = writeln!(buffer, "boot timers:");
                Self::print_timer_list(
                    token,
                    current_boot_time().into(),
                    &percpu.timer_queue.boot_timer_list,
                    &mut buffer,
                );
            }
        }
        // Null terminate the buffer.
        buffer.take();
    }
}

/// Formats an address like the kernel `printf`'s `%p`: `0` for null, and `0x`-prefixed lowercase
/// hexadecimal otherwise.
struct PrintfPtr(usize);

impl core::fmt::Display for PrintfPtr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 == 0 { f.write_str("0") } else { write!(f, "{:#x}", self.0) }
    }
}

/// Called at interrupt time to process any pending timers.
///
/// # Safety
///
/// The caller must ensure that this function is called from the timer interrupt with interrupts
/// disabled, and that [`TimerLock`] is not held on the current CPU.
pub unsafe fn timer_tick() {
    debug_assert!(ints_disabled());

    inc_timer_ints();

    let cpu = curr_cpu_num();
    // SAFETY: The caller guarantees that this runs in the timer interrupt with interrupts
    // disabled, so `PerCpu::get_current()` and `cpu` both refer to the calling CPU, which owns
    // its `TimerQueue`, and `TimerLock` is not held.
    unsafe { PerCpu::get_current().timer_queue.tick(cpu) };
}

/// # Safety
///
/// Nothing: `argv` is never dereferenced. The function is `unsafe` only to match the console
/// command signature.
#[cfg(console_enabled)]
unsafe extern "C" fn cmd_timers(
    _argc: core::ffi::c_int,
    _argv: *const crate::console::CmdArgs,
    _flags: u32,
) -> core::ffi::c_int {
    use core::ffi::CStr;
    use kprint::kprint;
    use page::SIZE as PAGE_SIZE;

    let timer_buffer_size = PAGE_SIZE;

    // allocate a buffer to dump the timer queue into to avoid reentrancy issues with the
    // timer spinlock
    let Ok(mut buf) = kalloc::Box::<[u8]>::try_new_zeroed_slice(timer_buffer_size) else {
        return Status::NO_MEMORY.into_raw();
    };

    TimerQueue::print_timer_queues(&mut buf);

    // SAFETY: `TimerQueue::print_timer_queues` null-terminates `buf`.
    kprint!("{:s}", unsafe { CStr::from_ptr(buf.as_ptr().cast()) });

    drop(buf);

    0
}

#[cfg(console_enabled)]
crate::console::static_command!(
    CMD_TIMERS,
    c"timers".as_ptr(),
    c"dump the current kernel timer queues".as_ptr(),
    cmd_timers,
    crate::console::CMD_AVAIL_NORMAL
);

/// Kernel timer tests.
#[cfg(ktest)]
#[unittest::suite(name = "timer")]
mod tests {
    use crate::arch_rs::InterruptDisableGuard;
    use crate::kernel::deadline::{SlackMode, TimerSlack};
    use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
    use crate::kernel::thread::{
        AutoPreemptDisabler, DEFAULT_PRIORITY, ThreadPtr, create_with_priority, sleep_relative,
    };
    use crate::platform_rs::timer::{
        CurrentTicksObservation, DurationMono, DurationUnknown, current_boot_time,
        current_mono_and_boot_time, current_mono_time, timer_current_boot_ticks,
        timer_current_mono_and_boot_ticks, timer_current_mono_ticks, zx_hour, zx_msec, zx_usec,
    };
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
    use kprint::kprintln;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_false, assert_ge, assert_le, assert_lt, assert_true, expect_eq,
        expect_false, expect_true, subtest, unwrap_some,
    };
    use zx_types::{ZX_TIME_INFINITE, ZX_TIME_INFINITE_PAST};

    #[cfg(not(target_arch = "x86_64"))]
    use crate::kconcurrent::{
        ChainLock, ChainLockTransaction, IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION, TransactionResult,
        clt_tag, single_chain_lock_guard,
    };

    #[derive(Default)]
    struct TimerArgs {
        result: AtomicBool,
        timer_fired: AtomicBool,
        remaining: AtomicI32,
    }

    unsafe extern "C" fn oneshot_cb(_timer: *mut Timer, _now: i64, arg: *mut core::ffi::c_void) {
        // SAFETY: arg is a valid pointer to AtomicBool.
        let fired = unsafe { &*(arg as *const AtomicBool) };
        fired.store(true, Ordering::Release);
    }

    unsafe extern "C" fn timer_cb(_timer: *mut Timer, _now: i64, void_arg: *mut core::ffi::c_void) {
        // SAFETY: `void_arg` points to a valid `TimerArgs` for the duration of the timer.
        let arg = unsafe { &*(void_arg as *const TimerArgs) };
        arg.timer_fired.store(true, Ordering::SeqCst);
    }

    unsafe extern "C" fn timer_cancel_cb(
        t: *mut Timer,
        _now: i64,
        void_arg: *mut core::ffi::c_void,
    ) {
        // SAFETY: `void_arg` points to a valid `TimerArgs` and `t` points to a valid pinned
        // `Timer`.
        let arg = unsafe { &*(void_arg as *const TimerArgs) };
        // SAFETY: `t` is a valid pinned `Timer` for the duration of the callback.
        let t = unsafe { &*t };
        arg.result.store(t.cancel(), Ordering::SeqCst);
        arg.timer_fired.store(true, Ordering::SeqCst);
    }

    unsafe extern "C" fn timer_set_cb(t: *mut Timer, _now: i64, void_arg: *mut core::ffi::c_void) {
        // SAFETY: `void_arg` points to a valid `TimerArgs` for the duration of the timer.
        let arg = unsafe { &*(void_arg as *const TimerArgs) };
        if arg.remaining.fetch_sub(1, Ordering::SeqCst) >= 1 {
            let deadline = Deadline::after_mono(DurationMono(zx_usec(10)), TimerSlack::none());
            // SAFETY: `t` is a valid pinned `Timer` and `void_arg` remains valid until `t` is
            // cancelled at the end of `set_from_callback`.
            unsafe {
                let t = core::pin::Pin::new_unchecked(&*t);
                t.set_deadline(&deadline, timer_set_cb, void_arg);
            }
        }
    }

    /// Verifies that a scheduled oneshot timer fires and executes its callback.
    #[test]
    fn test_timer_oneshot() {
        let fired = AtomicBool::new(false);
        let arg = (&raw const fired).cast_mut().cast();
        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
        let timer = timer.into_ref();

        // Schedule timer to fire in 1ms (1,000,000 ns) from now.
        let now = current_mono_time().0;
        // SAFETY: `timer` is pinned on the stack (`Pin<&Timer>`), has no `&mut Timer` aliases, and
        // is unconditionally canceled below before `timer` or `fired` is dropped. `oneshot_cb`
        // only performs an atomic store to `fired` and leaves interrupts and lock state unchanged.
        unsafe {
            timer.set_oneshot(now + 1_000_000, oneshot_cb, arg);
        }

        // Poll up to 100ms (100 iterations of 1ms sleep) for the timer to fire.
        let mut success = false;
        for _ in 0..100 {
            if fired.load(Ordering::Acquire) {
                success = true;
                break;
            }
            let _ = crate::kernel::thread::sleep_relative(DurationMono(1_000_000)); // 1ms
        }

        // Wait for `TimerQueue::tick_internal` to finish clearing `active_cpu` (or unlink on
        // timeout) before `timer` and `fired` are dropped.
        let _ = timer.cancel();
        unittest::expect_true!(success);
    }

    /// Verifies that a scheduled timer can be successfully cancelled.
    #[test]
    fn test_timer_cancel() {
        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
        let fired = AtomicBool::new(false);
        let arg = &fired as *const AtomicBool as *mut core::ffi::c_void;

        // Schedule timer to fire in 10 seconds (in the future).
        let now = current_mono_time().0;
        // SAFETY: oneshot_cb and arg are valid.
        unsafe {
            timer.as_ref().set_oneshot(now + 10_000_000_000, oneshot_cb, arg);
        }

        // Cancel it immediately.
        let cancelled = timer.cancel();
        // Cancel should return true.
        unittest::expect_true!(cancelled);

        // Sleep for a short duration to ensure no callback is running.
        let _ = crate::kernel::thread::sleep_relative(DurationMono(1_000_000)); // 1ms

        // Verify that it did not fire.
        unittest::expect_false!(fired.load(Ordering::Acquire));
    }

    // Set a timer and cancel it before the deadline has elapsed.
    /// cancel_before_deadline
    #[test]
    fn cancel_before_deadline() {
        let arg = TimerArgs::default();
        stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
        let deadline = Deadline::after_mono(DurationMono(zx_hour(5)), TimerSlack::none());
        // SAFETY: `timer_cb` and `&arg` are valid while `t` is active.
        unsafe {
            t.as_ref().set_deadline(&deadline, timer_cb, (&raw const arg).cast_mut().cast());
        }
        assert_true!(t.cancel());
        assert_false!(arg.timer_fired.load(Ordering::SeqCst));
    }

    // Set a timer and cancel it after it has fired.
    /// cancel_after_fired
    #[test]
    fn cancel_after_fired() {
        let arg = TimerArgs::default();
        stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
        let deadline = Deadline::no_slack(current_mono_time().into());
        // SAFETY: `timer_cb` and `&arg` are valid while `t` is active.
        unsafe {
            t.as_ref().set_deadline(&deadline, timer_cb, (&raw const arg).cast_mut().cast());
        }
        while !arg.timer_fired.load(Ordering::SeqCst) {
            libarch::r#yield();
        }
        assert_false!(t.cancel());
    }

    // Set a timer and cancel it from its own callback.
    /// cancel_from_callback
    #[test]
    fn cancel_from_callback() {
        let arg = TimerArgs { result: AtomicBool::new(true), ..Default::default() };
        stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
        let deadline = Deadline::no_slack(current_mono_time().into());
        // SAFETY: `timer_cancel_cb` and `&arg` are valid while `t` is active.
        unsafe {
            t.as_ref().set_deadline(&deadline, timer_cancel_cb, (&raw const arg).cast_mut().cast());
        }
        while !arg.timer_fired.load(Ordering::SeqCst) {
            libarch::r#yield();
        }
        assert_false!(t.cancel());
        assert_false!(arg.result.load(Ordering::SeqCst));
    }

    // Set a timer that re-sets itself from its own callback.
    /// set_from_callback
    #[test]
    fn set_from_callback() {
        let arg = TimerArgs { remaining: AtomicI32::new(5), ..Default::default() };
        stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
        let deadline = Deadline::no_slack(current_mono_time().into());
        // SAFETY: `timer_set_cb` and `&arg` are valid while `t` is active.
        unsafe {
            t.as_ref().set_deadline(&deadline, timer_set_cb, (&raw const arg).cast_mut().cast());
        }
        while arg.remaining.load(Ordering::SeqCst) > 0 {
            libarch::r#yield();
        }

        // We cannot assert the return value below because we don't know if the last timer has
        // fired.
        t.cancel();
    }

    /// A timer callback that does nothing.
    ///
    /// # Safety
    ///
    /// Nothing: the arguments are never dereferenced. The function is `unsafe` only to match
    /// [`Callback`].
    unsafe extern "C" fn noop_cb(_timer: *mut Timer, _now: i64, _arg: *mut core::ffi::c_void) {}

    /// print_timer_queue
    #[test]
    fn print_timer_queue() {
        // Allocate a bunch of timers and a small buffer.  Set the timers then see that
        // `TimerQueue::print_timer_queues` doesn't overflow the buffer.
        const NUM_TIMERS: usize = 1000;
        let timers = kalloc::Box::<[Timer]>::try_pin_init_slice(NUM_TIMERS, || {
            Timer::init(ZX_CLOCK_MONOTONIC)
        });
        assert_true!(timers.is_ok());
        let Ok(timers) = timers else { return false };
        const BUFFER_SIZE: usize = 4096;
        let buffer = kalloc::Box::<[u8]>::try_new_zeroed_slice(BUFFER_SIZE);
        assert_true!(buffer.is_ok());
        let Ok(mut buffer) = buffer else { return false };
        // Fill the buffer with a pattern so we can detect overflow.
        buffer.fill(b'X');

        for timer in timers.iter() {
            // SAFETY: `timer` stays pinned in its heap allocation and is canceled by `cleanup`
            // before it is dropped, and `noop_cb` never dereferences its arguments.
            unsafe {
                Pin::new_unchecked(timer).set_deadline(
                    &Deadline::infinite(),
                    noop_cb,
                    core::ptr::null_mut(),
                );
            }
        }
        let _cleanup = zr::defer(|| {
            for timer in timers.iter() {
                timer.cancel();
            }
        });

        // Tell `TimerQueue::print_timer_queues` the buffer is one less than it really is.
        TimerQueue::print_timer_queues(&mut buffer[..BUFFER_SIZE - 1]);

        // See that our sentinel was not overwritten.
        assert_eq!(b'X', buffer[BUFFER_SIZE - 1]);

        // See that a null terminator was written to the last available position.
        assert_eq!(0, buffer[BUFFER_SIZE - 2]);
    }

    /// Deadline::after
    #[test]
    fn deadline_after() {
        let slack_modes: [Option<TimerSlack>; 5] = [
            None,                     // None is used for testing the default mode ("none").
            Some(TimerSlack::none()), // an explicit test of "none"
            Some(TimerSlack::new(DurationUnknown(zx_usec(100)), SlackMode::Center)),
            Some(TimerSlack::new(DurationUnknown(zx_usec(200)), SlackMode::Early)),
            Some(TimerSlack::new(DurationUnknown(zx_usec(200)), SlackMode::Late)),
        ];

        // Test to make sure that a relative timeout which is an infinite amount of
        // time from now produces an infinite deadline.
        for slack in &slack_modes {
            let deadline = match slack {
                Some(s) => Deadline::after_mono(DurationMono(ZX_TIME_INFINITE), *s),
                None => Deadline::after_mono(DurationMono(ZX_TIME_INFINITE), TimerSlack::none()),
            };
            assert_eq!(ZX_TIME_INFINITE, deadline.when().0);

            // Default slack should be "none"
            let expected = slack.unwrap_or_else(TimerSlack::none);
            assert_eq!(expected.amount().0, deadline.slack().amount().0);
            assert_eq!(expected.mode(), deadline.slack().mode());
        }

        // While we cannot control the precise deadline which will be produced from
        // our call to Deadline::after, we _can_ bound the range it might exist in.
        // Test for this as well.
        for slack in &slack_modes {
            const TIMEOUT: DurationMono = DurationMono(zx_msec(10));
            let before = current_mono_time() + TIMEOUT;
            let deadline = match slack {
                Some(s) => Deadline::after_mono(TIMEOUT, *s),
                None => Deadline::after_mono(TIMEOUT, TimerSlack::none()),
            };
            let after = current_mono_time() + TIMEOUT;
            assert_le!(before.0, deadline.when().0);
            assert_ge!(after.0, deadline.when().0);

            // Default slack should be "none"
            let expected = slack.unwrap_or_else(TimerSlack::none);
            assert_eq!(expected.amount().0, deadline.slack().amount().0);
            assert_eq!(expected.mode(), deadline.slack().mode());
        }
    }

    /// mono_to_raw_ticks_overflow
    #[test]
    fn mono_to_raw_ticks_overflow() {
        // Verify that converting ZX_TIME_INFINITE and ZX_TIME_INFINTE - 1 returns ZX_TIME_INFINITE
        // instead of overflowing.
        let raw_ticks = timer_convert_mono_to_raw_ticks(InstantMonoTicks(ZX_TIME_INFINITE));
        assert_true!(raw_ticks.is_some());
        assert_eq!(raw_ticks.unwrap_or_default(), ZX_TIME_INFINITE);

        let raw_ticks = timer_convert_mono_to_raw_ticks(InstantMonoTicks(ZX_TIME_INFINITE - 1));
        assert_true!(raw_ticks.is_some());
        assert_ge!(raw_ticks.unwrap_or_default(), ZX_TIME_INFINITE - 1);

        // Verify that 0 gives us a raw ticks greater than or equal to 0, as the conversion
        // function should add an offset that is greater than or equal to 0.
        let raw_ticks = timer_convert_mono_to_raw_ticks(InstantMonoTicks(0));
        assert_true!(raw_ticks.is_some());
        assert_ge!(raw_ticks.unwrap_or(-1), 0);

        // Verify that ZX_TIME_INFINITE_PAST and ZX_TIME_INFINITE_PAST + 1 return negative numbers,
        // since the mono_ticks_modifier should be much smaller than this value.
        let raw_ticks = timer_convert_mono_to_raw_ticks(InstantMonoTicks(ZX_TIME_INFINITE_PAST));
        assert_true!(raw_ticks.is_some());
        assert_lt!(raw_ticks.unwrap_or_default(), 0);

        let raw_ticks =
            timer_convert_mono_to_raw_ticks(InstantMonoTicks(ZX_TIME_INFINITE_PAST + 1));
        assert_true!(raw_ticks.is_some());
        assert_lt!(raw_ticks.unwrap_or_default(), 0);
    }

    /// test_timer_current_mono_and_boot_ticks
    #[test]
    fn test_timer_current_mono_and_boot_ticks() {
        // Get the current monotonic and boot ticks. This should occur prior to our observation of
        // both below, providing us with a lower bound on those values.
        let boot_before = timer_current_boot_ticks();
        let mono_before = timer_current_mono_ticks();

        // Perform a synchronized read of the monotonic and boot ticks.
        let obs: CurrentTicksObservation = timer_current_mono_and_boot_ticks();

        // Get the current monotonic and boot ticks. This should occur after our observation of
        // both above, providing us with an upper bound on those values.
        let mono_after = timer_current_mono_ticks();
        let boot_after = timer_current_boot_ticks();

        // Ensure that the monotonic ticks are less than or equal to the boot ticks.
        assert_le!(obs.mono_now, obs.boot_now);

        // Ensure that our observations are monotonic, meaning that they are greater than or equal
        // to our before observations and less than or equal to our after observations.
        assert_ge!(obs.mono_now, mono_before.0);
        assert_ge!(obs.boot_now, boot_before.0);
        assert_le!(obs.mono_now, mono_after.0);
        assert_le!(obs.boot_now, boot_after.0);
    }

    // Ensure that a boot timer fires.
    /// boot_timer
    #[test]
    fn boot_timer() {
        let arg = TimerArgs::default();
        stack_pin_init!(let t = Timer::init(ZX_CLOCK_BOOT));
        let t = t.into_ref();
        let deadline = Deadline::no_slack(current_boot_time().into());
        // SAFETY: `t` is pinned on the stack (`Pin<&Timer>`), has no `&mut Timer` aliases, and is
        // canceled below before `t` or `arg` is dropped. `timer_cb` only performs an atomic store
        // to `arg.timer_fired` and leaves interrupts and lock state unchanged.
        unsafe {
            t.set_deadline(&deadline, timer_cb, (&raw const arg).cast_mut().cast());
        }
        while !arg.timer_fired.load(Ordering::SeqCst) {
            libarch::r#yield();
        }
        assert_false!(t.cancel());
    }

    // Check that a never-set timer on either clock can be canceled (returning false) and dropped.
    /// timer_init
    #[test]
    fn timer_init() {
        for clock_id in [ZX_CLOCK_MONOTONIC, ZX_CLOCK_BOOT] {
            stack_pin_init!(let timer = Timer::init(clock_id));
            assert_false!(timer.cancel());
        }
    }

    // Check that `TimerQueue::init` creates an empty TimerQueue with no deadlines set.
    /// timer_queue_init
    #[test]
    fn timer_queue_init() {
        stack_pin_init!(let timer_queue = TimerQueue::init());

        {
            ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
            let token = guard.as_mut().token_mut();
            assert_true!(TimerQueue::list(&timer_queue.monotonic_timer_list, token).is_empty());
            assert_true!(TimerQueue::list(&timer_queue.boot_timer_list, token).is_empty());
        }

        // SAFETY: Only this test can see `timer_queue`, so nothing else accesses its deadlines.
        let preempt_timer_deadline = unsafe { timer_queue.preempt_timer_deadline() };
        assert_eq!(ZX_TIME_INFINITE, preempt_timer_deadline.0);
        // SAFETY: Only this test can see `timer_queue`, so nothing else accesses its deadlines.
        let next_timer_deadline = unsafe { timer_queue.next_timer_deadline() };
        assert_eq!(ZX_TIME_INFINITE, next_timer_deadline);
    }

    #[cfg(not(target_arch = "x86_64"))]
    struct TrylockTimerArgs {
        result: AtomicI32,
        timer_fired: AtomicBool,
        wait: AtomicBool,
        lock: ChainLock,
    }

    /// Timer callback that tests [`Timer::trylock_or_cancel`] against the [`ChainLock`] in
    /// [`TrylockTimerArgs`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `t` is non-null, properly aligned for [`Timer`], and points to the initialized,
    ///   currently firing [`Timer`] that remains live for the duration of the callback in
    ///   interrupt context with interrupts disabled, `TimerLock` not held, no
    ///   `ChainLockTransaction` active, and no active mutable references.
    /// - `void_arg` is non-null, properly aligned for [`TrylockTimerArgs`], and points to an
    ///   initialized [`TrylockTimerArgs`] that remains live for the duration of the callback with
    ///   no active mutable references.
    #[cfg(not(target_arch = "x86_64"))]
    unsafe extern "C" fn timer_trylock_cb(t: *mut Timer, _now: i64, void_arg: *mut c_void) {
        // SAFETY: The caller's `# Safety` contract guarantees `void_arg` is non-null, properly
        // aligned, and points to a live, initialized `TrylockTimerArgs` with no active mutable
        // references for the duration of this callback.
        let arg = unsafe { &*void_arg.cast::<TrylockTimerArgs>() };
        arg.timer_fired.store(true, Ordering::SeqCst);
        while arg.wait.load(Ordering::SeqCst) {
            libarch::r#yield();
        }

        // SAFETY: The caller's `# Safety` contract guarantees `t` is non-null, properly aligned,
        // and points to a live, initialized `Timer` with no active mutable references for the
        // duration of this callback.
        let timer = unsafe { &*t };
        let result = ChainLockTransaction::until_done(
            NO_IRQ_SAVE_OPTION,
            clt_tag!("timer_trylock_cb"),
            |token| -> TransactionResult<Result<(), Status>> {
                // SAFETY: The caller's `# Safety` contract guarantees this runs from `timer`'s
                // own executing callback with `TimerLock` not held, `until_done` has registered an
                // active, unfinalized `ChainLockTransaction` that does not hold `arg.lock`, and on
                // `Ok(())` we finalize the transaction and release `arg.lock` immediately below.
                let result = unsafe { timer.trylock_or_cancel(&arg.lock) };
                if result.is_ok() {
                    ChainLockTransaction::finalize(token);
                    arg.lock.release(token);
                }
                TransactionResult::Value(result)
            },
        );

        arg.result.store(Status::result_into_raw(result), Ordering::SeqCst);
    }

    /// Exercises [`Timer::trylock_or_cancel`] from a timer callback against a contested
    /// [`ChainLock`] on another CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is called from a live kernel thread after
    /// `LK_INIT_LEVEL_THREADING`, with interrupts enabled and no thread lock, scheduler queue lock,
    /// or `ChainLockTransaction` active.
    unsafe fn run_trylock_or_cancel_test(test_name: &str, cancel_while_locked: bool) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = (test_name, cancel_while_locked);
            // TODO(https://fxbug.dev/42166211): Test is disabled because it can deadlock with TLB
            // invalidation, which uses synchronous IPIs.
            kprintln!("test is disabled on x86, see https://fxbug.dev/42166211");
            true
        }

        #[cfg(not(target_arch = "x86_64"))]
        {
            // We need 2 or more CPUs for this test.
            if get_online_mask().count_ones() < 2 {
                kprintln!("skipping test {:s}, not enough online cpus", test_name);
                return true;
            }

            (subtest!(|| {
                // Capture and restore the unittest thread's affinity on exit so subsequent tests in
                // the suite do not stay constrained off `timer_cpu`.
                // SAFETY: The caller's `# Safety` contract guarantees a live kernel thread after
                // `LK_INIT_LEVEL_THREADING`.
                let current = unsafe { ThreadPtr::current() };
                // SAFETY: `current` is the live current thread, and the caller's `# Safety`
                // contract guarantees no thread lock or `ChainLockTransaction` is active.
                let prev_affinity = unsafe { current.get_cpu_affinity() };
                let _restore_affinity = zr::defer(move || {
                    // SAFETY: `current` is the live current thread, and interrupts and locks are
                    // restored/released before this guard drops, so no thread lock, scheduler queue
                    // lock, or `ChainLockTransaction` is active.
                    let _ = unsafe { current.set_cpu_affinity(prev_affinity) };
                });

                let arg = TrylockTimerArgs {
                    result: AtomicI32::new(0),
                    timer_fired: AtomicBool::new(false),
                    wait: AtomicBool::new(true),
                    lock: ChainLock::new(),
                };
                stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
                let t = t.into_ref();

                {
                    let _block_interrupts = InterruptDisableGuard::new();

                    let timer_cpu: cpu_num_t = curr_cpu_num();
                    let deadline =
                        Deadline::after_mono(DurationMono::from_micros(100), TimerSlack::none());
                    // SAFETY:
                    // - `t` is pinned on the stack (`Pin<&Timer>`) and canceled below before `t`
                    //   and `arg` go out of scope.
                    // - No `&mut Timer` or `Pin<&mut Timer>` references to `t` exist or are used
                    //   while `t` is scheduled or executing its callback (`t` was converted via
                    //   `Pin::into_ref`).
                    // - Neither `set_deadline`, `set_oneshot`, nor `cancel` is called concurrently
                    //   on `t`.
                    // - `arg` (`&TrylockTimerArgs`) remains live and initialized with no active
                    //   mutable references until after `t.cancel()` returns, and
                    //   `Timer::set_deadline` guarantees `timer_trylock_cb` receives `t`
                    //   valid/unaliased and runs in interrupt context with interrupts disabled,
                    //   `TimerLock` not held, and no `ChainLockTransaction` active, satisfying
                    //   `timer_trylock_cb`'s `# Safety` contract.
                    unsafe {
                        t.set_deadline(
                            &deadline,
                            timer_trylock_cb,
                            ptr::from_ref(&arg).cast_mut().cast(),
                        );
                    }

                    // The timer is set to run on timer_cpu, switch to a different CPU, acquire the
                    // lock then signal the callback to proceed.
                    // SAFETY: `current` is the live current thread, and the caller's `# Safety`
                    // contract guarantees no thread lock, scheduler queue lock, or
                    // `ChainLockTransaction` is active.
                    unsafe {
                        current.set_cpu_affinity(!cpu_num_to_mask(timer_cpu));
                    }
                    debug_assert!(curr_cpu_num() != timer_cpu);
                }

                {
                    single_chain_lock_guard!(
                        _guard,
                        IRQ_SAVE_OPTION,
                        &arg.lock,
                        clt_tag!("run_trylock_or_cancel_test")
                    );

                    while !arg.timer_fired.load(Ordering::SeqCst) {
                        libarch::r#yield();
                    }

                    // Callback should now be running. Tell it to stop waiting and start trylocking.
                    arg.wait.store(false, Ordering::SeqCst);

                    if cancel_while_locked {
                        // See that `Timer::cancel` returns false indicating that the timer ran.
                        expect_false!(t.cancel());
                    }
                }

                if cancel_while_locked {
                    // See that the timer failed to acquire the lock.
                    expect_eq!(Status::TIMED_OUT.into_raw(), arg.result.load(Ordering::SeqCst));
                } else {
                    // See that `Timer::cancel` returns false indicating that the timer ran.
                    expect_false!(t.cancel());

                    // Note, we cannot assert the value of arg.result. We have both released the
                    // lock and canceled the timer, but we don't know which of these events the
                    // timer observed first.
                }
            }))()
        }
    }

    /// See that `Timer::trylock_or_cancel` spins until the timer is canceled.
    #[test]
    fn trylock_or_cancel_canceled() {
        // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING` with
        // interrupts enabled and no thread lock, scheduler queue lock, or `ChainLockTransaction`
        // active.
        assert_true!(unsafe { run_trylock_or_cancel_test("trylock_or_cancel_canceled", true) });
    }

    /// See that `Timer::trylock_or_cancel` acquires the lock when the holder releases it.
    #[test]
    fn trylock_or_cancel_get_lock() {
        // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING` with
        // interrupts enabled and no thread lock, scheduler queue lock, or `ChainLockTransaction`
        // active.
        assert_true!(unsafe { run_trylock_or_cancel_test("trylock_or_cancel_get_lock", false) });
    }

    struct RearmTimerArgs {
        timer: *const Timer,
        expected_worker_cpu: cpu_num_t,
        cancel_while_active: bool,
        worker_ready: AtomicBool,
        in_first_cb: AtomicBool,
        release_first_cb: AtomicBool,
        fire_count: AtomicU32,
        worker_on_other_cpu: AtomicBool,
        cancel_result: AtomicBool,
    }

    /// Timer callback that counts invocations and, on the first firing, blocks until either
    /// `release_first_cb` is set or `timer` is canceled.
    ///
    /// # Safety
    ///
    /// `t` must point to the currently firing pinned `Timer` and `void_arg` must point to a live,
    /// initialized `RearmTimerArgs` with no active mutable references for the duration of the
    /// callback.
    unsafe extern "C" fn rearm_test_cb(t: *mut Timer, _now: i64, void_arg: *mut c_void) {
        let arg = void_arg.cast::<RearmTimerArgs>();
        // SAFETY: Caller guarantees `t` points to the live firing `Timer`.
        let timer = unsafe { &*t };
        // SAFETY: Caller guarantees `void_arg` points to a live, initialized `RearmTimerArgs` with
        // no active mutable references; transient place projections avoid holding a whole-struct
        // `&RearmTimerArgs` across concurrent accesses.
        let prev = unsafe { &(*arg).fire_count }.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            // SAFETY: Same as above.
            unsafe { &(*arg).in_first_cb }.store(true, Ordering::Release);
            // SAFETY: Same as above.
            while !unsafe { &(*arg).release_first_cb }.load(Ordering::Acquire)
                && !timer.cancel_pending()
            {
                libarch::r#yield();
            }
        }
    }

    /// Worker thread that runs on a different CPU from the timer callback and invokes
    /// `Timer::set_oneshot_or_rearm` (and optionally `Timer::cancel`) while the callback is active.
    extern "C" fn rearm_worker_thread(void_arg: *mut c_void) -> core::ffi::c_int {
        let arg = void_arg.cast::<RearmTimerArgs>();
        // Disable preemption across the short handshake so this CPU cannot be preempted while the
        // peer CPU is spinning in interrupt context inside `rearm_test_cb`.
        let _preempt_disable = AutoPreemptDisabler::new();
        // SAFETY: `void_arg` points to the parent test's live, initialized `RearmTimerArgs`, which
        // stays live until after this thread is joined; transient place projections avoid holding
        // a whole-struct `&RearmTimerArgs` across concurrent accesses.
        unsafe { &(*arg).worker_ready }.store(true, Ordering::Release);

        // SAFETY: Same as above.
        while !unsafe { &(*arg).in_first_cb }.load(Ordering::Acquire) {
            libarch::r#yield();
        }

        // SAFETY: Same as above; `expected_worker_cpu` is immutable after initialization.
        let expected_worker_cpu = unsafe { (&raw const (*arg).expected_worker_cpu).read() };
        // SAFETY: Same as above.
        unsafe { &(*arg).worker_on_other_cpu }
            .store(curr_cpu_num() == expected_worker_cpu, Ordering::Release);
        // SAFETY: `arg.timer` is immutable after initialization and points to the parent test's
        // pinned `Timer`, which stays live and unmoved until after this thread is joined and the
        // timer is canceled.
        let timer = unsafe { core::pin::Pin::new_unchecked(&*(&raw const (*arg).timer).read()) };
        // Call `set_oneshot_or_rearm` twice while the timer is active on another CPU to exercise
        // both setting `rearm = true` and coalescing into an already-pending re-arm.
        // SAFETY: `timer` is pinned and canceled before drop; `rearm_test_cb` and `void_arg`
        // uphold `set_oneshot_or_rearm`'s contract.
        unsafe {
            timer.set_oneshot_or_rearm(ZX_TIME_INFINITE_PAST, rearm_test_cb, void_arg);
            timer.set_oneshot_or_rearm(ZX_TIME_INFINITE_PAST, rearm_test_cb, void_arg);
        }

        // SAFETY: Same as above; `cancel_while_active` is immutable after initialization.
        if unsafe { (&raw const (*arg).cancel_while_active).read() } {
            // `cancel()` clears `rearm`, sets `cancel = true` (unblocking `rearm_test_cb`), and
            // waits for `active_cpu == INVALID_CPU`.
            // SAFETY: Same as above.
            unsafe { &(*arg).cancel_result }.store(timer.cancel(), Ordering::Release);
        } else {
            // SAFETY: Same as above.
            unsafe { &(*arg).release_first_cb }.store(true, Ordering::Release);
        }
        0
    }

    fn find_two_online_cpus() -> Option<(cpu_num_t, cpu_num_t)> {
        let mask = get_online_mask();
        if mask.count_ones() < 2 {
            return None;
        }
        let cpu_a = mask.trailing_zeros() as cpu_num_t;
        let remaining = mask & !cpu_num_to_mask(cpu_a);
        let cpu_b = remaining.trailing_zeros() as cpu_num_t;
        Some((cpu_a, cpu_b))
    }

    fn run_cross_cpu_rearm_test(cancel_while_active: bool) -> bool {
        let Some((cpu_a, cpu_b)) = find_two_online_cpus() else {
            kprintln!("skipping cross-CPU rearm test, not enough online cpus");
            return true;
        };

        (subtest!(|| {
            // Pin the test thread to `cpu_a` and restore its affinity on exit.
            // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING` with
            // no thread lock, scheduler queue lock, or `ChainLockTransaction` active.
            let current = unsafe { ThreadPtr::current() };
            // SAFETY: Same as above.
            let prev_affinity = unsafe { current.get_cpu_affinity() };
            let _restore_affinity = zr::defer(move || {
                // SAFETY: Restores affinity on the live current thread with no locks held.
                let _ = unsafe { current.set_cpu_affinity(prev_affinity) };
            });
            // SAFETY: Same as above.
            let _ = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu_a)) };

            stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
            let timer = timer.into_ref();
            let mut arg = RearmTimerArgs {
                timer: ptr::from_ref(timer.get_ref()),
                expected_worker_cpu: cpu_b,
                cancel_while_active,
                worker_ready: AtomicBool::new(false),
                in_first_cb: AtomicBool::new(false),
                release_first_cb: AtomicBool::new(false),
                fire_count: AtomicU32::new(0),
                worker_on_other_cpu: AtomicBool::new(false),
                cancel_result: AtomicBool::new(true),
            };
            // Derive the worker and callback argument from the `arg` place itself rather than
            // from a shared reference, so the pointer is not narrowed to read-only provenance.
            let arg_typed: *mut RearmTimerArgs = &raw mut arg;
            let arg_ptr: *mut c_void = arg_typed.cast();

            // SAFETY: `rearm_worker_thread` is a valid thread entry point and `arg` stays live
            // until after `worker.join` completes below.
            let worker = unsafe {
                create_with_priority(
                    c"timer-rearm-worker".as_ptr(),
                    rearm_worker_thread,
                    arg_ptr,
                    DEFAULT_PRIORITY,
                )
            };
            assert_true!(worker.is_ok());
            let worker = worker.unwrap();
            // SAFETY: `worker` was just created and is not yet resumed; no locks or CLT held.
            let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(cpu_b)) };
            // SAFETY: `worker` was just created and is not yet resumed.
            unsafe { worker.resume() };

            // SAFETY: `arg_typed` points to the live, initialized `arg` local; access through
            // `arg_typed` until `worker.join()` and `timer.cancel()` return so `arg_ptr`'s
            // provenance remains valid.
            while !unsafe { &(*arg_typed).worker_ready }.load(Ordering::Acquire) {
                libarch::r#yield();
            }

            // Arm the timer on `cpu_a`. When it fires, `rearm_test_cb` runs on `cpu_a` while the
            // worker on `cpu_b` calls `set_oneshot_or_rearm` (and optionally `cancel`).
            // SAFETY: `timer` is pinned on the stack and canceled below before `timer` and `arg`
            // are dropped; `rearm_test_cb` and `arg_ptr` uphold `set_oneshot_or_rearm`'s contract.
            unsafe {
                timer.set_oneshot_or_rearm(ZX_TIME_INFINITE_PAST, rearm_test_cb, arg_ptr);
            }

            // Soundness requires joining `worker` before `arg` and `timer` go out of scope.
            // SAFETY: `worker` was resumed above and is joined once here.
            let join_res = unsafe { worker.join(InstantMono::INFINITE) };
            assert!(join_res.is_ok(), "failed to join timer-rearm-worker");

            if cancel_while_active {
                // Give the system a brief window to confirm no spurious second firing occurs.
                let _ = sleep_relative(DurationMono::from_millis(1));
                expect_false!(timer.cancel());
                expect_true!(arg.worker_on_other_cpu.load(Ordering::Acquire));
                expect_false!(arg.cancel_result.load(Ordering::Acquire));
                expect_eq!(1u32, arg.fire_count.load(Ordering::Acquire));
            } else {
                let mut saw_second = false;
                for _ in 0..1000 {
                    // SAFETY: `arg_typed` points to the live, initialized `arg` local; access
                    // through `arg_typed` until `timer.cancel()` returns so `arg_ptr`'s provenance
                    // remains valid while `rearm_test_cb` may still run.
                    if unsafe { &(*arg_typed).fire_count }.load(Ordering::Acquire) >= 2 {
                        saw_second = true;
                        break;
                    }
                    let _ = sleep_relative(DurationMono::from_millis(1));
                }
                let _ = timer.cancel();
                expect_true!(arg.worker_on_other_cpu.load(Ordering::Acquire));
                expect_true!(saw_second);
                expect_eq!(2u32, arg.fire_count.load(Ordering::Acquire));
            }
        }))()
    }

    /// Verifies that `Timer::set_oneshot_or_rearm` coalesces when the timer is already queued.
    #[test]
    fn set_oneshot_or_rearm_coalesces_while_queued() {
        let mut fire_count = AtomicU32::new(0);
        // Derive the callback argument from the `fire_count` place itself rather than from a
        // shared reference, so the pointer is not narrowed to read-only provenance.
        let fire_count_ptr: *mut c_void = (&raw mut fire_count).cast();
        /// Timer callback that increments the atomic counter passed via `void_arg`.
        ///
        /// # Safety
        ///
        /// `void_arg` must point to a live, properly aligned `AtomicU32` with no active mutable
        /// references for the duration of the callback.
        unsafe extern "C" fn count_cb(_timer: *mut Timer, _now: i64, void_arg: *mut c_void) {
            // SAFETY: Caller guarantees `void_arg` points to a live, aligned `AtomicU32` with no
            // active mutable references for the duration of the callback.
            let count = unsafe { &*void_arg.cast::<AtomicU32>() };
            count.fetch_add(1, Ordering::AcqRel);
        }

        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
        let timer = timer.into_ref();
        {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: `timer` is pinned on the stack and canceled below before drop; `count_cb`
            // only performs an atomic fetch_add on `fire_count`.
            unsafe {
                timer.set_oneshot_or_rearm(ZX_TIME_INFINITE_PAST, count_cb, fire_count_ptr);
                timer.set_oneshot_or_rearm(ZX_TIME_INFINITE_PAST, count_cb, fire_count_ptr);
            }
        }

        let mut fired = false;
        for _ in 0..1000 {
            // SAFETY: `fire_count_ptr` points to the live, initialized `fire_count` local; access
            // through `fire_count_ptr` until `timer.cancel()` returns so `count_cb`'s pointer
            // provenance remains valid.
            if unsafe { &*fire_count_ptr.cast::<AtomicU32>() }.load(Ordering::Acquire) >= 1 {
                fired = true;
                break;
            }
            let _ = sleep_relative(DurationMono::from_millis(1));
        }
        let _ = timer.cancel();
        assert_true!(fired);
        assert_eq!(1u32, fire_count.load(Ordering::Acquire));
    }

    /// Verifies `set_oneshot_or_rearm` defers re-arming across CPUs while a callback is active.
    #[test]
    fn set_oneshot_or_rearm_cross_cpu_while_active() {
        assert_true!(run_cross_cpu_rearm_test(false));
    }

    /// Verifies `cancel` suppresses a pending cross-CPU re-arm requested during an active callback.
    #[test]
    fn set_oneshot_or_rearm_canceled_while_active() {
        assert_true!(run_cross_cpu_rearm_test(true));
    }

    /// Verifies `peek_next_deadline` tracks `next_timer_deadline` lock-free across timer cases.
    #[test]
    fn peek_next_deadline_tracks_hardware_comparator() {
        stack_pin_init!(let timer_queue = TimerQueue::init());
        let timer_queue = timer_queue.into_ref();
        stack_pin_init!(let late_boot = Timer::init(ZX_CLOCK_BOOT));
        let late_boot = late_boot.into_ref();

        // 1. Unarmed queue (`ZX_TIME_INFINITE`) returns infinite remaining and boot deadlines
        //    while preserving the sampled `now_boot`.
        let (before, empty, after) = {
            let _irq_guard = InterruptDisableGuard::new();
            let before = current_boot_time().0;
            // SAFETY: `timer_queue` is isolated to this test on the calling CPU with interrupts
            // disabled.
            let empty = unsafe { timer_queue.peek_next_deadline() };
            let after = current_boot_time().0;
            (before, empty, after)
        };
        assert_eq!(empty.remaining_ns, ZX_TIME_INFINITE);
        assert_eq!(empty.boot_deadline.0, ZX_TIME_INFINITE);
        assert_ge!(empty.now_boot.0, before);
        assert_le!(empty.now_boot.0, after);

        let _cleanup = zr::defer(|| {
            ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
            let token = guard.as_mut().token_mut();
            while TimerQueue::list_mut(&timer_queue.boot_timer_list, token).pop_front().is_some() {}
        });

        let both_time = current_mono_and_boot_time();
        let (now_mono, now_boot) = (both_time.mono_time.0, both_time.boot_time.0);
        let boot_minus_mono = now_boot - now_mono;

        // 2. Boot-clock comparator deadline round-trips to `boot_deadline` and brackets
        //    `remaining_ns` (and works while `TimerLock` is held, proving it is lock-free).
        let target_boot = InstantBoot(now_boot + zx_msec(10_000));
        let boot_raw_ticks = TimerQueue::convert_boot_time_to_raw_ticks(target_boot);
        let (boot_before, boot_peek, boot_after) = {
            ksync::lock!(let _lock_guard = TimerLock::lock(source_tag!()));
            let before = current_boot_time().0;
            // SAFETY: `timer_queue` is isolated to this test and `TimerLock` keeps IRQs disabled.
            unsafe { timer_queue.set_next_timer_deadline(boot_raw_ticks) };
            // SAFETY: Same as above.
            let peek = unsafe { timer_queue.peek_next_deadline() };
            let after = current_boot_time().0;
            (before, peek, after)
        };
        assert_ge!(boot_peek.boot_deadline.0, target_boot.0);
        assert_le!(boot_peek.boot_deadline.0, target_boot.0 + zx_msec(1));
        assert_ge!(boot_peek.remaining_ns, boot_peek.boot_deadline.0 - boot_after);
        assert_le!(boot_peek.remaining_ns, boot_peek.boot_deadline.0 - boot_before);
        assert_ge!(boot_peek.now_boot.0, boot_before);
        assert_le!(boot_peek.now_boot.0, boot_after);
        assert_eq!(boot_peek.boot_deadline.0 - boot_peek.remaining_ns, boot_peek.now_boot.0);

        // 3. Monotonic-clock comparator deadline converts cleanly to boot time.
        let target_mono = InstantMono(now_mono + zx_msec(20_000));
        let mono_raw_ticks = unwrap_some!(
            TimerQueue::convert_monotonic_time_to_raw_ticks(target_mono),
            "monotonic clock running during unittest"
        );
        let (mono_before, mono_peek, mono_after) = {
            let _irq_guard = InterruptDisableGuard::new();
            let before = current_boot_time().0;
            // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
            unsafe { timer_queue.set_next_timer_deadline(mono_raw_ticks) };
            // SAFETY: Same as above.
            let peek = unsafe { timer_queue.peek_next_deadline() };
            let after = current_boot_time().0;
            (before, peek, after)
        };
        let expected_mono_boot = target_mono.0 + boot_minus_mono;
        assert_ge!(mono_peek.boot_deadline.0, expected_mono_boot - zx_msec(1));
        assert_le!(mono_peek.boot_deadline.0, expected_mono_boot + zx_msec(1));
        assert_ge!(mono_peek.remaining_ns, expected_mono_boot - mono_after - zx_msec(1));
        assert_le!(mono_peek.remaining_ns, expected_mono_boot - mono_before + zx_msec(1));

        // 4. `peek_next_deadline` follows only `next_timer_deadline` and ignores queued list heads
        //    whether the comparator is earlier (stale) or later than the queued timer.
        let queued_boot_deadline = InstantUnknown(now_boot + zx_msec(30_000));
        {
            ksync::lock!(let mut guard = TimerLock::lock(source_tag!()));
            let token = guard.as_mut().token_mut();
            late_boot.scheduled_time(token).set(queued_boot_deadline);
            // SAFETY: `late_boot` is stack-pinned, not in any list, and unlinked by `_cleanup`.
            unsafe {
                timer_queue.insert(token, &late_boot, queued_boot_deadline, queued_boot_deadline);
            }
        }
        let stale_boot = InstantBoot(now_boot + zx_msec(5_000));
        let stale_raw_ticks = TimerQueue::convert_boot_time_to_raw_ticks(stale_boot);
        let later_boot = InstantBoot(now_boot + zx_msec(40_000));
        let later_raw_ticks = TimerQueue::convert_boot_time_to_raw_ticks(later_boot);
        let (stale_peek, later_peek) = {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
            unsafe {
                timer_queue.set_next_timer_deadline(stale_raw_ticks);
                let stale = timer_queue.peek_next_deadline();
                timer_queue.set_next_timer_deadline(later_raw_ticks);
                let later = timer_queue.peek_next_deadline();
                (stale, later)
            }
        };
        assert_ge!(stale_peek.boot_deadline.0, stale_boot.0);
        assert_le!(stale_peek.boot_deadline.0, stale_boot.0 + zx_msec(1));
        assert_lt!(stale_peek.boot_deadline.0, queued_boot_deadline.0);
        assert_ge!(later_peek.boot_deadline.0, later_boot.0);
        assert_le!(later_peek.boot_deadline.0, later_boot.0 + zx_msec(1));
        assert_lt!(queued_boot_deadline.0, later_peek.boot_deadline.0);

        // 5. Overdue comparator (`<= now_boot`) and `ZX_TIME_INFINITE_PAST` raw ticks clamp
        //    `remaining_ns` to `0` without overflowing while preserving an overdue `boot_deadline`.
        let overdue_boot = InstantBoot((now_boot - zx_msec(10)).max(0));
        let overdue_raw_ticks = TimerQueue::convert_boot_time_to_raw_ticks(overdue_boot);
        let (overdue_peek, underflow_peek) = {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
            unsafe {
                timer_queue.set_next_timer_deadline(overdue_raw_ticks);
                let overdue = timer_queue.peek_next_deadline();
                timer_queue.set_next_timer_deadline(ZX_TIME_INFINITE_PAST);
                let underflow = timer_queue.peek_next_deadline();
                (overdue, underflow)
            }
        };
        assert_eq!(overdue_peek.remaining_ns, 0);
        assert_ge!(overdue_peek.boot_deadline.0, overdue_boot.0);
        assert_le!(overdue_peek.boot_deadline.0, now_boot);
        assert_eq!(underflow_peek.remaining_ns, 0);
        assert_eq!(underflow_peek.boot_deadline.0, 0);

        // 6. Direct `raw_ticks_to_next_deadline` checks (independent of host timer frequency and
        //    boot offset): unarmed `ZX_TIME_INFINITE`, positive/negative `boot_ticks_offset`,
        //    negative-sum clamping to `0`, scaling saturation to `ZX_TIME_INFINITE`, and exact
        //    `now_boot` passthrough on every path.
        let unarmed = TimerQueue::raw_ticks_to_next_deadline(
            ZX_TIME_INFINITE,
            zx_msec(5_000),
            InstantBoot(zx_msec(9_000)),
            Ratio::new(1, 1),
        );
        assert_eq!(unarmed.remaining_ns, ZX_TIME_INFINITE);
        assert_eq!(unarmed.boot_deadline.0, ZX_TIME_INFINITE);
        assert_eq!(unarmed.now_boot.0, zx_msec(9_000));

        let shifted_pos = TimerQueue::raw_ticks_to_next_deadline(
            zx_msec(10_000),
            zx_msec(5_000),
            InstantBoot(zx_msec(12_000)),
            Ratio::new(1, 1),
        );
        assert_eq!(shifted_pos.boot_deadline.0, zx_msec(15_000));
        assert_eq!(shifted_pos.remaining_ns, zx_msec(3_000));
        assert_eq!(shifted_pos.now_boot.0, zx_msec(12_000));

        let shifted_neg = TimerQueue::raw_ticks_to_next_deadline(
            zx_msec(10_000),
            -zx_msec(2_000),
            InstantBoot(zx_msec(7_000)),
            Ratio::new(1, 1),
        );
        assert_eq!(shifted_neg.boot_deadline.0, zx_msec(8_000));
        assert_eq!(shifted_neg.remaining_ns, zx_msec(1_000));
        assert_eq!(shifted_neg.now_boot.0, zx_msec(7_000));

        let clamped_neg = TimerQueue::raw_ticks_to_next_deadline(
            zx_msec(1_000),
            -zx_msec(2_000),
            InstantBoot(zx_msec(7_000)),
            Ratio::new(1, 1),
        );
        assert_eq!(clamped_neg.boot_deadline.0, 0);
        assert_eq!(clamped_neg.remaining_ns, 0);
        assert_eq!(clamped_neg.now_boot.0, zx_msec(7_000));

        let saturated = TimerQueue::raw_ticks_to_next_deadline(
            ZX_TIME_INFINITE - 1,
            0,
            InstantBoot(zx_msec(1_000)),
            Ratio::new(16, 1),
        );
        assert_eq!(saturated.remaining_ns, ZX_TIME_INFINITE);
        assert_eq!(saturated.boot_deadline.0, ZX_TIME_INFINITE);
        assert_eq!(saturated.now_boot.0, zx_msec(1_000));
    }

    /// Verifies `rearm_platform_timer_from_cache` sets finite deadlines and stops infinite ones.
    #[test]
    fn rearm_platform_timer_from_cache_uses_cached_deadline() {
        stack_pin_init!(let timer_queue = TimerQueue::init());

        // Unarmed (`ZX_TIME_INFINITE`) stops the platform timer without programming a comparator.
        let mut armed_ticks = None;
        let mut stopped = false;
        {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
            unsafe {
                timer_queue.rearm_platform_timer_from_cache_with(
                    |ticks| armed_ticks = Some(ticks),
                    || stopped = true,
                );
            }
        }
        expect_true!(armed_ticks.is_none());
        expect_true!(stopped);

        // Finite upper-boundary, positive, zero, and negative (`ZX_TIME_INFINITE_PAST`) cached
        // deadlines program the oneshot comparator with the exact cached tick value without
        // stopping it.
        for expected_ticks in [ZX_TIME_INFINITE - 1, 42_000i64, 0i64, ZX_TIME_INFINITE_PAST] {
            let mut armed_ticks = None;
            let mut stopped = false;
            {
                let _irq_guard = InterruptDisableGuard::new();
                // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
                unsafe {
                    timer_queue.set_next_timer_deadline(expected_ticks);
                    timer_queue.rearm_platform_timer_from_cache_with(
                        |ticks| armed_ticks = Some(ticks),
                        || stopped = true,
                    );
                }
            }
            expect_eq!(unwrap_some!(armed_ticks), expected_ticks);
            expect_false!(stopped);
        }

        // Transitioning back from a finite deadline to `ZX_TIME_INFINITE` stops the timer.
        let mut armed_ticks = None;
        let mut stopped = false;
        {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: `timer_queue` is isolated to this test with interrupts disabled.
            unsafe {
                timer_queue.set_next_timer_deadline(ZX_TIME_INFINITE);
                timer_queue.rearm_platform_timer_from_cache_with(
                    |ticks| armed_ticks = Some(ticks),
                    || stopped = true,
                );
            }
        }
        expect_true!(armed_ticks.is_none());
        expect_true!(stopped);

        // Exercise the live production wrapper on the current CPU's own queue (idempotently
        // re-writing its cached comparator value).
        {
            let _irq_guard = InterruptDisableGuard::new();
            // SAFETY: Running on the owning CPU with interrupts disabled.
            unsafe { PerCpu::get_current().timer_queue.rearm_platform_timer_from_cache() };
        }
    }
}
