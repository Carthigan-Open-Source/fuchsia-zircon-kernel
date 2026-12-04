// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::{
    THREAD_FLAG_DETACHED, THREAD_FLAG_FREE_STRUCT, THREAD_FLAG_IDLE, THREAD_FLAG_VCPU, Thread,
    ThreadListLockClass, for_each_thread_raw,
};
use crate::backtrace::Backtrace;
use crate::kconcurrent::{IRQ_SAVE_OPTION, clt_tag};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::wait_queue::ThreadState;
use crate::ksync_kernel::IrqSavePolicy;
use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
use core::ffi::{CStr, c_void};
use core::mem::size_of;
use core::sync::atomic::Ordering;
use fbl::NameArray;
use ksync::LockToken;
use zx_types::{ZX_MAX_NAME_LEN, zx_koid_t};

impl Thread {
    /// Dump the information of a single thread (`Thread::Dump`).
    ///
    /// If `full` is true then a multi-line verbose dump of much information is performed, otherwise
    /// a single short summary line is dumped.
    pub fn dump(&self, full: bool) {
        crate::kconcurrent::single_chain_lock_guard_owned!(
            _guard,
            self,
            IRQ_SAVE_OPTION,
            clt_tag!("Thread::Dump")
        );
        // SAFETY: `self` is a valid `Thread` with its lock held by `_guard`.
        unsafe { dump_thread_raw(core::ptr::from_ref(self), None, full) };
    }

    /// Dump the information of a single thread without acquiring its lock during a panic
    /// (`Thread::DumpDuringPanic`).
    ///
    /// # Safety
    ///
    /// `this` must point to a valid, live, initialized [`Thread`] whose `user_thread`, if non-null,
    /// points to a live `ThreadDispatcher`, and this function must only be called during a kernel
    /// panic, where normal locking is unsafe or unavailable and reads are best effort.
    #[inline]
    pub unsafe fn dump_during_panic(this: *const Self, full: bool) {
        // SAFETY: Caller guarantees `this` is a valid, live, initialized `Thread` (with live
        // `user_thread` if non-null) and we are in a kernel panic.
        unsafe { dump_thread_raw(this, None, full) };
    }

    /// Dump debugging info about all threads (`Thread::DumpAllLocked`).
    ///
    /// # Safety
    ///
    /// [`init_early`](super::init_early) (specifically
    /// [`thread_lists_init`](super::thread_lists_init)) must have completed.
    unsafe fn dump_all_locked(
        match_owner: Option<&CStr>,
        full: bool,
        _list_token: &LockToken<'_, ThreadListLockClass>,
    ) {
        let visitor = |t: *const Thread| {
            // SAFETY: `_list_token` keeps `t` live on `thread_list`, and `for_each_thread_raw`
            // validated `t`'s alignment and canary before invoking this closure.
            let thread = unsafe { &*t };
            {
                crate::kconcurrent::single_chain_lock_guard_owned!(
                    _guard,
                    thread,
                    IRQ_SAVE_OPTION,
                    clt_tag!("Thread::DumpAllLocked")
                );
                // SAFETY: `t` is a valid, live `Thread` in `thread_list` with its lock held by
                // `_guard`.
                unsafe { dump_thread_raw(t, match_owner, full) };
            }
            core::ops::ControlFlow::Continue(())
        };
        // SAFETY: Caller guarantees `init_early()` (`thread_lists_init()`) has completed, and
        // `_list_token` proves `Thread::get_list_lock()` is held, keeping `thread_list` and every
        // `Thread` node on it live and unmodified for the duration of the walk.
        unsafe { for_each_thread_raw(visitor) };
    }

