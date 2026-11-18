// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::channel_dispatcher::ChannelDispatcher;
use super::dispatcher::DispatcherOps;
use super::exceptionate::Exceptionate;
use super::handle::KernelHandle;
use super::job_dispatcher_ffi::{
    cpp_job_dispatcher_accumulate_exited_process_stats_locked, cpp_job_dispatcher_alloc,
    cpp_job_dispatcher_create_debug_exceptionate, cpp_job_dispatcher_enumerate_children,
    cpp_job_dispatcher_enumerate_children_recursive, cpp_job_dispatcher_exceptionate,
    cpp_job_dispatcher_get_info, cpp_job_dispatcher_get_policy,
    cpp_job_dispatcher_get_runtime_stats, cpp_job_dispatcher_kill_job_with_kill_on_oom,
    cpp_job_dispatcher_lookup_job_by_id, cpp_job_dispatcher_lookup_process_by_id,
    cpp_job_dispatcher_set_basic_policy_v1, cpp_job_dispatcher_set_basic_policy_v2,
    cpp_job_dispatcher_set_kill_on_oom, cpp_job_dispatcher_set_timer_slack_policy,
    cpp_job_dispatcher_shutdown_exceptionates_locked,
};
use super::job_policy::JobPolicy;
use super::process_dispatcher::ProcessDispatcher;
use super::root_job_observer::RootJobObserver;
use super::singleton::get_root_job_dispatcher;
use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{
    Canary, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount,
    HasRefCountUpgradeable, IsOpaqueRefCounted, Recyclable, RefPtr, SinglyLinkedList,
    SinglyLinkedListContainable, SinglyLinkedListNode, TrackingSize,
};
use ksync::{KMutex, LOCK_FLAGS_NESTABLE, LockToken, guarded};
use object_constants_rs as object_constants;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_JOB_RIGHTS, ZX_JOB_NO_JOBS, ZX_JOB_NO_PROCESSES, ZX_JOB_TERMINATED, ZX_MAX_NAME_LEN,
    ZX_OBJ_TYPE_JOB, ZX_OBJECT_SIGNAL_6, ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL, zx_koid_t,
    zx_policy_basic_v1_t, zx_policy_basic_v2_t, zx_policy_timer_slack_t, zx_rights_t, zx_signals_t,
};

/// Job signal active when a job has no child jobs and no child processes.
///
/// TODO(https://fxbug.dev/42131457): This is a temporary signal that we don't want userspace using
/// (yet?). Either expose this signal to userspace in "zircon/types.h", or remove this signal.
pub const ZX_JOB_NO_CHILDREN: zx_signals_t = ZX_OBJECT_SIGNAL_6;

zr::static_assert!(core::mem::size_of::<zx_policy_basic_v1_t>() == 8);
zr::static_assert!(core::mem::align_of::<zx_policy_basic_v1_t>() == 4);
zr::static_assert!(core::mem::size_of::<zx_policy_basic_v2_t>() == 12);
zr::static_assert!(core::mem::align_of::<zx_policy_basic_v2_t>() == 4);
zr::static_assert!(core::mem::size_of::<zx_policy_timer_slack_t>() == 16);
zr::static_assert!(core::mem::align_of::<zx_policy_timer_slack_t>() == 8);

define_kcounter!(DISPATCHER_JOB_CREATE_COUNT, "dispatcher.job.create", Sum);
define_kcounter!(DISPATCHER_JOB_DESTROY_COUNT, "dispatcher.job.destroy", Sum);

/// The starting max_height value of the root job.
const ROOT_JOB_MAX_HEIGHT: u32 = 32;

/// The name assigned to the root job by [`JobDispatcher::create_root_job`].
const ROOT_JOB_NAME: &[u8] = b"root";

/// Interface for walking a job/process tree.
pub trait JobEnumerator {
    /// Visits a job. If `on_job` returns false, the enumeration stops.
    fn on_job(&mut self, _job: &JobDispatcher) -> bool {
        true
    }

    /// Visits a process. If `on_process` returns false, the enumeration stops.
    fn on_process(&mut self, _proc: &ProcessDispatcher) -> bool {
        true
    }
}

/// Tag for a `JobDispatcher`'s parent's raw job list; exclusively used while holding the parent
/// job's `lock`.
struct JobDispatcherRawListTag;
/// Tag for a `JobDispatcher`'s parent's job list; exclusively used by the single `kill` call that
/// transitions the parent job out of [`State::Ready`] under `lock`.
struct JobDispatcherListTag;

/// Lifecycle state of a [`JobDispatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Accepting children; the only state in which policy can be set.
    Ready,
    /// [`JobDispatcher::kill`] has run; no new children are accepted while the existing ones
    /// are torn down.
    Killing,
    /// Every child is gone and `ZX_JOB_TERMINATED` has been raised.
    Dead,
}

/// A job's raw (non-owning) list of child jobs.
type RawJobList = DoublyLinkedList<NonNull<JobDispatcher>, JobDispatcherRawListTag, TrackingSize>;
/// Owning list of jobs still to be killed, used by [`JobDispatcher::kill`].
type JobList = SinglyLinkedList<RefPtr<JobDispatcher>, JobDispatcherListTag>;

struct ProcessDispatcherRawJobListTag;
struct ProcessDispatcherJobListTag;

impl DoublyLinkedListContainable<ProcessDispatcher, ProcessDispatcherRawJobListTag>
    for ProcessDispatcher
{
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<ProcessDispatcher> {
        // SAFETY: `ProcessDispatcherRawJobListTag` is private to `job_dispatcher.rs`, where all
        // list/node accesses hold the parent job's `JobDispatcherState::lock`.
        unsafe { self.raw_job_list_node() }
    }
}

impl SinglyLinkedListContainable<ProcessDispatcher, ProcessDispatcherJobListTag>
    for ProcessDispatcher
{
    #[inline]
    fn get_node(&self) -> &SinglyLinkedListNode<ProcessDispatcher> {
        // SAFETY: `ProcessDispatcherJobListTag` is private to `job_dispatcher.rs`, where only the
        // unique `kill` caller transitioning the parent job out of `State::Ready` uses the list.
        unsafe { self.job_list_node() }
    }
}

/// A job's raw (non-owning) list of child processes.
type RawProcessList =
    DoublyLinkedList<NonNull<ProcessDispatcher>, ProcessDispatcherRawJobListTag, TrackingSize>;
/// Owning list of processes still to be killed, used by [`JobDispatcher::kill`].
type ProcessList = SinglyLinkedList<RefPtr<ProcessDispatcher>, ProcessDispatcherJobListTag>;

/// Returns whether `obj` is currently linked into the list identified by `Tag`.
fn in_container<T, Tag>(obj: &T) -> bool
where
    T: DoublyLinkedListContainable<T, Tag>,
{
    DoublyLinkedListContainable::<T, Tag>::get_node(obj).in_container()
}

/// Internal state storage for [`JobDispatcher`].
#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct JobDispatcherState {
    /// Canary value verifying a live `JobDispatcherState`.
    canary: Canary<{ fbl::magic(b"JOBD") }>,

    /// Maximum depth of the job tree below this job; one less than the parent's, and
    /// [`ROOT_JOB_MAX_HEIGHT`] for the root job. A job with `max_height == 0` cannot have children.
    max_height: u32,

    /// The parent job, or `None` for the root job. Set once at construction.
    parent: Option<RefPtr<JobDispatcher>>,

    /// The code passed to [`JobDispatcher::kill`], reported through `ZX_INFO_JOB`.
    #[guarded_by(lock)]
    return_code: i64,
    /// Lifecycle state; only ever advances `Ready` -> `Killing` -> `Dead`.
    #[guarded_by(lock)]
    state: State,

    /// Access to the pointers in these lists, especially any promotions to
    /// `RefPtr`, must be handled very carefully, because the children can die
    /// even when `lock` is held. See [`JobDispatcher::take_each_child_locked`] for more details
    /// and for a safe way to enumerate them.
    #[pin]
    #[guarded_by(lock)]
    jobs: RawJobList,
    /// Raw child processes; see `jobs`.
    #[pin]
    #[guarded_by(lock)]
    procs: RawProcessList,

    /// Node through which the parent job links this job into its raw `jobs` list; exclusively
    /// accessed under the parent job's `lock`.
    #[pin]
    raw_list_node: DoublyLinkedListNode<JobDispatcher>,
    /// Node through which [`JobDispatcher::kill`] links this job into its transient [`JobList`];
    /// exclusively accessed by the single `kill` call that transitions the parent job out of
    /// [`State::Ready`] under the parent job's `lock`.
    list_node: SinglyLinkedListNode<JobDispatcher>,

    /// Nestable because every job shares one lock class and recursive tree walks hold a parent's
    /// lock while acquiring a child's, ordered by [`JobDispatcher::lock_order`].
    #[mutex(flags = LOCK_FLAGS_NESTABLE)]
    lock: KMutex<TrackedCriticalMutex>,
}

