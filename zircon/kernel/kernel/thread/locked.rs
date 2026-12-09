// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::{
    ContextSwitchFn, MigrateFn, OwnedWaitQueueList, THREAD_SIGNAL_KILL, Thread,
    ThreadListLockClass, get_arch, migrate_list, scheduler_state,
};
use crate::kconcurrent::{
    CallsiteInfo as CltTag, ChainLock, ChainLockProof, IrqSave, SingleChainLockGuard,
    SingleChainLockScope,
};
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::{SchedulerState, ThreadStateKind};
use crate::kernel::types::{cpu_mask_t, cpu_num_t};
use crate::kernel::wait_queue::ThreadState;
use crate::ksync_kernel::NoIrqSavePolicy;
use crate::platform_rs::timer::{DurationMono, InstantMono};
use crate::vm::vm_aspace::VmAspace;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use ksync::LockToken;

/// Accessors and locked operations for a [`Thread`] guarded by its chain lock.
impl<'p> ChainLockProof<'p, Thread> {
    /// Returns a shared reference to this thread's [`SchedulerState`].
    #[inline]
    pub fn scheduler_state(&self) -> &SchedulerState {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards `scheduler_state`.
        unsafe { self.owner().scheduler_state_unchecked() }
    }

    /// Raw pointer to the [`scheduler::SchedulerState`] storage of this thread.
    ///
    /// Never dereferenced into a reference to the whole `scheduler::SchedulerState`: some of its
    /// fields (`start_time`, `finish_time`, `time_slice_*`, `activation_count`, and
    /// `subtree_invariants`) are guarded by the owning scheduler's `queue_lock_` rather than by
    /// the thread's lock, and `curr_cpu`/`last_cpu` are read lock-free. Use the field-projecting
    /// accessors below to reach the fields guarded by the thread's lock.
    #[inline]
    fn scheduler_state_ptr(&self) -> *mut scheduler::SchedulerState {
        self.owner().scheduler_state.get().cast::<scheduler::SchedulerState>()
    }

    /// Raw place of the `state` member of this thread's [`scheduler::SchedulerState`].
    ///
    /// Only the single field is projected: a reference covering the whole struct would also
    /// cover members guarded by the scheduler's `queue_lock_` (`start_time`, `finish_time`,
    /// `activation_count`, `subtree_invariants`, the run-queue node) and members read lock-free
    /// (`curr_cpu`/`last_cpu`), none of which the thread lock alone may touch.
    #[inline]
    fn state_ptr(&self) -> *mut ThreadStateKind {
        let p = self.scheduler_state_ptr();
        // SAFETY: `p` points at the live storage of the thread's `scheduler::SchedulerState`;
        // `&raw mut` projects the field place without forming a reference to the surrounding
        // struct.
        unsafe { &raw mut (*p).state }
    }

    /// Returns the scheduling state of this thread.
    #[inline]
    pub fn state(&self) -> ThreadStateKind {
        // SAFETY: `self` proves the thread lock is held, which is the only lock `state` is
        // written under, and no reference to the surrounding struct is formed.
        unsafe { *self.state_ptr() }
    }

    /// Sets this thread's address space pointer to `aspace` and returns the previous one, without
    /// switching the hardware address space. Only the current thread may change its own address
    /// space pointer; the one exception is initialization, before the thread is running.
    ///
    /// # Safety
    ///
    /// This thread has not started running. Until `aspace` is replaced, or this thread is
    /// destroyed or has context-switched for the last time, `aspace` is statically allocated or
    /// a reference to it is held elsewhere (normally by this thread's process): other threads take
    /// new references to it through [`Self::get_aspace_ref_locked`].
    #[inline]
    pub unsafe fn switch_aspace(&mut self, aspace: NonNull<VmAspace>) -> Option<NonNull<VmAspace>> {
        debug_assert!(self.state() == ThreadStateKind::Initial);
        // `Relaxed` is enough: other threads read `aspace` only while holding the thread lock,
        // which `self` proves is held, and this thread reads it only after it starts running, which
        // takes that lock again.
        let old_aspace = self.owner().aspace.load(Ordering::Relaxed).cast::<VmAspace>();
        self.owner().aspace.store(aspace.as_ptr().cast::<c_void>(), Ordering::Relaxed);
        NonNull::new(old_aspace)
    }

    /// Sets the thread's state to `ThreadStateKind::Blocked`.
    #[inline]
    pub fn set_blocked(&mut self) {
        // SAFETY: As in `state`; the unique borrow of `self` excludes other writers under the
        // thread lock.
        unsafe { *self.state_ptr() = ThreadStateKind::Blocked };
    }