    /// Finds all threads whose [`Self::owner_name`] is the same as `match_owner`, or just all
    /// threads if `match_owner` is `None`, and calls [`Self::dump`] on them (`Thread::DumpAll`).
    ///
    /// # Safety
    ///
    /// [`init_early`](super::init_early) must have completed.
    pub unsafe fn dump_all(match_owner: Option<&CStr>, full: bool) {
        ksync::lock!(let list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>());
        // SAFETY: Caller guarantees `init_early()` has completed.
        unsafe { Self::dump_all_locked(match_owner, full, list_guard.token()) };
    }

    /// Dumps all threads matching `match_owner` (or all threads if `None`) without acquiring
    /// `Thread::get_list_lock()` or per-thread locks during a panic (`Thread::DumpAllDuringPanic`).
    ///
    /// # Safety
    ///
    /// - [`thread_lists_init`](super::thread_lists_init) must have completed.
    /// - Because this method bypasses `Thread::get_list_lock()` and per-thread chain locks, it must
    ///   only be called during a kernel panic when normal locking is unsafe or unavailable and
    ///   reads are best effort.
    pub unsafe fn dump_all_during_panic(match_owner: Option<&CStr>, full: bool) {
        // Skip grabbing the list lock and per-thread locks if we are panic'ing.
        let visitor = |t: *const Thread| {
            // SAFETY: `t` is a `Thread` node in `THREAD_LIST` whose canary passed, and caller
            // guarantees panic context where unlocked best-effort reads are permitted.
            unsafe { dump_thread_raw(t, match_owner, full) };
            core::ops::ControlFlow::Continue(())
        };
        // SAFETY: Caller guarantees `thread_lists_init()` has completed and we are in a kernel
        // panic where list and thread locking are bypassed and traversal/dump reads are best
        // effort.
        unsafe { for_each_thread_raw(visitor) };
    }

    /// Finds a thread whose `tid()` matches the provided `tid` and calls `dump` on it
    /// (`Thread::DumpTid`).
    ///
    /// # Safety
    ///
    /// [`init_early`](super::init_early) must have completed.
    pub unsafe fn dump_tid(tid: zx_koid_t, full: bool) {
        ksync::lock!(let list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>());
        // SAFETY: Caller guarantees `init_early()` has completed.
        unsafe { Self::dump_tid_locked(tid, full, list_guard.token()) };
    }

    /// Finds a thread whose `tid()` matches `tid` while holding `Thread::get_list_lock()` and dumps
    /// it (`Thread::DumpTidLocked`).
    ///
    /// # Safety
    ///
    /// [`init_early`](super::init_early) (specifically
    /// [`thread_lists_init`](super::thread_lists_init)) must have completed.
    unsafe fn dump_tid_locked(
        tid: zx_koid_t,
        full: bool,
        _list_token: &LockToken<'_, ThreadListLockClass>,
    ) {
        let visitor = |t: *const Thread| {
            // SAFETY: `_list_token` keeps `t` live on `thread_list`, and `for_each_thread_raw`
            // validated `t`'s alignment and canary before invoking this closure.
            if unsafe { Thread::tid_ptr(t) } != tid {
                return core::ops::ControlFlow::Continue(());
            }

            // TODO(https://fxbug.dev/584127903): Is it ok to stop searching now? In theory, no
            // two threads should share a TID.
            // SAFETY: `_list_token` keeps `t` live on `thread_list` and its canary passed.
            unsafe { &*t }.dump(full);
            core::ops::ControlFlow::Break(())
        };
        // SAFETY: Caller guarantees `init_early()` (`thread_lists_init()`) has completed, and
        // `_list_token` proves `Thread::get_list_lock()` is held, keeping `thread_list` and every
        // `Thread` node on it live and unmodified for the duration of the walk.
        unsafe { for_each_thread_raw(visitor) };
    }