zr::static_assert_size_and_align!(
    JobDispatcherState,
    object_constants::kJobDispatcherStateSize,
    object_constants::kJobDispatcherStateAlign,
);

impl JobDispatcherState {
    /// Initializes the `JobDispatcherState` in-place.
    ///
    /// `parent` is `None` only for the root job; otherwise it must have `max_height() > 0`
    /// ([`JobDispatcher::create`] rejects deeper nesting with `ZX_ERR_OUT_OF_RANGE` before
    /// allocating).
    pub(super) fn init(
        parent: Option<RefPtr<JobDispatcher>>,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        let max_height = parent.as_ref().map_or(ROOT_JOB_MAX_HEIGHT, |p| {
            p.max_height().checked_sub(1).expect("parent job cannot have children")
        });
        pin_init!(Self {
            canary: Canary::new(),
            max_height,
            parent,
            return_code: 0.into(),
            state: State::Ready.into(),
            jobs <- ksync::kcell_init(DoublyLinkedList::new()),
            procs <- ksync::kcell_init(DoublyLinkedList::new()),
            raw_list_node: DoublyLinkedListNode::new(),
            list_node: SinglyLinkedListNode::new(),
            lock <- KMutex::init(),
            _: {
                // The creation counter is bumped only when the initializer is applied: a
                // `PinInit` dropped without being applied would otherwise count a create with
                // no matching destroy.
                DISPATCHER_JOB_CREATE_COUNT.add(1);
            },
        })
    }
}

#[pinned_drop]
impl PinnedDrop for JobDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        // By the time the state is dropped, `JobDispatcher::leave_job_tree` has already unlinked
        // the job from its parent, so nothing else can reach this state any more.
        DISPATCHER_JOB_DESTROY_COUNT.add(1);
    }
}

crate::object::dispatcher::impl_dispatcher_facade_with_state!(
    /// Implements the Job object kernel interface. Each Job has a parent
    /// Job and zero or more child Jobs and zero or more Child processes. This
    /// creates a DAG (tree) that connects every living task in the system.
    /// This is critically important because of the bottoms up refcount nature of
    /// the system in which the scheduler keeps alive the thread and the thread keeps
    /// alive the process, so without the Job it would not be possible to enumerate
    /// or control the tasks in the system for which there are no outstanding handles.
    ///
    /// The second important job of the Job is to apply policies that cannot otherwise
    /// be easily enforced by capabilities, for example kernel object creation.
    ///
    /// The third one is to support exception propagation from the leaf tasks to
    /// the root tasks.
    ///
    /// Obviously there is a special case for the 'root' Job whose parent is `None`
    /// and in the current implementation will call platform_halt() when its process
    /// and job count reaches zero. The root job is not exposed to user mode, instead
    /// the single child Job of the root job is given to the userboot process.
    pub struct JobDispatcher,
    JobDispatcherState,
    ZX_OBJ_TYPE_JOB,
    object_constants::kJobDispatcherStateOffset
);

zr::static_assert!(core::mem::size_of::<JobDispatcher>() == 0);

// `JobDispatcher` reference counts live in the C++ `Dispatcher` base, which derives from
// `fbl::RefCountedUpgradeable`, so raw child pointers can be upgraded under the parent's lock.
impl HasRefCountUpgradeable for JobDispatcher {}

impl DoublyLinkedListContainable<JobDispatcher, JobDispatcherRawListTag> for JobDispatcher {
    /// The node through which the parent's raw `jobs` list links this job.
    fn get_node(&self) -> &DoublyLinkedListNode<JobDispatcher> {
        &self.state().raw_list_node
    }
}

impl SinglyLinkedListContainable<JobDispatcher, JobDispatcherListTag> for JobDispatcher {
    /// The node through which a [`JobList`] links this job.
    fn get_node(&self) -> &SinglyLinkedListNode<JobDispatcher> {
        &self.state().list_node
    }
}

impl JobDispatcher {
    /// Returns the default rights for a JobDispatcher handle.
    pub const fn default_rights() -> zx_rights_t {
        ZX_DEFAULT_JOB_RIGHTS
    }

    /// Asserts that `self.state()` carries a live `JOBD` canary.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once remaining C++ `JobDispatcher` methods move to
    /// Rust.
    pub(super) fn assert_canary(&self) {
        self.state().canary.assert();
    }

    /// Unlinks this job from its parent and, if that was the parent's last child, finishes the
    /// parent's dead transition.
    ///
    /// Called from the C++ destructor before [`JobDispatcherState`] is dropped. The job must still
    /// be a complete, shared object at that point: until it has left the parent's `jobs` list, a
    /// tree walk holding the parent's lock can reach it and only then learn from the failed
    /// refcount upgrade that it is dying.
    ///
    /// # Safety
    ///
    /// Must only be called once, from `JobDispatcher::~JobDispatcher()` (`ref_count == 0`) prior
    /// to `rust_job_dispatcher_state_destroy`, with `self.state().lock` not held by the calling
    /// thread. No un-upgraded `RefPtr` (`RefPtr::from_ref`) may be formed from `self`.
    pub(super) unsafe fn leave_job_tree(&self) {
        if let Some(parent) = self.remove_from_job_trees_unlocked() {
            parent.finish_dead_transition_unlocked();
        }
    }

    /// To come up with an order on our recursive locks we take advantage of the fact that our
    /// max_height reduces from parent to child. As we acquire locks from parent->child we can
    /// build an increasing counter by inverting the max_height. We add 1 to the counter just so
    /// the order value of 0 is reserved for the default order when the lock is acquired without an
    /// order being specified.
    pub(super) fn lock_order(&self) -> u32 {
        ROOT_JOB_MAX_HEIGHT - self.max_height() + 1
    }

    /// Calls the provided `func` on all live elements of `children`, which must be one of `jobs`
    /// or `procs`. The callback must retain the `RefPtr` and not destroy it until after this
    /// method returns and the lock is dropped. Stops iterating early if `func` returns an error,
    /// returning that error from this method.
    ///
    /// # Safety
    ///
    /// `children` must be the `jobs` or `procs` list of a `JobDispatcherState` whose `lock` the
    /// caller holds (projected from a live guard of that lock), and `func` must keep that `lock`
    /// continuously held, must not mutate `children`, and must retain each `RefPtr` passed to it
    /// until after that `lock` is released.
    unsafe fn take_each_child_locked<T, Tag>(
        children: &DoublyLinkedList<NonNull<T>, Tag, TrackingSize>,
        mut func: impl FnMut(RefPtr<T>) -> Result<(), Status>,
    ) -> Result<(), Status>
    where
        T: HasRefCount
            + Recyclable
            + HasRefCountUpgradeable
            + IsOpaqueRefCounted
            + DoublyLinkedListContainable<T, Tag>,
    {
        const { assert!(core::mem::size_of::<T>() == 0) };

        // Convert child raw pointers into RefPtrs. This is tricky and requires
        // special logic on the RefPtr class to handle a ref count that can be
        // zero.
        //
        // The main requirement is that `lock` is both controlling child
        // list lookup and also making sure that the child destructor cannot
        // make progress when doing so. In other words, when inspecting the
        // `children` list we can be sure that a given child process or child
        // job is either
        //   - alive, with refcount > 0
        //   - in destruction process but blocked, refcount == 0

        for craw in children.forward_iter() {
            // SAFETY: `craw` is linked into `children`, and a child only unlinks itself (in
            // `remove_child_job` / `remove_child_process`) under the `lock` the caller holds, so
            // its memory stays valid for the duration of this call even if its reference count
            // has already dropped to zero. `T` is a zero-sized `OpaqueRefCountedFacade` wrapping
            // `UnsafeCell<()>`, so `craw: &T` carries zero `Freeze` bytes and preserves provenance.
            let cref = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(core::ptr::from_ref(craw)) };
            let Some(cref) = cref else {
                continue;
            };

            // `cref` might be the last reference at this point. If so,
            // when we drop it in the next iteration the object dtor
            // would be called here with the `lock` held. To avoid that we pass
            // ownership of the refptr to the callback who is required to keep it alive.
            func(cref)?;
        }