    /// Sets the thread's state to `ThreadStateKind::BlockedReadLock`.
    #[inline]
    pub fn set_blocked_read_lock(&mut self) {
        // SAFETY: As in `set_blocked`.
        unsafe { *self.state_ptr() = ThreadStateKind::BlockedReadLock };
    }

    /// Sets the thread's state to `ThreadStateKind::Sleeping`.
    #[inline]
    pub fn set_sleeping(&mut self) {
        // SAFETY: As in `set_blocked`.
        unsafe { *self.state_ptr() = ThreadStateKind::Sleeping };
    }

    /// Sets the thread's state to `ThreadStateKind::Suspended`.
    #[inline]
    pub(super) fn set_suspended(&mut self) {
        // SAFETY: As in `set_blocked`.
        unsafe { *self.state_ptr() = ThreadStateKind::Suspended };
    }

    /// Sets the thread's scheduling state (for unit tests).
    #[cfg(ktest)]
    #[inline]
    pub(crate) fn set_state(&mut self, state: ThreadStateKind) {
        // SAFETY: As in `set_blocked`.
        unsafe { *self.state_ptr() = state };
    }

    /// Returns this thread's base profile.
    #[inline]
    pub(crate) fn base_profile(&self) -> &scheduler::BaseProfile {
        let p = self.scheduler_state_ptr();
        // SAFETY: `self` proves `self.owner().lock()` is held, which guards `base_profile`, and
        // `&(*p).base_profile` projects only the field place without forming a reference to the
        // whole `scheduler::SchedulerState`.
        unsafe { &(*p).base_profile }
    }

    /// Returns this thread's base profile mutably.
    #[inline]
    pub(crate) fn base_profile_mut(&mut self) -> &mut scheduler::BaseProfile {
        let p = self.scheduler_state_ptr();
        // SAFETY: As in `base_profile`; the unique borrow of `self` ensures no other reference to
        // `base_profile` is live.
        unsafe { &mut (*p).base_profile }
    }

    /// Returns this thread's inherited profile values.
    #[inline]
    pub(crate) fn inherited_profile_values(&self) -> &scheduler::InheritedProfileValues {
        let p = self.scheduler_state_ptr();
        // SAFETY: `self` proves `self.owner().lock()` is held, which guards
        // `inherited_profile_values`, and `&(*p).inherited_profile_values` projects only that
        // field.
        unsafe { &(*p).inherited_profile_values }
    }

    /// Returns this thread's inherited profile values mutably.
    #[inline]
    pub(crate) fn inherited_profile_values_mut(
        &mut self,
    ) -> &mut scheduler::InheritedProfileValues {
        let p = self.scheduler_state_ptr();
        // SAFETY: As in `inherited_profile_values`; the unique borrow of `self` ensures no other
        // reference to `inherited_profile_values` is live.
        unsafe { &mut (*p).inherited_profile_values }
    }

    /// Returns this thread's effective profile.
    #[inline]
    pub(crate) fn effective_profile(&self) -> &scheduler::EffectiveProfile {
        let p = self.scheduler_state_ptr();
        // SAFETY: `self` proves `self.owner().lock()` is held, which guards `effective_profile`,
        // and `&(*p).effective_profile` projects only that field.
        unsafe { &(*p).effective_profile }
    }

    /// Marks this thread's base profile dirty without forming `&mut EffectiveProfile` or
    /// `&mut SchedulerState`, so concurrent `queue_lock_` raw-pointer readers of the profile
    /// parameters on `Ready` or `Running` threads are not aliased.
    ///
    /// # Safety
    ///
    /// If the thread is blocked in a wait queue, the caller must also hold that queue's lock:
    /// wait queue ordering hooks form `&EffectiveProfile` (covering `dirty_flags` when
    /// `scheduler_extra_invariant_validation` is enabled) under the queue's lock alone.
    #[inline]
    pub(crate) unsafe fn mark_base_profile_changed(&mut self) {
        let p = self.scheduler_state_ptr();
        // SAFETY: `self` proves `self.owner().lock()` is held exclusively and, if the thread is
        // blocked in a wait queue, the caller holds that queue's lock too. `&raw mut` projects
        // `effective_profile` without forming a reference to `SchedulerState` or
        // `EffectiveProfile`, and `mark_base_profile_changed_raw` touches only `dirty_flags`.
        unsafe {
            scheduler::EffectiveProfile::mark_base_profile_changed_raw(
                &raw mut (*p).effective_profile,
            );
        }
    }