    /// Dumps the thread with `tid` without acquiring `Thread::get_list_lock()` or the thread's lock
    /// during a panic (`Thread::DumpTidDuringPanic`).
    ///
    /// # Safety
    ///
    /// - [`thread_lists_init`](super::thread_lists_init) must have completed.
    /// - Because this method bypasses `Thread::get_list_lock()` and per-thread chain locks, it must
    ///   only be called during a kernel panic when normal locking is unsafe or unavailable and
    ///   reads are best effort.
    pub unsafe fn dump_tid_during_panic(tid: zx_koid_t, full: bool) {
        // Skip grabbing the list lock and per-thread locks if we are panic'ing.
        let visitor = |t: *const Thread| {
            // SAFETY: `t` is a `Thread` node in `THREAD_LIST` whose canary passed, and caller
            // guarantees panic context.
            if unsafe { Thread::tid_ptr(t) } != tid {
                return core::ops::ControlFlow::Continue(());
            }
            // SAFETY: `t` is a `Thread` node in `THREAD_LIST` whose canary passed, and caller
            // guarantees panic context where unlocked best-effort reads are permitted.
            unsafe { dump_thread_raw(t, None, full) };
            core::ops::ControlFlow::Break(())
        };
        // SAFETY: Caller guarantees `thread_lists_init()` has completed and we are in a kernel
        // panic where list and thread locking are bypassed and traversal/dump reads are best
        // effort.
        unsafe { for_each_thread_raw(visitor) };
    }

    /// Return the name of the "owner" of the thread (`Thread::OwnerName`).
    ///
    /// Returns "kernel" if there is no owner.
    #[inline]
    pub fn owner_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        // SAFETY: `self` is a valid, live `Thread`.
        unsafe { Self::owner_name_ptr(core::ptr::from_ref(self), out_name) };
    }

    /// Like [`Self::owner_name`], for a raw pointer, without forming a `&Thread`.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid, live [`Thread`].
    #[inline]
    unsafe fn owner_name_ptr(this: *const Self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        // SAFETY: `this` points to a valid `Thread` per the caller, and projecting the
        // `user_thread` field place avoids forming a reference to the whole `Thread`. `Acquire`
        // ordering synchronizes with `set_usermode_thread`'s `Release` store when called from
        // cross-thread `thread_list` readers.
        let ut = unsafe { (*this).user_thread.load(Ordering::Acquire) };
        if !ut.is_null() {
            // SAFETY: `ut` holds a strong `RefPtr<ThreadDispatcher>` for the lifetime of `this`.
            let status = unsafe { (*ut).process().get_name(out_name) };
            debug_assert!(status.is_ok());
            return;
        }
        out_name[..7].copy_from_slice(b"kernel\0");
    }

    /// Generate a backtrace for `self`.
    ///
    /// `self` must be blocked, sleeping or suspended (i.e. not running).
    ///
    /// `out_bt` will be `reset()` prior to be filled in and if a backtrace cannot be
    /// obtained, it will be left empty.
    pub fn get_backtrace(&self, out_bt: &mut Backtrace) {
        crate::kconcurrent::single_chain_lock_guard_owned!(
            guard,
            self,
            IRQ_SAVE_OPTION,
            clt_tag!("Thread::GetBacktrace")
        );

        // Get the starting point if it's in a usable state.
        let fp = match guard.proof().state() {
            ThreadStateKind::Blocked
            | ThreadStateKind::BlockedReadLock
            | ThreadStateKind::Sleeping
            | ThreadStateKind::Suspended => {
                // Thread is blocked, so ask the arch code to get us a starting point.
                // SAFETY: `self` is a valid, non-running thread in a blocked/sleeping/suspended
                // state with its lock held by `guard`.
                unsafe { crate::arch_rs::ops::thread_get_blocked_fp(self) }
            }
            _ => {
                // Not in a valid state, can't get a backtrace.  Reset it so the caller
                // doesn't inadvertently use a previous value.
                out_bt.reset();
                return;
            }
        };

        // SAFETY: `self` is a valid, non-running thread with its lock held by `guard`, so its
        // stack is not concurrently mutated.
        unsafe { get_backtrace_common(core::ptr::from_ref(self), fp, out_bt) };
    }
}