        Ok(())
    }

    /// Creates the root job, which has no parent and the root policy.
    pub fn create_root_job() -> RefPtr<JobDispatcher> {
        let Some(job) = Self::alloc(None, &JobPolicy::create_root_policy()) else {
            panic!("root-job: failed to allocate");
        };
        let status = job.set_name(ROOT_JOB_NAME);
        debug_assert!(status.is_ok());
        job
    }

    /// Creates a child `JobDispatcher` under `parent`.
    pub fn create(
        _flags: u32,
        parent: RefPtr<JobDispatcher>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        if parent.max_height() == 0 {
            // The parent job cannot have children.
            return Err(Status::OUT_OF_RANGE);
        }

        let policy = parent.get_policy();
        let new_handle =
            KernelHandle::new(Self::alloc(Some(parent.clone()), &policy).ok_or(Status::NO_MEMORY)?);

        // SAFETY: `new_handle` was just allocated with `Some(parent.clone())` as its parent and
        // has never been linked into any `jobs` list.
        if !unsafe { parent.add_child_job(new_handle.dispatcher()) } {
            return Err(Status::BAD_STATE);
        }

        Ok((new_handle, Self::default_rights()))
    }

    /// Allocates and constructs a `JobDispatcher` (the C++ constructor), returning `None` if
    /// memory is exhausted.
    fn alloc(parent: Option<RefPtr<JobDispatcher>>, policy: &JobPolicy) -> Option<RefPtr<Self>> {
        let parent_raw =
            parent.map_or(core::ptr::null_mut(), |parent| RefPtr::into_raw(parent).cast_mut());
        // SAFETY: `parent_raw` is null or carries an acquired reference count that
        // `cpp_job_dispatcher_alloc` takes ownership of (even on allocation failure), `policy`
        // outlives the call, and `cpp_job_dispatcher_alloc` returns null or a pointer exported
        // with an acquired reference count.
        unsafe { RefPtr::try_from_raw(cpp_job_dispatcher_alloc(parent_raw, policy)) }
    }

    /// Returns the koid of the parent job, or 0 for the root job.
    pub fn get_related_koid(&self) -> zx_koid_t {
        self.parent().map_or(0, |parent| parent.get_koid())
    }

    /// Returns the parent of this job, or `None` for the root job.
    pub fn parent(&self) -> Option<&RefPtr<JobDispatcher>> {
        self.state().parent.as_ref()
    }

    /// Returns the maximum depth of the job tree below this job.
    pub fn max_height(&self) -> u32 {
        self.state().max_height
    }

    /// Registers `process` as a child of this job. Returns false if the job no longer accepts
    /// children (it is killing or dead).
    ///
    /// # Safety
    ///
    /// `process`'s parent job must be `self` and `process` must not yet be linked into any `procs`
    /// list.
    pub(super) unsafe fn add_child_process(&self, process: &RefPtr<ProcessDispatcher>) -> bool {
        self.state().canary.assert();

        ksync::lock!(let mut guard = self.state().lock_lock());
        if *guard.state() != State::Ready {
            return false;
        }
        debug_assert!(!in_container::<_, ProcessDispatcherRawJobListTag>(&**process));
        // SAFETY: `RefPtr::as_ptr` returns a non-null pointer.
        let proc_ptr = unsafe { NonNull::new_unchecked(RefPtr::as_ptr(process).cast_mut()) };
        // SAFETY: The caller guarantees `process`'s parent is `self` and `process` is not yet
        // linked into any `procs` list, and `process`'s destructor unlinks itself under this
        // `lock` in `remove_child_process` before its memory is released.
        unsafe { guard.as_mut().procs_mut().push_back_raw(proc_ptr) };
        self.update_signals_locked(&guard.as_token_guard());
        true
    }

    /// Registers `job` as a child of this job. Returns false if the job no longer accepts
    /// children (it is killing or dead).
    ///
    /// # Safety
    ///
    /// `job`'s parent job must be `self` and `job` must not yet be linked into any `jobs` list.
    unsafe fn add_child_job(&self, job: &RefPtr<JobDispatcher>) -> bool {
        self.state().canary.assert();

        ksync::lock!(let mut guard = self.state().lock_lock());

        if *guard.state() != State::Ready {
            return false;
        }

        // Put the new job after our next-youngest child, or us if we have none.
        //
        // We try to make older jobs closer to the root (both hierarchically and
        // temporally) show up earlier in enumeration.

        // This can only be called once, the job should not already be part
        // of any job tree.
        debug_assert!(!in_container::<_, JobDispatcherRawListTag>(&**job));
        debug_assert!({
            let neighbor: &JobDispatcher = guard.jobs().back().unwrap_or(self);
            !core::ptr::eq(neighbor, RefPtr::as_ptr(job))
        });

        // SAFETY: `RefPtr::as_ptr` returns a non-null pointer.
        let job_ptr = unsafe { NonNull::new_unchecked(RefPtr::as_ptr(job).cast_mut()) };
        // SAFETY: The caller guarantees `job`'s parent is `self` and `job` is not in any `jobs`
        // list yet, and `job`'s destructor unlinks itself under this `lock` in `remove_child_job`
        // before its memory is released.
        unsafe { guard.as_mut().jobs_mut().push_back_raw(job_ptr) };
        self.update_signals_locked(&guard.as_token_guard());
        true
    }

    /// Removes `process` from this job's child list. Safe to call more than once for the same
    /// process.
    ///
    /// # Safety
    ///
    /// `process`'s parent job must be `self` (so that if `process` is linked into a child process
    /// list it is `self.state().procs` protected by `self.state().lock`). `process` may already
    /// have `ref_count == 0` when called from `~ProcessDispatcher()`, so no un-upgraded `RefPtr`
    /// (`RefPtr::from_ref`) may be formed from `process`.
    pub(super) unsafe fn remove_child_process(&self, process: &ProcessDispatcher) {
        self.state().canary.assert();

        let should_die;
        {
            ksync::lock!(let mut guard = self.state().lock_lock());
            // The process dispatcher can call us in its destructor, kill(),
            // or remove_thread().
            if !in_container::<_, ProcessDispatcherRawJobListTag>(process) {
                return;
            }
            // SAFETY: The caller guarantees `process`'s parent job is `self`, so `in_container`
            // checked above under `guard` proves `process` is linked into `self.state().procs`.
            let _ = unsafe { guard.as_mut().procs_mut().erase(process) };

            // Aggregate runtime stats from exiting process.
            let stats = process.get_task_runtime_stats();
            // SAFETY: `guard` holds `self.state().lock` (`get_lock()`), which protects C++
            // `exited_process_runtime_stats_`.
            unsafe {
                cpp_job_dispatcher_accumulate_exited_process_stats_locked(
                    zr::ToMutPtr::to_mut_ptr(self),
                    &stats,
                );
            }
            let token_guard = guard.as_token_guard();
            self.update_signals_locked(&token_guard);
            should_die = self.is_ready_for_dead_transition_locked(&token_guard);
        }

        if should_die {
            self.finish_dead_transition_unlocked();
        }
    }

    /// Removes the given child job from `self`. Returns
    /// [`Self::is_ready_for_dead_transition_locked`] and the caller is responsible for calling
    /// [`Self::finish_dead_transition_unlocked`] if true.
    ///
    /// # Safety
    ///
    /// `job`'s parent job must be `self`, so that if `job` is linked into a child job list it is
    /// `self.state().jobs` protected by `self.state().lock`.
    #[must_use]
    unsafe fn remove_child_job(&self, job: &JobDispatcher) -> bool {
        self.state().canary.assert();

        ksync::lock!(let mut guard = self.state().lock_lock());
        if !in_container::<_, JobDispatcherRawListTag>(job) {
            return false;
        }

        // SAFETY: The caller guarantees `job`'s parent job is `self`, so `in_container` checked
        // above under `guard` proves `job` is linked into `self.state().jobs`.
        let _ = unsafe { guard.as_mut().jobs_mut().erase(job) };
        self.update_signals_locked(&guard.as_token_guard());
        self.is_ready_for_dead_transition_locked(&guard.as_token_guard())
    }

    /// Returns the current lifecycle state, taking the lock to read it.
    fn get_state(&self) -> State {
        ksync::lock!(let guard = self.state().lock_lock());
        *guard.state()
    }

    /// Remove this job from its parent's job list, either when the job was killed or its last
    /// reference was dropped. It's safe to call this multiple times.
    ///
    /// Returns `Some(parent)` if we both had a parent, and our removal caused that parent to return
    /// true for [`Self::is_ready_for_dead_transition_locked`], at which point the caller is
    /// responsible for calling [`Self::finish_dead_transition_unlocked`] on `parent`. Returns
    /// `None` otherwise.
    ///
    /// We cannot be holding our lock when we call this because it requires
    /// locking our parent, and we only nest locks down the tree.
    #[must_use]
    fn remove_from_job_trees_unlocked(&self) -> Option<&RefPtr<JobDispatcher>> {
        self.state().canary.assert();

        self.parent().filter(|parent| {
            // SAFETY: `parent` is `self.parent()`, so if `self` is linked into a `jobs` list it is
            // `parent.state().jobs`.
            unsafe { parent.remove_child_job(self) }
        })
    }

    /// Helper to transition into the [`State::Dead`] state.
    ///
    /// The check for whether we should transition needs to be done under the
    /// lock, but actually moving into the dead state has to be done after
    /// releasing the lock.
    ///
    /// Because `State::Ready -> State::Killing` is irreversible under `lock` and no new children
    /// can be added once `State::Killing` is entered, at most one critical section ever observes
    /// `true` and invokes [`Self::finish_dead_transition_unlocked`].
    fn is_ready_for_dead_transition_locked(
        &self,
        guard: &JobDispatcherStateLockTokenGuard<'_, '_>,
    ) -> bool {
        self.state().canary.assert();
        *guard.state() == State::Killing && guard.jobs().is_empty() && guard.procs().is_empty()
    }

    /// Completes the transition into the [`State::Dead`] state; see
    /// [`Self::is_ready_for_dead_transition_locked`].
    fn finish_dead_transition_unlocked(&self) {
        self.state().canary.assert();

        // Dead transition happens in a loop, since at every step we could be causing a parent to
        // need to finish its dead transition, and this loop allows us to avoid an unbounded
        // recursion.
        let mut current = self;
        loop {
            // Make sure we're killing from the bottom of the tree up or else parent
            // jobs could die before their children.
            //
            // In particular, this means we have to finish dying before leaving the job
            // trees, since the last child leaving the tree can trigger its parent to
            // finish dying.
            debug_assert!(current.parent().is_none_or(|parent| parent.get_state() != State::Dead));
            {
                ksync::lock!(let mut guard = current.state().lock_lock());
                debug_assert_eq!(*guard.state(), State::Killing);
                *guard.as_mut().state_mut() = State::Dead;
                // SAFETY: `guard` holds `current.state().lock` (`get_lock()`), which protects C++
                // `debug_exceptionates_`.
                unsafe {
                    cpp_job_dispatcher_shutdown_exceptionates_locked(zr::ToMutPtr::to_mut_ptr(
                        current,
                    ));
                }
                current.update_state_locked(guard.token(), 0, ZX_JOB_TERMINATED);
            }

            let Some(parent) = current.remove_from_job_trees_unlocked() else {
                break;
            };
            current = &**parent;
        }
    }

    /// Set or clear the signals of this job to reflect its current state.
    fn update_signals_locked(&self, guard: &JobDispatcherStateLockTokenGuard<'_, '_>) {
        // Every job shares one lock class, so `guard`'s type does not prove which job's lock is
        // held; assert per-instance identity here (constant-folded at all call sites).
        assert!(core::ptr::eq(guard.parent(), self.state()));

        // Clear all signals, and mark the appropriate ones active.
        //
        // The active signals take precedence over the clear signals.
        let clear: zx_signals_t = ZX_JOB_NO_JOBS | ZX_JOB_NO_PROCESSES | ZX_JOB_NO_CHILDREN;

        // Removing jobs or processes.
        let mut set: zx_signals_t = 0;
        if guard.procs().is_empty() {
            set |= ZX_JOB_NO_PROCESSES;
        }
        if guard.jobs().is_empty() {
            set |= ZX_JOB_NO_JOBS;
        }
        if guard.jobs().is_empty() && guard.procs().is_empty() {
            set |= ZX_JOB_NO_CHILDREN;
        }

        self.update_state_locked(guard.token(), clear, set);
    }

    /// Terminate the child processes and jobs. Returns `false` if the job is already
    /// in the process of killing, or the children are already terminated. Regardless
    /// of return value, the job now will not accept new children and eventually
    /// transitions to [`State::Dead`]. `return_code` can be obtained via `ZX_INFO_JOB`.
    pub fn kill(&self, return_code: i64) -> bool {
        self.state().canary.assert();

        let mut jobs_to_kill = JobList::default();
        let mut procs_to_kill = ProcessList::default();

        // First transition our 'root' job into the `State::Killing` state. If this cannot be done
        // then we consider `kill` to have failed, otherwise it succeeds and we clean all the
        // children up.
        if !self.kill_one(return_code, &mut jobs_to_kill, &mut procs_to_kill) {
            debug_assert!(jobs_to_kill.is_empty());
            debug_assert!(procs_to_kill.is_empty());
            return false;
        }

        // Since we kill the child jobs first we have a depth-first massacre.
        while let Some(job) = jobs_to_kill.pop_front() {
            let _ = job.kill_one(return_code, &mut jobs_to_kill, &mut procs_to_kill);
        }

        while let Some(proc) = procs_to_kill.pop_front() {
            proc.kill(return_code);
        }

        true
    }

    /// Helper that transitions `self` to [`State::Killing`] and adds the children to `*_to_kill`
    /// lists for further cleanup.
    fn kill_one(
        &self,
        return_code: i64,
        jobs_to_kill: &mut JobList,
        procs_to_kill: &mut ProcessList,
    ) -> bool {
        let should_die;
        {
            ksync::lock!(let mut guard = self.state().lock_lock());
            if *guard.state() != State::Ready {
                return false;
            }

            *guard.as_mut().return_code_mut() = return_code;
            *guard.as_mut().state_mut() = State::Killing;

            // Gather the refs for our children. We can use `take_each_child_locked` since we will
            // be recording and keeping alive the RefPtrs in the callback in the *_to_kill lists.
            // SAFETY: `guard` holds `lock`, from which `jobs` and `procs` are projected.
            let result = unsafe {
                Self::take_each_child_locked(guard.jobs(), |job| {
                    jobs_to_kill.push_front(job);
                    Ok(())
                })
            };
            debug_assert!(result.is_ok());
            // SAFETY: As above.
            let result = unsafe {
                Self::take_each_child_locked(guard.procs(), |proc| {
                    procs_to_kill.push_front(proc);
                    Ok(())
                })
            };
            debug_assert!(result.is_ok());

            should_die = self.is_ready_for_dead_transition_locked(&guard.as_token_guard());
        }

        if should_die {
            self.finish_dead_transition_unlocked();
        }
        true
    }

    /// Called instead of `kill(ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL)`
    /// for the case of critical-to-job process death.
    #[cold]
    pub fn critical_process_kill(&self, dead_process: &ProcessDispatcher) {
        let mut proc_name = [0u8; ZX_MAX_NAME_LEN];
        let status = dead_process.get_name(&mut proc_name);
        debug_assert!(status.is_ok());

        let mut job_name = [0u8; ZX_MAX_NAME_LEN];
        let status = self.get_name(&mut job_name);
        debug_assert!(status.is_ok());

        kprint::kprintln!(
            "critical-process: process '{:s}' ({:u}) died, killing job '{:s}' ({:u})",
            &proc_name,
            dead_process.get_koid(),
            &job_name,
            self.get_koid()
        );

        if core::ptr::eq(self, RefPtr::as_ptr(get_root_job_dispatcher())) {
            RootJobObserver::critical_process_kill(dead_process);
        }

        self.kill(ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL);
    }

    /// Returns whether this job currently has no child jobs or child processes.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `CanSetPolicy()` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock`, held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields.
    pub(super) unsafe fn can_set_policy_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
    ) -> bool {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        // Can't set policy when there are active processes or jobs. This constraint ensures that a
        // process's policy cannot change over its lifetime. Because a process's policy cannot
        // change, the risk of TOCTOU bugs is reduced and we are free to apply policy at the
        // ProcessDispatcher without having to walk up the tree to its containing job.
        guard.procs().is_empty() && guard.jobs().is_empty()
    }

    /// Returns this job's return code under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `GetInfo()` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock`, held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields.
    pub(super) unsafe fn return_code_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
    ) -> i64 {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        *guard.return_code()
    }

    /// Returns whether this job is killing or dead under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `GetInfo()` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock`, held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields.
    pub(super) unsafe fn is_exited_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
    ) -> bool {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        *guard.state() == State::Dead || *guard.state() == State::Killing
    }

    /// Returns the number of entries in this job's child job list under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock`, held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields.
    pub(super) unsafe fn job_count_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
    ) -> usize {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        guard.jobs().len()
    }

    /// Returns the number of entries in this job's child process list under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock`, held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields.
    pub(super) unsafe fn process_count_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
    ) -> usize {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        guard.procs().len()
    }

    /// Upgrades each live child job of this job and passes ownership of its reference to `func`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock` (held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields), and `func` must keep `self.state().lock` continuously
    /// held, must not mutate `self.state().jobs`, and must retain each exported reference until
    /// `self.state().lock` is released.
    pub(super) unsafe fn take_each_child_job_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
        mut func: impl FnMut(*mut JobDispatcher) -> Result<(), Status>,
    ) -> Result<(), Status> {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        // SAFETY: `guard` holds `self.state().lock`, and `func` keeps the lock held, does not
        // mutate `jobs`, and retains each exported `RefPtr` until the lock is dropped.
        unsafe {
            Self::take_each_child_locked(guard.jobs(), |cref| {
                func(RefPtr::into_raw(cref).cast_mut())
            })
        }
    }

    /// Upgrades each live child process of this job and passes ownership of its reference to
    /// `func`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `ForEachChildInLocked` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock` (held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields), and `func` must keep `self.state().lock` continuously
    /// held, must not mutate `self.state().procs`, and must retain each exported reference until
    /// `self.state().lock` is released.
    pub(super) unsafe fn take_each_child_process_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
        mut func: impl FnMut(*mut ProcessDispatcher) -> Result<(), Status>,
    ) -> Result<(), Status> {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        // SAFETY: `guard` holds `self.state().lock`, and `func` keeps the lock held, does not
        // mutate `procs`, and retains each exported `RefPtr` until the lock is dropped.
        unsafe {
            Self::take_each_child_locked(guard.procs(), |cref| {
                func(RefPtr::into_raw(cref).cast_mut())
            })
        }
    }

    /// Visits each raw child job pointer in this job's child job list under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `CollectJobsWithOOMBit()` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock` (held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields). `func` must keep `self.state().lock` continuously
    /// held, must not mutate `self.state().jobs`, must not retain `child` past lock release, and
    /// because `child` may have `ref_count == 0` (blocked on `self.state().lock` in its destructor
    /// before member teardown), `func` must not increment `child`'s refcount directly and may only
    /// promote `child` to a `RefPtr` via `MakeRefPtrUpgradeFromRaw` while holding
    /// `self.state().lock`.
    pub(super) unsafe fn for_each_raw_job_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
        mut func: impl FnMut(*mut JobDispatcher),
    ) {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        for child in guard.jobs().forward_iter() {
            func(zr::ToMutPtr::to_mut_ptr(child));
        }
    }

    /// Visits each raw child process pointer in this job's child process list under `token`.
    ///
    /// TODO(https://fxbug.dev/542282806): Remove once `GetTaskRuntimeStats()` moves to Rust.
    ///
    /// # Safety
    ///
    /// `token` must belong to `self.state().lock` (held by the caller with no live mutable borrows
    /// of `self.state()`'s guarded fields). `func` must keep `self.state().lock` continuously
    /// held, must not mutate `self.state().procs`, must not retain `child` past lock release, and
    /// because `child` may have `ref_count == 0` (blocked on `self.state().lock` in its destructor
    /// before member teardown), `func` must not form a `RefPtr` or increment `child`'s refcount
    /// directly.
    pub(super) unsafe fn for_each_raw_process_locked_ffi(
        &self,
        token: &LockToken<'_, JobDispatcherStateLockClass>,
        mut func: impl FnMut(*const ProcessDispatcher),
    ) {
        debug_assert!(self.state().lock.raw_mutex().is_held());
        // SAFETY: Guaranteed by the caller.
        let guard = unsafe { self.state().guard_lock(token) };
        for proc in guard.procs().forward_iter() {
            func(proc.as_ffi());
        }
    }

    /// Sets basic policy (v1) on this job.
    pub fn set_basic_policy_v1(
        &self,
        mode: u32,
        policy: &[zx_policy_basic_v1_t],
    ) -> Result<(), Status> {
        // SAFETY: `self` is a valid `JobDispatcher` and `policy` points to `policy.len()` elements.
        let status = unsafe {
            cpp_job_dispatcher_set_basic_policy_v1(
                zr::ToMutPtr::to_mut_ptr(self),
                mode,
                policy.as_ptr(),
                policy.len(),
            )
        };
        Status::ok(status)
    }

    /// Sets basic policy (v2) on this job.
    pub fn set_basic_policy_v2(
        &self,
        mode: u32,
        policy: &[zx_policy_basic_v2_t],
    ) -> Result<(), Status> {
        // SAFETY: `self` is a valid `JobDispatcher` and `policy` points to `policy.len()` elements.
        let status = unsafe {
            cpp_job_dispatcher_set_basic_policy_v2(
                zr::ToMutPtr::to_mut_ptr(self),
                mode,
                policy.as_ptr(),
                policy.len(),
            )
        };
        Status::ok(status)
    }

    /// Sets timer slack policy on this job.
    pub fn set_timer_slack_policy(&self, policy: &zx_policy_timer_slack_t) -> Result<(), Status> {
        // SAFETY: `self` is a valid `JobDispatcher` and `policy` points to a valid struct.
        let status = unsafe {
            cpp_job_dispatcher_set_timer_slack_policy(
                zr::ToMutPtr::to_mut_ptr(self),
                core::ptr::from_ref(policy),
            )
        };
        Status::ok(status)
    }

    /// Sets whether this job should be killed during out-of-memory events.
    pub fn set_kill_on_oom(&self, value: bool) {
        // SAFETY: `self` is a valid `JobDispatcher` reference.
        unsafe { cpp_job_dispatcher_set_kill_on_oom(zr::ToMutPtr::to_mut_ptr(self), value) }
    }

    /// Kills the lowest child job that has `kill_on_oom` set.
    pub fn kill_job_with_kill_on_oom(&self) -> bool {
        // SAFETY: `self` is a valid `JobDispatcher` reference.
        unsafe { cpp_job_dispatcher_kill_job_with_kill_on_oom(zr::ToMutPtr::to_mut_ptr(self)) }
    }

    /// Returns information about the job.
    pub fn get_info(&self) -> zx_types::zx_info_job_t {
        let mut info = MaybeUninit::<zx_types::zx_info_job_t>::uninit();
        // SAFETY: `self` is valid and `info` points to uninitialized stack memory.
        unsafe {
            cpp_job_dispatcher_get_info(core::ptr::from_ref(self), info.as_mut_ptr());
            info.assume_init()
        }
    }

    /// Returns aggregate runtime stats for this job and child processes.
    pub fn get_runtime_stats(&self) -> zx_types::zx_info_task_runtime_t {
        // SAFETY: `self` is a valid `JobDispatcher` reference.
        unsafe { cpp_job_dispatcher_get_runtime_stats(core::ptr::from_ref(self)) }
    }

    /// Enumerates child jobs or child processes into user buffer and returns
    /// `(actual_count, available_count)`.
    pub fn enumerate_children(
        &self,
        user_koids: crate::user_copy::UserOutPtr<zx_types::zx_koid_t>,
        max: usize,
        is_jobs: bool,
    ) -> Result<(usize, usize), Status> {
        let mut count = 0usize;
        let mut avail = 0usize;
        // SAFETY: `self` is a valid `JobDispatcher` reference and `user_koids` is a user pointer.
        let status = unsafe {
            cpp_job_dispatcher_enumerate_children(
                core::ptr::from_ref(self),
                user_koids.as_ptr(),
                max,
                is_jobs,
                &mut count,
                &mut avail,
            )
        };
        Status::ok(status)?;
        Ok((count, avail))
    }

    /// Returns the job's normal `Exceptionate`.
    #[inline]
    pub fn exceptionate(&self) -> &Exceptionate {
        // SAFETY: `self` is a valid `JobDispatcher`, which owns `exceptionate_` for its entire
        // lifetime.
        unsafe { &*cpp_job_dispatcher_exceptionate(zr::ToMutPtr::to_mut_ptr(self)) }
    }

    /// Creates a debug `Exceptionate` on this job backed by `channel_handle`.
    pub fn create_debug_exceptionate(
        &self,
        mut channel_handle: KernelHandle<ChannelDispatcher>,
        thread_rights: zx_rights_t,
        process_rights: zx_rights_t,
    ) -> Result<(), Status> {
        // SAFETY: `self` and `channel_handle` are valid.
        Status::ok(unsafe {
            cpp_job_dispatcher_create_debug_exceptionate(
                zr::ToMutPtr::to_mut_ptr(self),
                &mut channel_handle,
                thread_rights,
                process_rights,
            )
        })
    }

    /// Looks up a direct child job of this job given its koid.
    #[inline]
    pub fn lookup_job_by_id(
        &self,
        koid: zx_types::zx_koid_t,
    ) -> Option<fbl::RefPtr<JobDispatcher>> {
        // SAFETY: `self` is a valid `JobDispatcher` reference.
        let ptr =
            unsafe { cpp_job_dispatcher_lookup_job_by_id(zr::ToMutPtr::to_mut_ptr(self), koid) };
        // SAFETY: `ptr` is exported via `fbl::ExportToRawPtr` with an acquired refcount, or null.
        unsafe { fbl::RefPtr::try_from_raw(ptr) }
    }

    /// Looks up a direct child process of this job given its koid.
    #[inline]
    pub fn lookup_process_by_id(
        &self,
        koid: zx_types::zx_koid_t,
    ) -> Option<fbl::RefPtr<ProcessDispatcher>> {
        // SAFETY: `self` is a valid `JobDispatcher` reference.
        let ptr = unsafe {
            cpp_job_dispatcher_lookup_process_by_id(zr::ToMutPtr::to_mut_ptr(self), koid)
        };
        // SAFETY: `ptr` is exported via `fbl::ExportToRawPtr` with an acquired refcount, or null.
        unsafe { fbl::RefPtr::try_from_raw(ptr) }
    }

    /// Returns a copy of this job's policy.
    ///
    /// Must not be called with this job's lock held.
    #[inline]
    pub fn get_policy(&self) -> JobPolicy {
        let mut policy = MaybeUninit::<JobPolicy>::uninit();
        // SAFETY: `self` is a valid `JobDispatcher` reference and `&raw mut policy` points to
        // valid, aligned stack storage that `cpp_job_dispatcher_get_policy` unconditionally
        // initializes before returning.
        unsafe {
            cpp_job_dispatcher_get_policy(core::ptr::from_ref(self), &raw mut policy);
            policy.assume_init()
        }
    }

    /// Recursively walks the job/process tree and invokes `je` methods on each
    /// node. The `je` methods are invoked with all parent `JobDispatcher` object
    /// locks held. Returns false if any methods of `je` return false; returns true
    /// otherwise.
    ///
    /// Must not be called with this job's lock held.
    pub fn enumerate_children_recursive<E: JobEnumerator>(&self, je: &mut E) -> bool {
        let ctx_ptr: *mut c_void = core::ptr::from_mut(je).cast();
        // SAFETY: `self` is a valid `JobDispatcher` reference, `ctx_ptr` points to a valid `E`
        // that can be exclusively borrowed for each callback invocation, and the C++ recursive
        // enumeration holds the parent job locks keeping each visited `JobDispatcher` and
        // `ProcessDispatcher` alive for the duration of the callback.
        unsafe {
            cpp_job_dispatcher_enumerate_children_recursive(
                zr::ToMutPtr::to_mut_ptr(self),
                ctx_ptr,
                Self::on_job_shim::<E>,
                Self::on_process_shim::<E>,
            )
        }
    }

    /// Enumerates the direct (non-recursive) children and invokes `je` methods on each node.
    ///
    /// The `je` methods are invoked without the lock of this `JobDispatcher` held, however a
    /// consistent atomic snapshot of children will be given. Returns false if any methods of `je`
    /// return false; returns true otherwise.
    #[cfg(ktest)]
    pub fn enumerate_direct_children<E: JobEnumerator>(&self, je: &mut E) -> bool {
        use super::job_dispatcher_ffi::cpp_job_dispatcher_enumerate_direct_children;

        let ctx_ptr: *mut c_void = core::ptr::from_mut(je).cast();
        // SAFETY: `self` is a valid `JobDispatcher` reference, `ctx_ptr` points to a valid `E`
        // that can be exclusively borrowed for each callback invocation, and the C++ direct
        // enumeration holds a `LiveRefsArray` snapshot keeping each visited `JobDispatcher` and
        // `ProcessDispatcher` alive for the duration of the callback.
        unsafe {
            cpp_job_dispatcher_enumerate_direct_children(
                zr::ToMutPtr::to_mut_ptr(self),
                ctx_ptr,
                Self::on_job_shim::<E>,
                Self::on_process_shim::<E>,
            )
        }
    }

    /// # Safety
    ///
    /// `ctx` must point to a valid `E` that can be exclusively borrowed for the duration of the
    /// callback, and `job` must point to a live `JobDispatcher` for the duration of the callback.
    unsafe extern "C" fn on_job_shim<E: JobEnumerator>(
        ctx: *mut c_void,
        job: *mut JobDispatcher,
    ) -> bool {
        // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
        let (je, job) = unsafe { (&mut *ctx.cast::<E>(), &*job) };
        je.on_job(job)
    }

    /// # Safety
    ///
    /// `ctx` must point to a valid `E` that can be exclusively borrowed for the duration of the
    /// callback, and `proc` must point to a live `ProcessDispatcher` for the duration of the
    /// callback.
    unsafe extern "C" fn on_process_shim<E: JobEnumerator>(
        ctx: *mut c_void,
        proc: *mut ProcessDispatcher,
    ) -> bool {
        // SAFETY: Guaranteed by the caller per this function's `# Safety` contract.
        let (je, proc) = unsafe { (&mut *ctx.cast::<E>(), &*proc) };
        je.on_process(proc)
    }
}