    /// Marks this thread's inherited profile dirty without forming `&mut EffectiveProfile` or
    /// `&mut SchedulerState`, so concurrent `queue_lock_` raw-pointer readers of the profile
    /// parameters on `Ready` or `Running` threads are not aliased.
    ///
    /// # Safety
    ///
    /// If the thread is blocked in a wait queue, the caller must also hold that queue's lock:
    /// wait queue ordering hooks form `&EffectiveProfile` (covering `dirty_flags` when
    /// `scheduler_extra_invariant_validation` is enabled) under the queue's lock alone.
    #[inline]
    pub(crate) unsafe fn mark_inherited_profile_changed(&mut self) {
        let p = self.scheduler_state_ptr();
        // SAFETY: As in `mark_base_profile_changed`.
        unsafe {
            scheduler::EffectiveProfile::mark_inherited_profile_changed_raw(
                &raw mut (*p).effective_profile,
            );
        }
    }

    /// Recomputes this thread's effective profile from its `base_profile` and
    /// `inherited_profile_values` without forming a reference to the whole
    /// [`scheduler::SchedulerState`].
    ///
    /// # Safety
    ///
    /// - If the thread is blocked in a wait queue, the caller must also hold that queue's lock
    ///   (wait queue ordering hooks read `&EffectiveProfile` under the queue's lock alone).
    /// - If the thread is associated with a scheduler (`Ready` or `Running`), the caller must also
    ///   hold that scheduler's `queue_lock_` (scheduler paths read `effective_profile` fields
    ///   under `queue_lock_` alone).
    #[inline]
    pub(crate) unsafe fn recompute_effective_profile(&mut self) {
        let p = self.scheduler_state_ptr();
        // SAFETY: `self` proves `self.owner().lock()` is held exclusively, which guards
        // `base_profile` and `inherited_profile_values`, and the caller's contract excludes
        // concurrent wait-queue and scheduler `queue_lock_` readers of `effective_profile`. Each
        // field place is projected individually from the raw pointer without forming a reference
        // to the surrounding `scheduler::SchedulerState`, and the three fields are disjoint.
        unsafe {
            let bp = &(*p).base_profile;
            let ipv = &(*p).inherited_profile_values;
            let ep = &mut (*p).effective_profile;
            ep.recompute(bp, ipv);
        }
    }