/// Converts a raw scheduling state byte to its short display string (`thread_state_to_str`).
pub(super) fn thread_state_to_str(raw_state: u8) -> &'static str {
    match ThreadStateKind::try_from(raw_state) {
        Ok(ThreadStateKind::Initial) => "init",
        Ok(ThreadStateKind::Suspended) => "susp",
        Ok(ThreadStateKind::Ready) => "rdy",
        Ok(ThreadStateKind::Running) => "run",
        Ok(ThreadStateKind::Blocked | ThreadStateKind::BlockedReadLock) => "blok",
        Ok(ThreadStateKind::Sleeping) => "slep",
        Ok(ThreadStateKind::Death) => "deth",
        Err(_) => "unkn",
    }
}

/// Emits the verbose multi-line thread dump (`full_dump == true` path of [`dump_thread_raw`]).
///
/// Outlined so the verbose multi-line dump stays off [`dump_thread_raw`]'s stack frame on the
/// summary path.
///
/// # Safety
///
/// Same requirements as [`dump_thread_raw`], and `ss` must point to `t`'s `SchedulerState`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn dump_thread_full_raw(
    t: *const Thread,
    ss: *const scheduler::SchedulerState,
    oname_bytes: &[u8],
    tname_bytes: &[u8],
    raw_state: u8,
    state: Result<ThreadStateKind, u8>,
    profile_bytes: &[u8],
    runtime: i64,
    owq_empty: bool,
    pid: zx_koid_t,
    tid: zx_koid_t,
) {
    // Dominating alignment checks fold repeated raw-pointer dereference UB checks in debug builds.
    debug_assert!(!t.is_null() && t.is_aligned());
    debug_assert!(!ss.is_null() && ss.is_aligned());

    if debug::dprintf::dprintf_enabled(debug::dprintf::INFO) {
        // SAFETY: `ss` points to `t`'s `SchedulerState` storage; fields are read by value through
        // the raw pointer.
        let (curr_cpu, last_cpu, hard_affinity, soft_affinity, remaining_time_slice) = unsafe {
            (
                (*ss).curr_cpu as i32,
                (*ss).last_cpu as i32,
                (*ss).hard_affinity,
                (*ss).soft_affinity,
                ((*ss).time_slice_ns - (*ss).time_slice_used_ns).raw_value(),
            )
        };
        kprint::kprint!("dump_thread: t {:p} ({:s}:{:s})\n", t, oname_bytes, tname_bytes);
        kprint::kprint!(
            "\tstate {:s}, curr/last cpu {}/{}, hard_affinity {:#x}, soft_cpu_affinity {:#x}, \
             {:s}, remaining time slice {}\n",
            thread_state_to_str(raw_state),
            curr_cpu,
            last_cpu,
            hard_affinity,
            soft_affinity,
            profile_bytes,
            remaining_time_slice,
        );
        kprint::kprint!(
            "\truntime_ns {}, runtime_s {}\n",
            runtime,
            runtime / DurationMono::from_seconds(1).into_nanos(),
        );
    }

    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
    unsafe { Thread::stack(t) }.dump_info(debug::dprintf::INFO);

    if debug::dprintf::dprintf_enabled(debug::dprintf::INFO) {
        // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller; `entry` is an
        // `Option<ThreadStartRoutine>` (guaranteed null-pointer optimized to pointer size) read as
        // a raw `*const c_void` for diagnostic printing.
        let (flags, entry, arg) = unsafe {
            (
                (*t).flags.load(),
                (&raw const (*t).task_state.entry).cast::<*const c_void>().read(),
                (*t).task_state.arg,
            )
        };
        // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
        let (blocking_wq, blocked_status, interruptible) =
            unsafe { ThreadState::dump_fields_raw(&raw const (*t).wait_queue_state) };
        // Read the raw `aspace` pointer directly (returning null if in `Death`, matching
        // `GetAspaceRefLocked().get()`) without bumping/dropping the `RefPtr` refcount during a
        // potentially unlocked panic dump.
        let aspace = if state == Ok(ThreadStateKind::Death) {
            core::ptr::null_mut()
        } else {
            // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
            unsafe { (*t).aspace.load(Ordering::Relaxed) }
        };
        // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
        let user_thread = unsafe { Thread::user_thread_ptr(t) };
        kprint::kprint!(
            "\tentry {:p}, arg {:p}, flags 0x{:x} {:s}{:s}{:s}{:s}\n",
            entry,
            arg,
            flags,
            if (flags & THREAD_FLAG_DETACHED) != 0 { "Dt" } else { "" },
            if (flags & THREAD_FLAG_FREE_STRUCT) != 0 { "Ft" } else { "" },
            if (flags & THREAD_FLAG_IDLE) != 0 { "Id" } else { "" },
            if (flags & THREAD_FLAG_VCPU) != 0 { "Vc" } else { "" },
        );
        kprint::kprint!(
            "\twait queue {:p}, blocked_status {}, interruptible {:s}, wait queues owned {:s}\n",
            blocking_wq,
            blocked_status,
            if interruptible { "yes" } else { "no" },
            if owq_empty { "no" } else { "yes" },
        );
        kprint::kprint!("\taspace {:p}\n", aspace);
        kprint::kprint!("\tuser_thread {:p}, pid {:u}, tid {:u}\n", user_thread, pid, tid);
    }

    // SAFETY: `t` points to a valid, live, initialized `Thread` and the caller either holds `t`'s
    // lock or is in a kernel panic.
    unsafe { crate::arch_rs::ops::dump_thread(t) };
}

