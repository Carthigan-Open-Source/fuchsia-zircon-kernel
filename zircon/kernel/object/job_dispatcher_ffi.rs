// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::channel_dispatcher::ChannelDispatcher;
use super::exceptionate::Exceptionate;
use super::handle::KernelHandle;
use super::job_dispatcher::{JobDispatcher, JobDispatcherState};
use super::job_policy::JobPolicy;
use super::process_dispatcher::ProcessDispatcher;
use crate::kernel::task_runtime_stats::TaskRuntimeStats;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use fbl::RefPtr;
use ksync::LockToken;
use zx_status::Status;
use zx_types::{
    zx_info_job_t, zx_koid_t, zx_policy_basic_v1_t, zx_policy_basic_v2_t, zx_policy_timer_slack_t,
    zx_rights_t, zx_status_t,
};

unsafe extern "C" {
    /// Allocates and constructs a `JobDispatcher`, returning a pointer exported with an acquired
    /// reference count, or null if memory is exhausted.
    ///
    /// # Safety
    ///
    /// `parent` must be null or carry an acquired reference count that is transferred to this
    /// function, and `policy` must point to a valid `JobPolicy`.
    pub(super) fn cpp_job_dispatcher_alloc(
        parent: *mut JobDispatcher,
        policy: *const JobPolicy,
    ) -> *mut JobDispatcher;

    /// Shuts down `job`'s normal and debug exceptionates while `job`'s lock is held.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `exceptionate_` and `debug_exceptionates_`
    /// move to Rust.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher` whose state lock is held by the caller.
    pub(super) fn cpp_job_dispatcher_shutdown_exceptionates_locked(job: *mut JobDispatcher);

    /// Accumulates `stats` into `job`'s exited-process stats under `job`'s lock.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `exited_process_runtime_stats_` moves to
    /// Rust.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher` whose state lock is held by the caller.
    pub(super) fn cpp_job_dispatcher_accumulate_exited_process_stats_locked(
        job: *mut JobDispatcher,
        stats: &TaskRuntimeStats,
    );

    /// Sets basic policy (v1) on the given job.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    /// `policy` must point to `count` valid elements of `zx_policy_basic_v1_t`.
    pub(super) fn cpp_job_dispatcher_set_basic_policy_v1(
        job: *mut JobDispatcher,
        mode: u32,
        policy: *const zx_policy_basic_v1_t,
        count: usize,
    ) -> zx_status_t;

    /// Sets basic policy (v2) on the given job.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    /// `policy` must point to `count` valid elements of `zx_policy_basic_v2_t`.
    pub(super) fn cpp_job_dispatcher_set_basic_policy_v2(
        job: *mut JobDispatcher,
        mode: u32,
        policy: *const zx_policy_basic_v2_t,
        count: usize,
    ) -> zx_status_t;

    /// Sets timer slack policy on the given job.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    /// `policy` must point to a valid `zx_policy_timer_slack_t`.
    pub(super) fn cpp_job_dispatcher_set_timer_slack_policy(
        job: *mut JobDispatcher,
        policy: *const zx_policy_timer_slack_t,
    ) -> zx_status_t;

    /// Sets whether this job should be killed on out-of-memory events.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_set_kill_on_oom(job: *mut JobDispatcher, value: bool);

    /// Kills the lowest child job that has kill_on_oom set.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_kill_job_with_kill_on_oom(job: *mut JobDispatcher) -> bool;

    /// Gets info struct for the job.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    /// `info_out` must point to writable memory for `zx_info_job_t`.
    pub(super) fn cpp_job_dispatcher_get_info(
        job: *const JobDispatcher,
        info_out: *mut zx_info_job_t,
    );

    /// Returns the accumulated runtime statistics for the given job.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_get_runtime_stats(
        job: *const JobDispatcher,
    ) -> zx_types::zx_info_task_runtime_t;

    /// Enumerates child jobs or child processes of the given job.
    ///
    /// `user_koids`, `out_count`, and `out_avail` are user pointers. `user_koids` is expected to
    /// point to a buffer capable of holding at least `max` KOIDs and `user_count` and `out_avail`
    /// are expected to point to writable memory for `usize`.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_enumerate_children(
        job: *const JobDispatcher,
        user_koids: *mut zx_types::zx_koid_t,
        max: usize,
        is_jobs: bool,
        out_count: *mut usize,
        out_avail: *mut usize,
    ) -> zx_status_t;

    /// Returns a pointer to the job's normal `Exceptionate`.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_exceptionate(job: *mut JobDispatcher) -> *mut Exceptionate;

    /// Creates a debug `Exceptionate` on `job` backed by `channel`.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`, and `channel` must point to a valid
    /// `KernelHandle<ChannelDispatcher>`.
    pub(super) fn cpp_job_dispatcher_create_debug_exceptionate(
        job: *mut JobDispatcher,
        channel: *mut KernelHandle<ChannelDispatcher>,
        thread_rights: zx_rights_t,
        process_rights: zx_rights_t,
    ) -> zx_status_t;

    /// Looks up a direct child job of `job` by `koid`, returning an exported
    /// `RefPtr<JobDispatcher>` raw pointer (or null if not found).
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_lookup_job_by_id(
        job: *mut JobDispatcher,
        koid: zx_koid_t,
    ) -> *mut JobDispatcher;

    /// Looks up a direct child process of `job` by `koid`, returning an exported
    /// `RefPtr<ProcessDispatcher>` raw pointer (or null if not found).
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`.
    pub(super) fn cpp_job_dispatcher_lookup_process_by_id(
        job: *mut JobDispatcher,
        koid: zx_koid_t,
    ) -> *mut ProcessDispatcher;

    /// Initializes `out_policy` with a copy of `job`'s policy.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`, and `out_policy` must point to valid, aligned,
    /// non-overlapping uninitialized memory for a `JobPolicy`.
    pub(super) fn cpp_job_dispatcher_get_policy(
        job: *const JobDispatcher,
        out_policy: *mut MaybeUninit<JobPolicy>,
    );

    /// Recursively walks the job/process tree rooted at `job`, invoking `on_job` and `on_process`
    /// (with `ctx`) on each node. Returns false if any callback returns false; returns true
    /// otherwise.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`, and `ctx` must remain valid for the duration
    /// of the call for use by `on_job` and `on_process`.
    pub(super) fn cpp_job_dispatcher_enumerate_children_recursive(
        job: *mut JobDispatcher,
        ctx: *mut c_void,
        on_job: unsafe extern "C" fn(*mut c_void, *mut JobDispatcher) -> bool,
        on_process: unsafe extern "C" fn(*mut c_void, *mut ProcessDispatcher) -> bool,
    ) -> bool;

    /// Walks the direct children of `job`, invoking `on_job` and `on_process` (with `ctx`) on each
    /// direct child. Returns false if any callback returns false; returns true otherwise.
    ///
    /// # Safety
    ///
    /// `job` must point to a valid `JobDispatcher`, and `ctx` must remain valid for the duration
    /// of the call for use by `on_job` and `on_process`.
    #[cfg(ktest)]
    pub(super) fn cpp_job_dispatcher_enumerate_direct_children(
        job: *mut JobDispatcher,
        ctx: *mut c_void,
        on_job: unsafe extern "C" fn(*mut c_void, *mut JobDispatcher) -> bool,
        on_process: unsafe extern "C" fn(*mut c_void, *mut ProcessDispatcher) -> bool,
    ) -> bool;
}