    /// Returns this thread's dynamic scheduling parameters, as
    /// `(start_time, finish_time, time_slice_ns, time_slice_used_ns)`.
    ///
    /// These fields are guarded by the owning scheduler's `queue_lock_`, so the values are only
    /// stable if the thread is not in a run queue (for example, because it is blocked, or because
    /// it is the current thread and preemption is disabled).
    #[inline]
    pub(crate) fn dynamic_parameters(
        &self,
    ) -> (
        scheduler::SchedTime,
        scheduler::SchedTime,
        scheduler::SchedDuration,
        scheduler::SchedDuration,
    ) {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`. The fields are read by
        // value through the raw pointer without forming a reference to the whole struct, matching
        // the C++ reads made while holding only the thread's lock.
        unsafe {
            ((*ss).start_time, (*ss).finish_time, (*ss).time_slice_ns, (*ss).time_slice_used_ns)
        }
    }

    /// Returns this thread's remaining time slice (`remaining_time_slice_ns()`).
    #[inline]
    pub(crate) fn remaining_time_slice_ns(&self) -> scheduler::SchedDuration {
        let (_, _, time_slice_ns, time_slice_used_ns) = self.dynamic_parameters();
        scheduler::SchedDuration::from(time_slice_ns - time_slice_used_ns)
    }

    /// Returns this thread's activation count (`activation_count()`).
    #[inline]
    pub(crate) fn activation_count(&self) -> u64 {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, and `activation_count` is
        // read by value through the raw pointer without forming a reference to the whole struct.
        unsafe { (*ss).activation_count }
    }

    /// Returns the time at which this thread last started running (`last_started_running()`).
    #[inline]
    pub(crate) fn last_started_running(&self) -> scheduler::SchedTime {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, and
        // `last_started_running` is read by value through the raw pointer without forming a
        // reference to the whole struct.
        unsafe { (*ss).last_started_running }
    }

    /// Returns this thread's accumulated runtime in nanoseconds (`runtime_ns()`).
    #[inline]
    fn runtime_ns(&self) -> scheduler::SchedDuration {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, holding `self.owner()`'s
        // `ChainLock` (`self`) prevents concurrent scheduler writes to `runtime_ns`, and reading by
        // value through the raw pointer avoids forming a reference to the whole struct.
        unsafe { (*ss).runtime_ns }
    }

    /// Returns the CPU this thread is currently running on, or `INVALID_CPU` if it is not running
    /// (`curr_cpu()`).
    #[inline]
    pub fn curr_cpu(&self) -> cpu_num_t {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, holding `self.owner()`'s
        // `ChainLock` (`self`) prevents concurrent scheduler writes to `curr_cpu`, and reading by
        // value through the raw pointer avoids forming a reference to the whole struct.
        unsafe { (*ss).curr_cpu }
    }

    /// Returns the CPU this thread last ran on, or `INVALID_CPU` if it has never run
    /// (`Thread::LastCpuLocked`).
    #[inline]
    pub fn last_cpu(&self) -> cpu_num_t {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, holding `self.owner()`'s
        // `ChainLock` (`self`) prevents concurrent scheduler writes to `last_cpu`, and reading by
        // value through the raw pointer avoids forming a reference to the whole struct.
        unsafe { (*ss).last_cpu }
    }

    /// Returns the hard CPU affinity mask of this thread (`hard_affinity()`).
    #[inline]
    pub(super) fn hard_affinity(&self) -> cpu_mask_t {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, holding `self.owner()`'s
        // `ChainLock` (`self`) prevents concurrent scheduler writes to `hard_affinity`, and reading
        // by value through the raw pointer avoids forming a reference to the whole struct.
        unsafe { (*ss).hard_affinity }
    }

    /// Returns the soft CPU affinity mask of this thread (`soft_affinity()`).
    #[inline]
    pub(super) fn soft_affinity(&self) -> cpu_mask_t {
        let ss = self.scheduler_state_ptr();
        // SAFETY: `ss` points to `self.owner()`'s live `SchedulerState`, holding `self.owner()`'s
        // `ChainLock` (`self`) prevents concurrent scheduler writes to `soft_affinity`, and reading
        // by value through the raw pointer avoids forming a reference to the whole struct.
        unsafe { (*ss).soft_affinity }
    }

    /// Returns a `RefPtr` to this thread's current address space as long as the thread has not
    /// Computes the total time the thread has spent running on a CPU while holding its lock.
    #[inline]
    pub fn runtime(&self) -> DurationMono {
        let mut runtime = DurationMono(self.runtime_ns().raw_value());
        if self.state() == ThreadStateKind::Running {
            let recent = crate::platform_rs::timer::current_mono_time()
                - InstantMono(self.last_started_running().raw_value());
            runtime = runtime + recent;
        }
        runtime
    }

    /// Returns a strong reference to this thread's address space, or `None` if it has no address
    /// space or has entered the [`ThreadStateKind::Death`] state (`Thread::GetAspaceRefLocked`).
    #[inline]
    pub fn get_aspace_ref_locked(&self) -> Option<fbl::RefPtr<VmAspace>> {
        // Holding `self.owner()`'s lock (`self`) while checking
        // `self.state() != ThreadStateKind::Death` synchronizes with `current_exit` transitioning
        // the thread to `Death` under the thread lock.
        // `Acquire` pairs with the `Release` store in `switch_aspace_raw`, which is made without
        // the thread lock; the store made under the lock (`Self::switch_aspace`) is ordered by
        // the lock.
        let cur_aspace = self.owner().aspace.load(Ordering::Acquire).cast::<VmAspace>();
        if cur_aspace.is_null() || self.state() == ThreadStateKind::Death {
            return None;
        }

        // SAFETY: Per rule #1 for `aspace` in `Thread::get_aspace_ref`, holding `self.owner()`'s
        // lock while `self.state() != ThreadStateKind::Death` guarantees that `cur_aspace` points
        // to a live, ref-counted `VmAspace` (`VmAspace: Recyclable`, kept alive by the thread's
        // process or static storage) for the duration of this call. The `Acquire` load, or the
        // thread lock for a store made under it, makes the initialization of `*cur_aspace` happen
        // before this call, whose reference count increment is `Relaxed`.
        Some(unsafe { VmAspace::clone_from_ptr(cur_aspace) })
    }

    /// Returns a reference to this thread's [`ThreadState`].
    #[inline]
    pub fn wait_queue_state(&self) -> &'p ThreadState {
        // `ThreadState`'s own members are `KCell`s and tree bookkeeping with their own protocols,
        // so handing out the reference needs no lock proof beyond the thread outliving `'p`.
        &self.owner().wait_queue_state
    }

    /// Returns the list of `OwnedWaitQueue`s this thread owns.
    pub(crate) fn owned_wait_queues(&self) -> &OwnedWaitQueueList {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `owned_wait_queues`.
        unsafe { self.owner().owned_wait_queues.get(self.token()) }
    }