/// Dump debugging info about the specified thread (`ThreadDumper::DumpLocked`).
///
/// Operates via raw-pointer field projections on `t` without forming a whole-struct `&Thread` or
/// `&SchedulerState`, as this function is called both with `t`'s lock held (`Thread::dump`,
/// `Thread::dump_all`, `Thread::dump_tid`) and unlocked during a panic
/// (`Thread::dump_during_panic`, `Thread::dump_all_during_panic`, `Thread::dump_tid_during_panic`).
///
/// # Safety
///
/// `t` must point to a valid, live, initialized [`Thread`] whose `user_thread`, if non-null,
/// points to a live `ThreadDispatcher`. The caller must either hold `t`'s lock or be in a kernel
/// panic, where the reads are best effort and may observe concurrent updates.
#[inline(never)]
unsafe fn dump_thread_raw(t: *const Thread, match_owner: Option<&CStr>, full_dump: bool) {
    // Dominating alignment check folds repeated raw-pointer dereference UB checks in debug builds.
    debug_assert!(!t.is_null() && t.is_aligned());

    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
    if !unsafe { Thread::canary_valid_ptr(t) }
        && debug::dprintf::dprintf_enabled(debug::dprintf::INFO)
    {
        kprint::kprint!("dump_thread WARNING: thread at {:p} has bad magic\n", t);
    }

    let oname = NameArray::from_fill(|oname| {
        // SAFETY: `t` points to a valid, live, initialized `Thread` whose `user_thread`, if
        // non-null, points to a live `ThreadDispatcher`.
        unsafe { Thread::owner_name_ptr(t, oname) }
    });
    let oname_bytes = oname.as_bytes();
    if let Some(match_owner) = match_owner
        && oname_bytes != match_owner.to_bytes()
    {
        return;
    }
    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
    let tname = unsafe { Thread::name_copy_ptr(t) };
    let tname_bytes = tname.as_bytes();

    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller; projecting
    // `scheduler_state` via raw pointer avoids forming a whole-struct `&SchedulerState`.
    let ss = unsafe { (*t).scheduler_state.get().cast::<scheduler::SchedulerState>() };
    debug_assert!(!ss.is_null() && ss.is_aligned());
    // SAFETY: Reading `state` as a raw `u8` avoids enum discriminant UB if `t` is corrupted during
    // a panic dump.
    let raw_state = unsafe { (&raw const (*ss).state).cast::<u8>().read() };
    let state = ThreadStateKind::try_from(raw_state);

    // SAFETY: `ss` points to `t`'s `SchedulerState` storage; copy the `Copy` value out before
    // calling `.raw_value()` so no reference into `*ss` is formed.
    let mut runtime = DurationMono(unsafe { (*ss).runtime_ns }.raw_value());
    if state == Ok(ThreadStateKind::Running) {
        // SAFETY: `ss` points to `t`'s `SchedulerState` storage; copy the `Copy` value out before
        // calling `.raw_value()` so no reference into `*ss` is formed.
        let recent =
            current_mono_time() - InstantMono(unsafe { (*ss).last_started_running }.raw_value());
        runtime = runtime + recent;
    }
    let runtime = runtime.0;

    // SAFETY: `ss` points to `t`'s `SchedulerState` storage; `EffectiveProfile` raw helpers read
    // individual fields without forming `&EffectiveProfile`.
    let ep = unsafe { &raw const (*ss).effective_profile };
    let mut profile_buf = [0u8; 64];
    // SAFETY: `ep` points to `t`'s `EffectiveProfile` storage.
    let profile_bytes = if unsafe { scheduler::EffectiveProfile::discipline_raw(ep) }
        == scheduler::SchedDiscipline::Fair
    {
        // SAFETY: `ep` points to `t`'s `EffectiveProfile` storage; copy the `Copy` value out
        // before calling `.raw_value()` so no reference into `*ep` is formed.
        let weight = unsafe { (*ep).weight }.raw_value();
        kprint::kformat!(&mut profile_buf, "Fair (w {})", weight)
    } else {
        // SAFETY: `ep` points to `t`'s `EffectiveProfile` storage.
        debug_assert!(
            unsafe { scheduler::EffectiveProfile::discipline_raw(ep) }
                == scheduler::SchedDiscipline::Deadline
        );
        // SAFETY: `ep` is a deadline `EffectiveProfile`.
        let dl = unsafe { scheduler::EffectiveProfile::deadline_raw(ep) };
        let capacity = dl.capacity_ns.raw_value();
        let deadline = dl.deadline_ns.raw_value();
        kprint::kformat!(&mut profile_buf, "Deadline (c,d = {},{})", capacity, deadline)
    };

    // Read `head` directly through the raw pointer so we never form an `&OwnedWaitQueueList`
    // (which could alias a live `Pin<&mut OwnedWaitQueueList>` if a panic struck mid-update).
    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller, `KCell` is
    // `#[repr(transparent)]` over `OwnedWaitQueueList`, and `OwnedWaitQueueList` is `#[repr(C)]`
    // with `head: *mut OwnedWaitQueue` as its only non-ZST field (asserted in mod.rs).
    let owq_empty = fbl::is_sentinel_ptr(unsafe {
        (&raw const (*t).owned_wait_queues).cast::<*const OwnedWaitQueue>().read()
    });
    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
    let pid = unsafe { Thread::pid_ptr(t) };
    // SAFETY: `t` points to a valid, live, initialized `Thread` per the caller.
    let tid = unsafe { Thread::tid_ptr(t) };

    if full_dump {
        // SAFETY: Forwarded from caller; `ss` is `t`'s `SchedulerState`.
        unsafe {
            dump_thread_full_raw(
                t,
                ss,
                oname_bytes,
                tname_bytes,
                raw_state,
                state,
                profile_bytes,
                runtime,
                owq_empty,
                pid,
                tid,
            );
        }
    } else {
        kprint::kprint!(
            "thr {:p} st {:>4s} owq {} {:s} pid {:u} tid {:u} run_ns {} ({:s}:{:s})\n",
            t,
            thread_state_to_str(raw_state),
            u8::from(!owq_empty),
            profile_bytes,
            pid,
            tid,
            runtime,
            oname_bytes,
            tname_bytes,
        );
    }
}