// Exported FFI functions for C++ callers:

/// Initializes `JobDispatcherState` in-place.
///
/// # Safety
///
/// `state` must be a non-null, aligned pointer with exclusive write access to uninitialized memory
/// for `JobDispatcherState` that remains pinned until dropped in-place by
/// `rust_job_dispatcher_state_destroy` prior to deallocation. `parent` must be null (root job) or
/// a valid `JobDispatcher` pointer whose acquired reference count is transferred to this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_state_init(
    state: *mut JobDispatcherState,
    parent: *mut JobDispatcher,
) {
    // SAFETY: The caller guarantees `parent` is null or carries a transferred reference count.
    let parent = unsafe { RefPtr::try_from_raw(parent) };
    let init = JobDispatcherState::init(parent);

    // SAFETY: `__pinned_init` is used directly because `InPlaceWrite::write_pin_init` requires
    // `'static` storage. The caller guarantees `state` is non-null, aligned, exclusively writable,
    // and remains pinned until `rust_job_dispatcher_state_destroy` drops it prior to deallocation.
    let Ok(()) = unsafe { pin_init::PinInit::__pinned_init(init, state) };
}

/// Unlinks `job` from its parent (finishing the parent's dead transition if `job` was its last
/// child). Called by `~JobDispatcher()` before `rust_job_dispatcher_state_destroy`, while the job
/// is still reachable, as a shared object, from its parent's child list.
///
/// # Safety
///
/// Must only be called once, from `JobDispatcher::~JobDispatcher()` (`ref_count == 0`) prior to
/// `rust_job_dispatcher_state_destroy`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_leave_job_tree(job: &JobDispatcher) {
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    unsafe { job.leave_job_tree() };
}