    /// Returns the list of `OwnedWaitQueue`s this thread owns mutably.
    pub(crate) fn owned_wait_queues_mut(&mut self) -> Pin<&mut OwnedWaitQueueList> {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `owned_wait_queues`; the unique borrow of `self` ensures no other
        // reference to `owned_wait_queues` is live. `Pin::new_unchecked`: every `Thread` is pinned
        // in memory for its whole life, so the embedded list never moves.
        unsafe { Pin::new_unchecked(thread.owned_wait_queues.get_mut(token)) }
    }

    /// Returns the policy exception code saved by
    /// [`signal_policy_exception`](super::signal_policy_exception).
    pub(super) fn extra_policy_exception_code(&self) -> u32 {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `extra_policy_exception_code`.
        *unsafe { self.owner().extra_policy_exception_code.get(self.token()) }
    }

    /// Returns the policy exception code mutably.
    pub(super) fn extra_policy_exception_code_mut(&mut self) -> &mut u32 {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `extra_policy_exception_code`; the unique borrow of `self` ensures no
        // other reference is live.
        unsafe { thread.extra_policy_exception_code.get_mut(token) }
    }

    /// Returns the policy exception data saved by
    /// [`signal_policy_exception`](super::signal_policy_exception).
    pub(super) fn extra_policy_exception_data(&self) -> u32 {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `extra_policy_exception_data`.
        *unsafe { self.owner().extra_policy_exception_data.get(self.token()) }
    }

    /// Returns the policy exception data mutably.
    pub(super) fn extra_policy_exception_data_mut(&mut self) -> &mut u32 {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `extra_policy_exception_data`; the unique borrow of `self` ensures no
        // other reference is live.
        unsafe { thread.extra_policy_exception_data.get_mut(token) }
    }

    /// Returns whether this thread is allowed to own wait queues.
    pub(crate) fn can_own_wait_queues(&self) -> bool {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `can_own_wait_queues`.
        *unsafe { self.owner().can_own_wait_queues.get(self.token()) }
    }

    /// Returns whether this thread is allowed to own wait queues mutably.
    pub(crate) fn can_own_wait_queues_mut(&mut self) -> &mut bool {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `can_own_wait_queues`; the unique borrow of `self` ensures no other
        // reference is live.
        unsafe { thread.can_own_wait_queues.get_mut(token) }
    }

    /// Returns whether user register state has been saved to the thread's `arch_thread`.
    pub(super) fn user_state_saved(&self) -> bool {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `user_state_saved`.
        *unsafe { self.owner().user_state_saved.get(self.token()) }
    }

    /// Returns whether user register state has been saved mutably.
    pub(super) fn user_state_saved_mut(&mut self) -> &mut bool {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `user_state_saved`; the unique borrow of `self` ensures no other
        // reference is live.
        unsafe { thread.user_state_saved.get_mut(token) }
    }

    /// Saves the current user thread's register state into its `arch_thread` if not already saved.
    ///
    /// Returns `true` if the state was saved by this call, or `false` if it was already saved.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`).
    /// - `current` must equal `self.owner()` and point to the currently executing user thread
    ///   (`current_get()`, `!user_thread().is_null()`) with initialized architectural user-state
    ///   storage and original mutable provenance for `arch_save_user_state`.
    #[inline]
    #[must_use]
    pub(super) unsafe fn save_user_state_locked(&mut self, current: *mut Thread) -> bool {
        debug_assert!(core::ptr::eq(self.owner(), current));
        debug_assert!(core::ptr::eq(current, current_get()));
        debug_assert!(!self.owner().user_thread().is_null());

        if self.user_state_saved() {
            core::hint::cold_path();
            return false;
        }
        *self.user_state_saved_mut() = true;
        // SAFETY: Interrupts are disabled, `current` is the currently executing user thread with
        // initialized architectural user-state storage, and `self` proves its lock is held.
        unsafe { crate::arch_rs::save_user_state(current) };
        true
    }

    /// Restores the current user thread's register state from its `arch_thread`.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`).
    /// - `current` must equal `self.owner()` and point to the currently executing user thread
    ///   (`current_get()`, `!user_thread().is_null()`) with initialized architectural user-state
    ///   storage, original mutable provenance for `arch_restore_user_state`, and
    ///   `self.user_state_saved() == true` from a prior [`Self::save_user_state_locked`] call.
    #[inline]
    pub(super) unsafe fn restore_user_state_locked(&mut self, current: *mut Thread) {
        debug_assert!(core::ptr::eq(self.owner(), current));
        debug_assert!(core::ptr::eq(current, current_get()));
        debug_assert!(!self.owner().user_thread().is_null());

        debug_assert!(self.user_state_saved());
        *self.user_state_saved_mut() = false;
        // SAFETY: Interrupts are disabled, `current` is the currently executing user thread whose
        // register state was saved, and `self` proves its lock is held.
        unsafe { crate::arch_rs::restore_user_state(current) };
    }