/// Reads a `usize` word at `ptr` from a kernel stack with bounds
/// `[stack_base, stack_max + size_of::<usize>())` if `ptr` lies within `[stack_base, stack_max]`
/// (`ReadStack`).
///
/// # Safety
///
/// `[stack_base, stack_max + size_of::<usize>())` must be the live kernel stack range of a
/// [`Thread`] whose stack is not concurrently being torn down or mutated at
/// `[ptr, ptr + size_of::<usize>())` (e.g., the calling thread or a locked non-running thread).
// TODO(https://fxbug.dev/584127903): Consider moving this method to the KernelStack class. That's
// probably a better home for it.
#[inline]
unsafe fn read_stack(stack_base: usize, stack_max: usize, ptr: usize) -> Option<usize> {
    if !crate::arch_rs::vm::is_kernel_address(ptr) || ptr < stack_base || ptr > stack_max {
        return None;
    }
    // SAFETY: `[ptr, ptr + size_of::<usize>())` was just verified to be in-bounds of the live
    // kernel stack; `read_unaligned` does not require `ptr` to be aligned to `usize`.
    Some(unsafe { core::ptr::with_exposed_provenance::<usize>(ptr).read_unaligned() })
}

/// Unwinds `thread`'s stack starting from `fp` and populates `out_bt` (`GetBacktraceCommon`).
///
/// # Safety
///
/// If `thread` is non-null and `fp != 0`, `thread` must point to a valid, live [`Thread`] whose
/// stack is not concurrently being torn down or mutated in the unwound frames (e.g., `thread` is
/// the calling thread or a locked non-running thread).
unsafe fn get_backtrace_common(thread: *const Thread, mut fp: usize, out_bt: &mut Backtrace) {
    // Be sure that all paths out of this function leave with `out_bt` either
    // properly filled in or empty.
    out_bt.reset();

    // Without frame pointers, don't even try.  The compiler should optimize out
    // the body of all the callers if it's not present.
    if !crate::arch_rs::with_frame_pointers() {
        return;
    }

    // Perhaps we don't yet have a thread context?
    if thread.is_null() {
        return;
    }

    if fp == 0 {
        return;
    }

    // SAFETY: `thread` is a valid, live `Thread` per the caller, and its `KernelStack` bounds
    // remain invariant across the unwind loop.
    let stack = unsafe { Thread::stack(thread) };
    let stack_base = stack.base();
    // Guard against zero or tiny stack bounds (e.g., CPU 0's bootstrap idle thread has an
    // unmapped `KernelStack` with base and top equal to 0).
    let Some(stack_max) = stack.top().checked_sub(size_of::<usize>()) else {
        return;
    };

    for _ in 0..Backtrace::MAX_SIZE {
        #[allow(unused_mut)]
        let mut actual_fp = fp;

        // RISC-V has a nonstandard frame pointer which points to the CFA instead of
        // the previous frame pointer. Since the frame pointer and return address are
        // always just below the CFA, subtract 16 bytes to get to the actual frame pointer.
        #[cfg(target_arch = "riscv64")]
        {
            actual_fp = actual_fp.wrapping_sub(16);
        }

        // SAFETY: `[stack_base, stack_max + size_of::<usize>())` is `thread`'s live kernel stack.
        let Some(pc) = (unsafe { read_stack(stack_base, stack_max, actual_fp.wrapping_add(8)) })
        else {
            break;
        };
        out_bt.push_back(pc);
        // SAFETY: `[stack_base, stack_max + size_of::<usize>())` is `thread`'s live kernel stack.
        let Some(next_fp) = (unsafe { read_stack(stack_base, stack_max, actual_fp) }) else {
            break;
        };
        fp = next_fp;
    }
}