/// Returns the koid of the job's parent, or 0 for the root job.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_get_related_koid(job: &JobDispatcher) -> zx_koid_t {
    job.get_related_koid()
}

/// Returns the job's parent with an acquired reference count, or null for the root job.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_parent(job: &JobDispatcher) -> *mut JobDispatcher {
    job.parent().map_or(core::ptr::null_mut(), |parent| RefPtr::into_raw(parent.clone()).cast_mut())
}

/// Removes `process` from `job`'s child process list.
///
/// # Safety
///
/// `process`'s parent job must be `job` (so that if `process` is linked into a child process list
/// it is `job`'s `procs` list). `process` may already have `ref_count == 0` when called from
/// `~ProcessDispatcher()`, so no un-upgraded `RefPtr` (`RefPtr::from_ref`) may be formed from it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_remove_child_process(
    job: &JobDispatcher,
    process: &ProcessDispatcher,
) {
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    unsafe { job.remove_child_process(process) };
}

/// Terminates `job` and its descendant jobs and processes.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_kill(job: &JobDispatcher, return_code: i64) -> bool {
    job.kill(return_code)
}

// TODO(https://fxbug.dev/542282806): Remove these transitional FFI helpers once remaining C++
// methods move to Rust.

/// Asserts that `job`'s `JobDispatcherState` canary is valid.
///
/// TODO(https://fxbug.dev/542282806): Remove once remaining C++ `JobDispatcher` methods move to
/// Rust.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_assert_canary(job: &JobDispatcher) {
    job.assert_canary();
}

/// Returns `job`'s maximum tree height.
///
/// TODO(https://fxbug.dev/542282806): Remove once remaining C++ `JobDispatcher` methods move to
/// Rust.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_max_height(job: &JobDispatcher) -> u32 {
    job.max_height()
}

/// Returns `job`'s nestable lock order.
///
/// TODO(https://fxbug.dev/542282806): Remove once remaining C++ `JobDispatcher` methods move to
/// Rust.
#[unsafe(no_mangle)]
pub extern "C" fn rust_job_dispatcher_lock_order(job: &JobDispatcher) -> u32 {
    job.lock_order()
}

/// Returns whether `job` currently has no child jobs or child processes.
///
/// TODO(https://fxbug.dev/542282806): Remove once `CanSetPolicy()` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_can_set_policy_locked(job: &JobDispatcher) -> bool {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: `token` belongs to `job`'s state lock with no live mutable borrows.
    unsafe { job.can_set_policy_locked_ffi(&token) }
}

/// Returns `job`'s return code with `job`'s state lock held.
///
/// TODO(https://fxbug.dev/542282806): Remove once `GetInfo()` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_return_code_locked(job: &JobDispatcher) -> i64 {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: `token` belongs to `job`'s state lock with no live mutable borrows.
    unsafe { job.return_code_locked_ffi(&token) }
}

/// Returns whether `job` is killing or dead with `job`'s state lock held.
///
/// TODO(https://fxbug.dev/542282806): Remove once `GetInfo()` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_is_exited_locked(job: &JobDispatcher) -> bool {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: `token` belongs to `job`'s state lock with no live mutable borrows.
    unsafe { job.is_exited_locked_ffi(&token) }
}