/// JobDispatcher unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "job_dispatcher_tests")]
mod job_dispatcher_tests {
    use super::super::handle::KernelHandle;
    use super::{JobDispatcher, JobEnumerator, ROOT_JOB_MAX_HEIGHT, ZX_JOB_NO_CHILDREN};
    use crate::arch_rs::UserEntryState;
    use crate::object::{
        Dispatcher, ProcessDispatcher, ProcessState, ThreadDispatcher, get_root_job_dispatcher,
    };
    use fbl::RefPtr;
    use unittest::{
        assert_false, assert_gt, assert_true, expect_eq, expect_err, expect_false, expect_ok,
        expect_true, unwrap_ok,
    };
    use zx_status::Status;
    use zx_types::{
        ZX_JOB_NO_JOBS, ZX_JOB_NO_PROCESSES, ZX_JOB_POL_RELATIVE, ZX_JOB_TERMINATED,
        ZX_KOID_INVALID, ZX_POL_ACTION_ALLOW, ZX_POL_ACTION_DENY, ZX_POL_NEW_EVENT,
        ZX_POL_OVERRIDE_DENY, ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL, ZX_TASK_TERMINATED,
        ZX_THREAD_SUSPENDED, zx_koid_t, zx_policy_basic_v2_t, zx_rights_t, zx_signals_t,
    };