/// Logs the relevant stack memory addresses of the current thread at the `CRITICAL` debug level.
///
/// This is useful during a thread dump.
///
/// # Safety
///
/// This CPU must have a constructed current [`Thread`] (`ConstructFirstThread` has completed on
/// this CPU), and its stack must not be concurrently initialized or torn down (see
/// [`Thread::stack`]).
pub unsafe fn dump_current_stack() {
    // SAFETY: The caller guarantees `current_get()` returns a valid, constructed `Thread` that
    // meets the requirements of `Thread::stack`.
    unsafe { Thread::stack(current_get()) }.dump_info(debug::dprintf::CRITICAL);
}

/// Dumps the information of the current thread during a panic (`Thread::Current::DumpDuringPanic`),
/// skipping thread locks.
///
/// If `full` is `true`, a multi-line verbose dump of thread information is performed; otherwise a
/// single short summary line is dumped.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's per-CPU state (`%gs.base` on x86-64) is initialized and
///   `ConstructFirstThread` has completed (`!current_get().is_null()` on x86-64).
/// - Interrupts are disabled on the calling CPU, and this function is called during a kernel panic
///   after peer CPUs have been halted (e.g., after `platform_panic_start()`), so no local IRQ or
///   other CPU can concurrently mutate the current thread's fields while `DumpDuringPanic` reads
///   them without acquiring `Thread::get_lock()`.
#[inline]
pub unsafe fn current_dump_during_panic(full: bool) {
    // SAFETY: Discharged by this function's `# Safety` contract: the calling CPU has interrupts
    // disabled and a valid, constructed current `Thread`, and peer CPUs are halted in panic
    // context so lock-skipping reads do not race with concurrent mutations.
    unsafe { Thread::dump_during_panic(current_get(), full) };
}