/// Returns the number of entries in `job`'s child job list under `job`'s lock.
///
/// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_job_count_locked(job: &JobDispatcher) -> usize {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: `token` belongs to `job`'s state lock with no live mutable borrows.
    unsafe { job.job_count_locked_ffi(&token) }
}

/// Returns the number of entries in `job`'s child process list under `job`'s lock.
///
/// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_process_count_locked(job: &JobDispatcher) -> usize {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: `token` belongs to `job`'s state lock with no live mutable borrows.
    unsafe { job.process_count_locked_ffi(&token) }
}

/// Upgrades each live child job of `job` and passes ownership of its reference to `func`.
///
/// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields, `ctx` must remain valid for sequential calls to `func`, and `func` must
/// keep `job`'s lock continuously held, must not mutate `job`'s child job list, and must retain
/// each passed reference until `job`'s lock is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_take_each_child_job_locked(
    job: &JobDispatcher,
    ctx: *mut c_void,
    func: unsafe extern "C" fn(ctx: *mut c_void, child: *mut JobDispatcher) -> zx_status_t,
) -> zx_status_t {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    Status::result_into_raw(unsafe {
        job.take_each_child_job_locked_ffi(&token, |child| Status::ok(func(ctx, child)))
    })
}

/// Upgrades each live child process of `job` and passes ownership of its reference to `func`.
///
/// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields, `ctx` must remain valid for sequential calls to `func`, and `func` must
/// keep `job`'s lock continuously held, must not mutate `job`'s child process list, and must
/// retain each passed reference until `job`'s lock is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_take_each_child_process_locked(
    job: &JobDispatcher,
    ctx: *mut c_void,
    func: unsafe extern "C" fn(ctx: *mut c_void, child: *mut ProcessDispatcher) -> zx_status_t,
) -> zx_status_t {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    Status::result_into_raw(unsafe {
        job.take_each_child_process_locked_ffi(&token, |child| Status::ok(func(ctx, child)))
    })
}

/// Visits each raw child job pointer in `job`'s child job list under `job`'s lock.
///
/// TODO(https://fxbug.dev/542282806): Remove once `CollectJobsWithOOMBit` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields, and `ctx` must remain valid for sequential calls to `func`. `func` must
/// keep `job`'s lock continuously held, must not mutate `job`'s child job list, must not retain
/// `child` past lock release, and because `child` may have `ref_count == 0` (blocked on `job`'s
/// lock in its destructor before member teardown), `func` must not increment `child`'s refcount
/// directly and may only promote `child` to a `RefPtr` via `MakeRefPtrUpgradeFromRaw` while
/// holding `job`'s lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_for_each_raw_job_locked(
    job: &JobDispatcher,
    ctx: *mut c_void,
    func: unsafe extern "C" fn(ctx: *mut c_void, child: *mut JobDispatcher),
) {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    unsafe { job.for_each_raw_job_locked_ffi(&token, |child| func(ctx, child)) };
}

/// Visits each raw child process pointer in `job`'s child process list under `job`'s lock.
///
/// TODO(https://fxbug.dev/542282806): Remove once `GetTaskRuntimeStats` moves to Rust.
///
/// # Safety
///
/// The caller must hold `job`'s state lock (`get_lock()`) with no live mutable borrows of `job`'s
/// guarded state fields, and `ctx` must remain valid for sequential calls to `func`. `func` must
/// keep `job`'s lock continuously held, must not mutate `job`'s child process list, must not
/// retain `child` past lock release, and because `child` may have `ref_count == 0` (blocked on
/// `job`'s lock in its destructor before member teardown), `func` must not form a `RefPtr` or
/// increment `child`'s refcount directly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_job_dispatcher_for_each_raw_process_locked(
    job: &JobDispatcher,
    ctx: *mut c_void,
    func: unsafe extern "C" fn(ctx: *mut c_void, child: *const ProcessDispatcher),
) {
    // SAFETY: The caller holds `job`'s state lock.
    let token = unsafe { LockToken::new() };
    // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
    unsafe { job.for_each_raw_process_locked_ffi(&token, |child| func(ctx, child)) };
}