    /// Upper bound on the number of tree nodes `test_job_enumerator` records. Arbitrary.
    const INDEX_LIMIT: usize = 20;

    /// Creates a job under a private root job so that nothing here is visible from the real job
    /// tree.
    fn make_job() -> RefPtr<JobDispatcher> {
        let root_job = JobDispatcher::create_root_job();
        unwrap_child(JobDispatcher::create(0, root_job))
    }

    /// Creates a child of `parent`.
    fn make_child(parent: &RefPtr<JobDispatcher>) -> RefPtr<JobDispatcher> {
        unwrap_child(JobDispatcher::create(0, parent.clone()))
    }

    /// Unwraps the result of [`JobDispatcher::create`] into the bare job, dropping the rights.
    fn unwrap_child(
        created: Result<(KernelHandle<JobDispatcher>, zx_rights_t), Status>,
    ) -> RefPtr<JobDispatcher> {
        created.expect("job created").0.release()
    }

    /// Sleeps briefly until all `signals` are asserted on `dispatcher`.
    fn wait_for_signals(dispatcher: &Dispatcher, signals: zx_signals_t) {
        while (dispatcher.poll_signals() & signals) != signals {
            let _ = crate::kernel::thread::sleep_relative(
                crate::platform_rs::timer::DurationMono::from_millis(1),
            );
        }
    }