    /// Returns `true` if it decides to kill the thread, which must be the current thread.
    ///
    /// TODO: move this to CurrentThread, once that becomes a subclass of Thread.
    #[inline]
    pub(super) fn check_kill_signal(&self) -> bool {
        if (self.owner().signals() & THREAD_SIGNAL_KILL) != 0 {
            core::hint::cold_path();
            // Ensure we don't recurse into thread_exit.
            debug_assert!(self.state() != ThreadStateKind::Death);
            true
        } else {
            false
        }
    }

    /// Returns whether a migration is in progress for this thread (`Thread::migrate_pending`).
    #[inline]
    pub fn migrate_pending(&self) -> bool {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards `migrate_pending`.
        *unsafe { self.owner().migrate_pending.get(self.token()) }
    }

    /// Returns whether a migration is in progress mutably.
    #[inline]
    pub(super) fn migrate_pending_mut(&mut self) -> &mut bool {
        let (thread, token) = self.split_mut();
        // SAFETY: As in `migrate_pending`; the unique borrow of `self` ensures no other reference
        // is live.
        unsafe { thread.migrate_pending.get_mut(token) }
    }

    /// Returns whether this thread has a migration callback registered (`Thread::has_migrate_fn`).
    #[inline]
    pub fn has_migrate_fn(&self) -> bool {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards `migrate_fn`.
        unsafe { self.owner().migrate_fn.get(self.token()) }.as_option().is_some()
    }

    /// Returns the migration callback registered for this thread mutably.
    #[inline]
    fn migrate_fn_mut(&mut self) -> &mut Option<MigrateFn> {
        let (thread, token) = self.split_mut();
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards `migrate_fn`; the
        // unique borrow of `self` ensures no other reference is live.
        unsafe { thread.migrate_fn.get_mut(token) }.as_option_mut()
    }

    /// Returns the context-switch callback registered for this thread mutably.
    #[inline]
    fn context_switch_fn_mut(&mut self) -> &mut Option<ContextSwitchFn> {
        let (thread, token) = self.split_mut();
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `context_switch_fn`; the unique borrow of `self` ensures no other reference is live.
        unsafe { thread.context_switch_fn.get_mut(token) }.as_option_mut()
    }

    /// Sets or clears the migration callback for this thread while holding
    /// `Thread::get_list_lock()` and this thread's lock (`Thread::SetMigrateFnLocked`).
    ///
    /// Returns the previously registered callback (if any) so the caller can drop it after
    /// releasing locks and restoring interrupts.
    ///
    /// # Safety
    ///
    /// - [`thread_lists_init`](super::thread_lists_init) must have completed.
    /// - This thread must not have been erased via [`Thread::erase_from_lists_locked`].
    /// - The caller must not currently hold any scheduler `queue_lock_`.
    #[must_use]
    pub unsafe fn set_migrate_fn_locked(
        mut self,
        migrate_fn: Option<MigrateFn>,
        list_token: &mut LockToken<'_, ThreadListLockClass>,
    ) -> Option<MigrateFn> {
        let thread_cpu = self.curr_cpu();
        let queue_guard = core::pin::pin!(ksync::GuardSlot::uninit());
        if thread_cpu != crate::kernel::types::INVALID_CPU {
            // SAFETY: `thread_cpu` is a valid, initialized CPU index because `curr_cpu` is only
            // set to an allocated CPU number or `INVALID_CPU`.
            let scheduler = unsafe { &crate::kernel::percpu::PerCpu::get(thread_cpu).scheduler };
            let _ = ksync::GuardSlot::init(
                queue_guard,
                scheduler.queue_lock().lock_policy_with::<NoIrqSavePolicy>(ksync::source_tag!()),
            );
        }

        // We should never be assigning a new migration function while there is a
        // migration still in progress.
        debug_assert!(migrate_fn.is_none() || !self.migrate_pending());

        let had_migrate_fn = self.has_migrate_fn();
        let has_new_migrate_fn = migrate_fn.is_some();

        // If `migrate_fn` was previously set, remove `this` from `migrate_list`.
        if had_migrate_fn {
            // SAFETY: Caller guarantees `thread_lists_init()` has completed.
            // `migrate_list_node` is only ever linked into `MIGRATE_LIST`, and it is in a
            // container whenever `migrate_fn` is `Some` (maintained by this function and
            // `erase_from_lists_locked`).
            let erased = unsafe { migrate_list(list_token).erase(self.owner()) };
            debug_assert!(erased.is_some());
        }

        let old = core::mem::replace(self.migrate_fn_mut(), migrate_fn);

        // Clear stale state when (un) setting the migrate fn.
        //
        // TODO(https://fxbug.dev/42164826): Cleanup the migrate fn feature and associated state
        // and clearly define and check invariants.
        *self.migrate_pending_mut() = false;

        // If `migrate_fn` is valid, add `this` to `migrate_list`.
        if has_new_migrate_fn {
            let ptr = NonNull::from(self.owner());
            // SAFETY: Caller guarantees `thread_lists_init()` has completed. `self.owner()`
            // is a valid, pinned `Thread` not currently in `MIGRATE_LIST` (either it was not in
            // `MIGRATE_LIST` or it was just erased above), and remains allocated until erased in
            // `set_migrate_fn_locked` or `erase_from_lists_locked`.
            unsafe { migrate_list(list_token).push_front_raw(ptr) };
        }

        old
    }