/// Generate a backtrace for the calling thread.
///
/// `out_bt` will be `reset()` prior to be filled in and if a backtrace cannot
/// be obtained, it will be left empty.
#[inline(never)]
pub fn current_get_backtrace(out_bt: &mut Backtrace) {
    let fp = crate::get_frame!() as usize;
    // SAFETY: `current_get()` is either null (handled by `get_backtrace_common`) or the running
    // calling thread whose stack frames at and above `fp` are live for the duration of this call.
    unsafe { get_backtrace_common(current_get(), fp, out_bt) };

    // (https://fxbug.dev/42179766): Force the function to not tail call `get_backtrace_common`.
    // This will make sure the frame pointer we grabbed at the top
    // of the function is still valid across the call.
    // SAFETY: Empty inline assembly has no side effects.
    unsafe { core::arch::asm!("", options(nomem, nostack, preserves_flags)) };
}

/// Generate a backtrace for the calling thread starting at frame pointer `fp`.
///
/// `out_bt` will be `reset()` prior to be filled in and if a backtrace cannot
/// be obtained, it will be left empty.
///
/// # Safety
///
/// The caller must ensure that:
/// - On ARM64 and RISC-V, `ConstructFirstThread` has completed on the calling CPU; on x86-64,
///   `%gs.base` is initialized and `%gs:current_thread` is either null or points to a valid,
///   constructed `Thread` whose `KernelStack` metadata is not concurrently modified.
/// - Whenever `fp` falls within `[stack.base(), stack.top())` on the calling thread, `fp` is a
///   valid, aligned, initialized frame pointer on the calling thread's stack (or mapped stack
///   memory read during crash/panic/NMI dumping with no conflicting live `&mut` borrows over
///   `[stack.base(), stack.top())`).
#[inline]
pub unsafe fn current_get_backtrace_with_fp(fp: usize, out_bt: &mut Backtrace) {
    // SAFETY: `current_get()` is either null or the calling thread, and the caller guarantees
    // per-CPU/thread initialization and that `fp` satisfies `read_stack`'s stack initialization
    // and non-aliasing requirements.
    unsafe { get_backtrace_common(current_get(), fp, out_bt) };
}