    /// Creates, pre-suspends, and starts an initial thread in `process`, waiting until it has
    /// parked in `THREAD_SUSPENDED`.
    fn start_suspended_thread(
        process: &RefPtr<ProcessDispatcher>,
        name: &[u8],
    ) -> KernelHandle<ThreadDispatcher> {
        let (thread_handle, _rights) =
            ThreadDispatcher::create(process.clone(), 0, name).expect("thread created");
        let thread = thread_handle.dispatcher();
        // SAFETY: `thread` was just created above and has not started running, and `initialize`
        // runs in normal test thread context (`lock_lock()` also enforces no active transaction).
        unsafe { thread.initialize() }.expect("thread initialized");
        thread.suspend().expect("thread suspended");
        let entry = UserEntryState { pc: 0, sp: 0, arg1: 0, arg2: 0, tp: 0, abi_reg: 0 };
        thread.start(entry, true).expect("thread started");
        wait_for_signals(thread, ZX_THREAD_SUSPENDED);
        thread_handle
    }

    /// One visited task and the job it hangs off.
    #[derive(Clone, Copy, Default)]
    struct Entry {
        /// The task's koid.
        koid: zx_koid_t,
        /// The koid of the task's parent job (`ZX_KOID_INVALID` for the root entry).
        parent_koid: zx_koid_t,
    }

    /// Records the first `INDEX_LIMIT` tasks of a recursive walk and any contract violations.
    struct TestJobEnumerator {
        /// A task without a parent was visited.
        badness: bool,
        /// A callback ran after one of them returned `false`.
        called_after_stop: bool,
        /// Number of populated `entries`.
        index: usize,
        /// Visited tasks, parents before children.
        entries: [Entry; INDEX_LIMIT],
    }

    impl TestJobEnumerator {
        /// Creates an empty `TestJobEnumerator`.
        fn new() -> Self {
            Self {
                badness: false,
                called_after_stop: false,
                index: 0,
                entries: [Entry::default(); INDEX_LIMIT],
            }
        }