    /// Sets or clears the context-switch callback for this thread while holding its lock
    /// (`Thread::SetContextSwitchFnLocked`).
    ///
    /// Returns the previously registered callback (if any) so the caller can drop it after
    /// releasing the thread lock and restoring interrupts.
    #[inline]
    #[must_use]
    pub fn set_context_switch_fn_locked(
        mut self,
        context_switch_fn: Option<ContextSwitchFn>,
    ) -> Option<ContextSwitchFn> {
        core::mem::replace(self.context_switch_fn_mut(), context_switch_fn)
    }
}

/// Validated `(thread, tag)` target for [`thread_lock_guard!`].
///
/// Constructed exclusively via [`ThreadLockGuard::target`], which requires the caller to verify
/// the thread-lifetime, chain-lock transaction, and non-blocking preconditions inside an `unsafe`
/// block.
pub struct ThreadLockTarget {
    thread: NonNull<Thread>,
    tag: CltTag,
}

/// A thread's lock, held with interrupts disabled until the guard is dropped: the
/// `SingleChainLockGuard{IrqSaveOption, thread->get_lock(), tag}` that a C++ scope would hold.
///
/// Acquire via [`thread_lock_guard!`], which declares the hidden stack slot and guard together in
/// the caller's lexical scope so the slot cannot be overwritten or outlived and the guard cannot
/// be passed to `core::mem::forget`.
#[must_use = "if unused, the thread lock is released immediately"]
pub struct ThreadLockGuard<'slot> {
    _scope: SingleChainLockScope<'slot, 'static, IrqSave>,
    thread: NonNull<Thread>,
}

impl ThreadLockGuard<'_> {
    /// Validates `thread` and `tag` into a [`ThreadLockTarget`] for [`thread_lock_guard!`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `thread` is non-null and points to a valid `Thread` allocation that remains live until
    ///   the `ThreadLockGuard` constructed from the returned [`ThreadLockTarget`] has finished
    ///   dropping (not merely while the guard is in scope, since releasing the lock allows another
    ///   CPU to acquire it and free the `Thread`).
    /// - When passed to [`thread_lock_guard!`], the calling CPU is not already in a chain lock
    ///   transaction, none starts while the guard lives, and execution does not block on this CPU
    ///   before the guard is dropped.
    #[inline]
    pub unsafe fn target(thread: *mut Thread, tag: CltTag) -> ThreadLockTarget {
        debug_assert!(!thread.is_null());
        // SAFETY: Caller guarantees `thread` is non-null.
        ThreadLockTarget { thread: unsafe { NonNull::new_unchecked(thread) }, tag }
    }
}

impl<'slot> ThreadLockGuard<'slot> {
    /// Internal acquisition entry point used by [`thread_lock_guard!`].
    ///
    /// # Safety
    ///
    /// `slot` must be a stack local that outlives the returned guard and is not overwritten,
    /// moved, or deallocated before the guard is dropped, and the returned guard must be dropped
    /// (never `core::mem::forget`ted) on this CPU before anything that can block.
    #[doc(hidden)]
    #[inline]
    pub unsafe fn lock_target(
        slot: &'slot mut MaybeUninit<SingleChainLockGuard<'static, IrqSave>>,
        target: ThreadLockTarget,
    ) -> ThreadLockGuard<'slot> {
        let ThreadLockTarget { thread, tag } = target;
        // SAFETY:
        // - `Thread::lock_ptr(thread.as_ptr())`: projects only the `lock` field without forming a
        //   whole-struct `&Thread`.
        // - `ClassedChainLock::as_chain_lock()`: the returned `&ChainLock` is handed directly to
        //   `SingleChainLockGuard::new_in_place` and never escapes this function, so it is never
        //   used to release the lock outside `_scope` or create overlapping guards while this
        //   `ThreadLockGuard` or any proof minted from it is live.
        // - Lifetime extension to `&'static ChainLock`: `_scope` stores this reference privately
        //   and only dereferences it during lock acquisition and release in `Drop`; the caller of
        //   `ThreadLockGuard::target` guarantees `thread`'s allocation stays live until `Drop` has
        //   returned, and the reference is never exposed to callers.
        // - `SingleChainLockGuard::new_in_place`: `slot` is valid writable storage that stays
        //   pinned until the returned `SingleChainLockScope` drops on this CPU (never forgotten),
        //   and no chain lock transaction is active on this CPU per `ThreadLockGuard::target`'s
        //   contract.
        let scope = unsafe {
            let lock: &'static ChainLock = (*Thread::lock_ptr(thread.as_ptr())).as_chain_lock();
            SingleChainLockGuard::new_in_place(slot, IrqSave, lock, tag)
        };
        Self { _scope: scope, thread }
    }

    /// Returns the raw pointer to the locked thread.
    #[inline]
    pub fn thread(&self) -> *mut Thread {
        self.thread.as_ptr()
    }

    /// Returns a pointer to the architecture-specific state (`arch_thread`) of the locked thread.
    #[inline]
    pub fn arch(&self) -> *mut c_void {
        // SAFETY: `ThreadLockGuard::target`'s caller guarantees the thread is a live `Thread`.
        unsafe { get_arch(self.thread()) }
    }

    /// Checks whether user state is saved for the locked thread, like C++
    /// `Thread::IsUserStateSavedLocked()`.
    #[inline]
    pub fn is_user_state_saved_locked(&self) -> bool {
        // SAFETY: `self.thread` is a live `Thread` (`ThreadLockGuard::target`'s contract) whose
        // lock `_scope` acquired and holds until drop; the temporary proof does not escape this
        // call.
        unsafe { ChainLockProof::from_acquiring_guard(self.thread.as_ref()) }.user_state_saved()
    }

    /// Returns a reference to the [`SchedulerState`] of the locked thread.
    #[inline]
    pub fn scheduler_state(&self) -> &SchedulerState {
        // SAFETY: `ThreadLockGuard::target`'s caller guarantees the thread is a live `Thread`, and
        // this guard holds its lock.
        unsafe { scheduler_state(self.thread()) }
    }

    /// Mints a [`ChainLockProof`] proving that the locked thread's chain lock is held.
    #[inline]
    pub fn proof(&mut self) -> ChainLockProof<'_, Thread> {
        // SAFETY: `self.thread` points to a live `Thread` for the lifetime of this guard
        // (`ThreadLockGuard::target`'s contract), and `_scope` acquired (never adopted) its lock
        // and holds it until drop. The proof is bounded by the unique borrow of `self`.
        unsafe { ChainLockProof::from_acquiring_guard(self.thread.as_ref()) }
    }
}

/// Acquires the thread lock described by `$target` ([`ThreadLockTarget`]) with interrupts disabled
/// in a hidden stack slot and binds `$guard` as `&mut ThreadLockGuard<'_>` for the remainder of
/// the enclosing lexical scope.
///
/// `$target` is evaluated outside the macro's internal `unsafe` block, so callers must construct
/// it via `unsafe { ThreadLockGuard::target(thread, tag) }` with an explicit `// SAFETY:` comment.
///
/// # Example
/// ```ignore
/// // SAFETY: `thread` stays live past this scope, no CLT is active, and we do not block.
/// thread_lock_guard!(guard, unsafe { ThreadLockGuard::target(thread, clt_tag!("example")) });
/// let proof = guard.proof();
/// ```
#[macro_export]
macro_rules! thread_lock_guard {
    ($guard:ident, $target:expr $(,)?) => {
        let mut __thread_lock_guard_slot = ::core::mem::MaybeUninit::uninit();
        let __thread_lock_guard_target: $crate::kernel::thread::ThreadLockTarget = $target;
        // SAFETY: `__thread_lock_guard_scope` is bound in the same lexical scope immediately after
        // `__thread_lock_guard_slot` and cannot be named, moved, or passed to `core::mem::forget`
        // by the caller, ensuring it drops on this CPU before `__thread_lock_guard_slot` goes out
        // of scope. The thread-lifetime, CLT, and non-blocking preconditions were discharged when
        // constructing `__thread_lock_guard_target`.
        let mut __thread_lock_guard_scope = unsafe {
            $crate::kernel::thread::ThreadLockGuard::lock_target(
                &mut __thread_lock_guard_slot,
                __thread_lock_guard_target,
            )
        };
        #[allow(unused_variables)]
        let $guard: &mut $crate::kernel::thread::ThreadLockGuard<'_> =
            &mut __thread_lock_guard_scope;
    };
}
pub use thread_lock_guard;