        /// Records a task; returns `false` once the table is full to stop the walk.
        fn add_entry(&mut self, koid: zx_koid_t, parent_koid: zx_koid_t) -> bool {
            if self.index >= INDEX_LIMIT {
                // When index >= INDEX_LIMIT a value of false is returned (below) which means that
                // no further on_job or on_process calls should be made. If this is called after
                // that state, then the enumerate_children_recursive code didn't honor the contract
                // about halting on a `return false`.
                self.called_after_stop = true;
                return false;
            }
            self.entries[self.index] = Entry { koid, parent_koid };
            self.index += 1;
            self.index < INDEX_LIMIT
        }
    }

    impl JobEnumerator for TestJobEnumerator {
        fn on_job(&mut self, job: &JobDispatcher) -> bool {
            let Some(parent) = job.parent() else {
                self.badness = true;
                return false;
            };
            self.add_entry(job.get_koid(), parent.get_koid())
        }

        fn on_process(&mut self, proc: &ProcessDispatcher) -> bool {
            self.add_entry(proc.get_koid(), proc.job().get_koid())
        }
    }

    /// JobDispatcherJobEnumerator
    #[test]
    fn test_job_enumerator() {
        let mut job_enumerator = TestJobEnumerator::new();
        let root_job = get_root_job_dispatcher();
        // Enumerating the children will not add the root job itself. Add it explicitly.
        job_enumerator.add_entry(root_job.get_koid(), ZX_KOID_INVALID);
        root_job.enumerate_children_recursive(&mut job_enumerator);

        assert_false!(job_enumerator.badness, "A pointer was unexpectedly null.");
        assert_false!(job_enumerator.called_after_stop, "Return false didn't halt Enumeration.");

        // There should be at least one job.
        assert_gt!(job_enumerator.index, 0usize, "At least one job");

        // Check that all nodes have a path to the root node.
        for i in 1..job_enumerator.index {
            let mut found_root = false;
            let mut current = job_enumerator.entries[i].parent_koid;
            // All the parents are expected to be in the list prior to the child.
            for k in (1..=i).rev() {
                if current == job_enumerator.entries[k - 1].koid {
                    if k == 1 && current == job_enumerator.entries[0].koid {
                        // The last step should always be at index 0 (the root).
                        found_root = true;
                    }
                    current = job_enumerator.entries[k - 1].parent_koid;
                }
            }
            assert_true!(found_root, "Find root");
        }
    }

    /// JobNoChildrenSignal
    #[test]
    fn test_job_no_children_signal() {
        // Create a new job.
        let (root, _rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()));

        // Ensure all three NO_{JOBS,PROCESSES,CHILDREN} signals are active.
        expect_eq!(
            root.dispatcher().poll_signals(),
            ZX_JOB_NO_PROCESSES | ZX_JOB_NO_JOBS | ZX_JOB_NO_CHILDREN
        );

        // Create a child job.
        let (child_job, _rights) = unwrap_ok!(JobDispatcher::create(0, root.dispatcher().clone()));

        // Ensure the NO_CHILDREN and NO_JOBS signals have cleared.
        expect_eq!(root.dispatcher().poll_signals(), ZX_JOB_NO_PROCESSES);

        // Create a child process.
        let (child_process, _process_rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(root.dispatcher().clone(), b"test-process", 0));

        // Ensure the NO_PROCESSES signal has cleared.
        expect_eq!(root.dispatcher().poll_signals(), 0u32);

        // Kill the child job. Ensure NO_JOBS is active again.
        child_job.dispatcher().kill(0);
        expect_eq!(root.dispatcher().poll_signals(), ZX_JOB_NO_JOBS);

        // Kill the child process. Ensure all three signals are active again.
        child_process.dispatcher().kill(0);
        expect_eq!(
            root.dispatcher().poll_signals(),
            ZX_JOB_NO_PROCESSES | ZX_JOB_NO_JOBS | ZX_JOB_NO_CHILDREN
        );

        root.dispatcher().kill(0);
    }

    /// GetPolicyDuringEnumeration
    #[test]
    fn test_get_policy_during_enumeration() {
        let (parent_job, _rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()));
        let (child_job, _rights) =
            unwrap_ok!(JobDispatcher::create(0, parent_job.dispatcher().clone()));

        let policy = [zx_policy_basic_v2_t {
            condition: ZX_POL_NEW_EVENT,
            action: ZX_POL_ACTION_DENY,
            flags: ZX_POL_OVERRIDE_DENY,
        }];
        expect_ok!(child_job.dispatcher().set_basic_policy_v2(ZX_JOB_POL_RELATIVE, &policy));

        /// Queries the `ZX_POL_NEW_EVENT` policy of the job with `target_koid` while the walk
        /// holds its ancestors' locks.
        struct PolicyJobEnumerator {
            /// The job whose policy is queried.
            target_koid: zx_koid_t,
            /// Whether the target job was visited.
            visited: bool,
            /// The `ZX_POL_NEW_EVENT` action observed on the target job.
            action: u32,
        }

        impl JobEnumerator for PolicyJobEnumerator {
            fn on_job(&mut self, job: &JobDispatcher) -> bool {
                if job.get_koid() == self.target_koid {
                    self.visited = true;
                    self.action = job.get_policy().query_basic_policy(ZX_POL_NEW_EVENT);
                }
                true
            }
        }

        let mut enumerator = PolicyJobEnumerator {
            target_koid: child_job.dispatcher().get_koid(),
            visited: false,
            action: ZX_POL_ACTION_ALLOW,
        };

        expect_true!(parent_job.dispatcher().enumerate_children_recursive(&mut enumerator));
        expect_true!(enumerator.visited);
        expect_eq!(enumerator.action, ZX_POL_ACTION_DENY);

        parent_job.dispatcher().kill(0);
    }

    /// The job tree depth is bounded by the root job's max height.
    #[test]
    fn test_create_depth_limit() {
        // Keep every level in `chain` to verify `max_height` at each depth down to the leaf.
        let mut chain = [const { None }; ROOT_JOB_MAX_HEIGHT as usize + 1];
        let root = JobDispatcher::create_root_job();
        expect_eq!(root.max_height(), ROOT_JOB_MAX_HEIGHT);
        chain[0] = Some(root);
        for level in 1..chain.len() {
            let job = make_child(chain[level - 1].as_ref().unwrap());
            expect_eq!(job.max_height(), ROOT_JOB_MAX_HEIGHT - level as u32);
            chain[level] = Some(job);
        }
        // The leaf-most job cannot have children.
        let leaf = chain[ROOT_JOB_MAX_HEIGHT as usize].as_ref().unwrap();
        expect_eq!(leaf.max_height(), 0);
        expect_err!(JobDispatcher::create(0, leaf.clone()), Status::OUT_OF_RANGE);
        expect_eq!(leaf.get_related_koid(), leaf.parent().unwrap().get_koid());

        for job in chain.iter_mut().rev() {
            *job = None;
        }
    }

    /// kill() and critical_process_kill() report through get_info() and reject new children.
    #[test]
    fn test_kill_reports_and_rejects_children() {
        let root = make_job();
        let child = make_child(&root);
        expect_eq!(root.get_info().exited, 0);

        expect_true!(root.kill(42));
        let info = root.get_info();
        expect_eq!(info.exited, 1);
        expect_eq!(info.return_code, 42);
        expect_eq!(child.get_info().exited, 1);
        expect_eq!(child.get_info().return_code, 42);
        // A second kill reports failure and keeps the original return code.
        expect_false!(root.kill(7));
        expect_eq!(root.get_info().return_code, 42);

        // A dead job accepts neither child jobs nor child processes.
        expect_err!(JobDispatcher::create(0, root.clone()), Status::BAD_STATE);
        expect_err!(ProcessDispatcher::create(root.clone(), b"late", 0), Status::BAD_STATE);

        // Killing a parent job while a direct child process and a nested child job's started
        // process are still alive stages both processes through `procs_to_kill`
        // (`ProcessDispatcherJobListTag`) and cascades `finish_dead_transition_unlocked()` from
        // `tree_child` up to `tree_parent`.
        let tree_parent = make_job();
        let tree_child = make_child(&tree_parent);
        let (direct_proc, _rights, _vmar, _vmar_rights) = unwrap_ok!(
            ProcessDispatcher::create(tree_parent.clone(), b"kill-direct", 0),
            "created"
        );
        let (child_proc, _rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(tree_child.clone(), b"kill-nested", 0), "created");
        let _child_thread = start_suspended_thread(child_proc.dispatcher(), b"kill-nested-t");

        expect_true!(tree_parent.kill(99));
        wait_for_signals(&tree_parent, ZX_JOB_TERMINATED);
        expect_eq!(tree_child.poll_signals() & ZX_JOB_TERMINATED, ZX_JOB_TERMINATED);
        expect_eq!(
            direct_proc.dispatcher().poll_signals() & ZX_TASK_TERMINATED,
            ZX_TASK_TERMINATED
        );
        expect_eq!(child_proc.dispatcher().poll_signals() & ZX_TASK_TERMINATED, ZX_TASK_TERMINATED);
        expect_true!(direct_proc.dispatcher().process_state() == ProcessState::Dead);
        expect_eq!(direct_proc.dispatcher().get_info().return_code, 99);
        expect_true!(child_proc.dispatcher().process_state() == ProcessState::Dead);
        expect_eq!(child_proc.dispatcher().get_info().return_code, 99);
        expect_eq!(tree_child.get_info().exited, 1);
        expect_eq!(tree_child.get_info().return_code, 99);
        expect_eq!(tree_parent.get_info().exited, 1);
        expect_eq!(tree_parent.get_info().return_code, 99);

        // A critical process configured with `retcode_nonzero = true` leaves its job alive on a
        // zero exit code, and kills a non-root job with ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL on a
        // non-zero exit code.
        let crit_job = make_job();
        let (ok_proc, _rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(crit_job.clone(), b"crit-ok", 0), "created");
        expect_ok!(ok_proc.dispatcher().set_critical_to_job(crit_job.clone(), true));
        ok_proc.dispatcher().kill(0);
        expect_eq!(crit_job.get_info().exited, 0);

        let (fail_proc, _rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(crit_job.clone(), b"crit-fail", 0), "created");
        expect_ok!(fail_proc.dispatcher().set_critical_to_job(crit_job.clone(), true));
        fail_proc.dispatcher().kill(1);
        let crit_info = crit_job.get_info();
        expect_eq!(crit_info.exited, 1);
        expect_eq!(crit_info.return_code, ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL);
    }
}

/// Tests for job OOM kill behavior.
#[cfg(ktest)]
#[unittest::suite(name = "job")]
mod job_tests {
    use super::{JobDispatcher, JobEnumerator};
    use crate::object::get_root_job_dispatcher;
    use fbl::StringBuffer;
    use unittest::{assert_eq, expect_false, expect_ok, expect_true, unwrap_ok};
    use zx_types::ZX_MAX_NAME_LEN;

    /// Appends one line per job in the tree under `root` to `buf`, indented by depth and suffixed
    /// with ` KILL` when the job has `kill_on_oom` set.
    fn tree_to_string(root: &JobDispatcher, indent: usize, buf: &mut StringBuffer<512>) {
        for _ in 0..indent {
            buf.append_char(b' ');
        }

        let mut name = [0u8; ZX_MAX_NAME_LEN];
        root.get_name(&mut name).expect("get_name failed");
        let name_len = name.iter().position(|&b| b == 0).unwrap_or(ZX_MAX_NAME_LEN);
        buf.append(&name[..name_len]);

        if root.get_info().kill_on_oom != 0 {
            buf.append(b" KILL");
        }

        buf.append_char(b'\n');

        /// Recursively formats each direct child job with two additional spaces of indentation.
        struct Walker<'a> {
            /// Current indentation width in spaces.
            indent: usize,
            /// Output buffer receiving the formatted job lines.
            buf: &'a mut StringBuffer<512>,
        }
        impl JobEnumerator for Walker<'_> {
            fn on_job(&mut self, job: &JobDispatcher) -> bool {
                tree_to_string(job, self.indent + 2, self.buf);
                true
            }
        }
        let mut walker = Walker { indent, buf };
        root.enumerate_direct_children(&mut walker);
    }

    /// Fills `per_level_count[d]` with the number of jobs at depth `d` below (and including)
    /// `root`.
    fn count_nodes_per_level(root: &JobDispatcher, per_level_count: &mut [i32]) {
        per_level_count.fill(0);

        /// Counts `node` at `level` and recurses into its direct child jobs.
        fn step(node: &JobDispatcher, level: usize, per_level_count: &mut [i32]) {
            per_level_count[level] += 1;
            /// Recurses into each direct child job at `level + 1`.
            struct Walker<'a> {
                /// Depth of `node`.
                level: usize,
                /// Per-depth job counter slice.
                per_level_count: &'a mut [i32],
            }
            impl JobEnumerator for Walker<'_> {
                fn on_job(&mut self, job: &JobDispatcher) -> bool {
                    step(job, self.level + 1, self.per_level_count);
                    true
                }
            }
            let mut walker = Walker { level, per_level_count };
            node.enumerate_direct_children(&mut walker);
        }

        step(root, 0, per_level_count);
    }

    /// test trivial oom kill
    #[test]
    fn oom_job_kill_trivial() {
        let (root, _rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()));
        expect_ok!(root.dispatcher().set_name(b"root"));
        root.dispatcher().set_kill_on_oom(true);

        let mut buf = StringBuffer::<512>::new();
        tree_to_string(root.dispatcher(), 0, &mut buf);
        expect_true!(&buf[..] == b"root KILL\n", "incorrect start state");

        expect_true!(root.dispatcher().kill_job_with_kill_on_oom(), "killed");
    }

    /// test ordering of oom kill
    #[test]
    fn oom_job_kill_ordering() {
        // Given this tree (KILL indicating jobs that have ZX_PROP_JOB_KILL_ON_OOM):
        //
        //   root
        //     child1
        //       gchild1
        //       gchild2 KILL
        //       gchild3
        //     child2 KILL
        //       gchild4 KILL
        //       gchild5 KILL
        //
        let (root, _rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()));
        expect_ok!(root.dispatcher().set_name(b"root"));

        let (child1, _rights) = unwrap_ok!(JobDispatcher::create(0, root.dispatcher().clone()));
        expect_ok!(child1.dispatcher().set_name(b"child1"));

        let (child2, _rights) = unwrap_ok!(JobDispatcher::create(0, root.dispatcher().clone()));
        expect_ok!(child2.dispatcher().set_name(b"child2"));
        child2.dispatcher().set_kill_on_oom(true);

        let (gchild1, _rights) = unwrap_ok!(JobDispatcher::create(0, child1.dispatcher().clone()));
        expect_ok!(gchild1.dispatcher().set_name(b"gchild1"));

        let (gchild2, _rights) = unwrap_ok!(JobDispatcher::create(0, child1.dispatcher().clone()));
        gchild2.dispatcher().set_kill_on_oom(true);
        expect_ok!(gchild2.dispatcher().set_name(b"gchild2"));

        let (gchild3, _rights) = unwrap_ok!(JobDispatcher::create(0, child1.dispatcher().clone()));
        expect_ok!(gchild3.dispatcher().set_name(b"gchild3"));

        let (gchild4, _rights) = unwrap_ok!(JobDispatcher::create(0, child2.dispatcher().clone()));
        gchild4.dispatcher().set_kill_on_oom(true);
        expect_ok!(gchild4.dispatcher().set_name(b"gchild4"));

        let (gchild5, _rights) = unwrap_ok!(JobDispatcher::create(0, child2.dispatcher().clone()));
        gchild5.dispatcher().set_kill_on_oom(true);
        expect_ok!(gchild5.dispatcher().set_name(b"gchild5"));

        let mut buf = StringBuffer::<512>::new();
        let mut per_level_count = [0i32; 3];

        buf.clear();
        tree_to_string(root.dispatcher(), 0, &mut buf);
        const EXPECTED_START: &[u8] = b"root\n  child1\n    gchild1\n    gchild2 KILL\n    \
            gchild3\n  child2 KILL\n    gchild4 KILL\n    gchild5 KILL\n";
        expect_true!(&buf[..] == EXPECTED_START, "incorrect start state");

        // The next 3 kills should kill 1 of (gchild2, gchild4, gchild5) each.
        // The order is an implementation detail.
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 2);
        assert_eq!(per_level_count[2], 5);

        expect_true!(root.dispatcher().kill_job_with_kill_on_oom(), "killed");
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 2);
        assert_eq!(per_level_count[2], 4);

        expect_true!(root.dispatcher().kill_job_with_kill_on_oom(), "killed");
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 2);
        assert_eq!(per_level_count[2], 3);

        expect_true!(root.dispatcher().kill_job_with_kill_on_oom(), "killed");
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 2);
        assert_eq!(per_level_count[2], 2);

        // No more killable oom jobs at level three, so child2 should be killed next at level 1.
        expect_true!(root.dispatcher().kill_job_with_kill_on_oom(), "killed");
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 1);
        assert_eq!(per_level_count[2], 2);

        // No more oom killable jobs in this hierarchy, so no jobs should be killed.
        expect_false!(root.dispatcher().kill_job_with_kill_on_oom(), "no kill");
        count_nodes_per_level(root.dispatcher(), &mut per_level_count);
        assert_eq!(per_level_count[0], 1);
        assert_eq!(per_level_count[1], 1);
        assert_eq!(per_level_count[2], 2);

        // Check end state.
        buf.clear();
        tree_to_string(root.dispatcher(), 0, &mut buf);
        expect_true!(
            &buf[..] == b"root\n  child1\n    gchild1\n    gchild3\n",
            "subsequent kills should have no effect"
        );

        // Clean up.
        root.dispatcher().kill(0);
    }
}
