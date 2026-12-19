// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Deferred Procedure Calls - queue callback to invoke on the current cpu in thread context.
//! Dpcs are executed with interrupts enabled, and do not ever migrate cpus while executing.
//! A Dpc may not execute on the original current cpu if it is hotunplugged/offlined.
//! Dpcs may block, though this may starve other queued work.

use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope};
use crate::kernel::event::Event;
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler_state::SchedulerStateBaseProfile;
use crate::kernel::thread::{
    AutoPreemptDisabler, DEFAULT_PRIORITY, HIGH_PRIORITY, ThreadLockGuard, ThreadPtr,
    create_with_priority, thread_lock_guard,
};
use crate::kernel::types::{INVALID_CPU, cpu_num_t, cpu_num_to_mask};
use crate::platform_rs::timer::{DurationMono, InstantMono};
use core::ffi::c_void;
use core::fmt::Write as _;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::ptr::NonNull;
use fbl::{DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, StringBuffer};
use ksync::{KMutex, LockToken, PhantomMutex};
use pin_init::{PinInit, pin_data, pin_init};
use zx_status::Status;
use zx_types::ZX_MAX_NAME_LEN;

const DPC_THREAD_PRIORITY: i32 = HIGH_PRIORITY;

/// The Dpc thread for timers may use up to 150us out of every 300us (i.e. 50% of the CPU) in
/// the worst case. DPCs usually take only a small fraction of this and have a much lower
/// frequency than 3.333KHz.
///
/// TODO(https://fxbug.dev/42114336): Make this runtime tunable. It may be necessary to change
/// the Dpc deadline params later in boot, after configuration is loaded somehow.
const PROFILE_LOW_LATENCY_CAPACITY: DurationMono = DurationMono::from_micros(150);
/// Deadline period for the low-latency DPC worker thread.
const PROFILE_LOW_LATENCY_DEADLINE: DurationMono = DurationMono::from_micros(300);

/// Name prefix, followed by the cpu number, of the worker thread of a `QueueType::General` queue.
const GENERAL_THREAD_NAME_PREFIX: &str = "dpcg-";
/// Name prefix, followed by the cpu number, of the worker thread of a `QueueType::LowLatency`
/// queue.
const LOW_LATENCY_THREAD_NAME_PREFIX: &str = "dpcll-";

// A single spinlock protects the data members of all DpcRunners.
//
// Take care to drop this lock before calling any code that might acquire a chainlock.
crate::ksync_kernel::declare_singleton_spinlock!(DpcLock);

/// Callback function signature for a [`Dpc`].
pub type DpcFunc = fn(&Dpc);

/// Deferred Procedure Call item that can be queued on a [`DpcRunner`].
///
/// `Dpc`s are executed with interrupts enabled, and do not ever migrate CPUs while executing.
/// A `Dpc` may not execute on the original current CPU if it is hotunplugged/offlined.
/// `Dpc`s may block, though this may starve other queued work.
#[derive(Debug, DoublyLinkedListContainable)]
pub struct Dpc {
    #[dll_node]
    node: DoublyLinkedListNode<Dpc>,
    func: DpcFunc,
    arg: Option<NonNull<c_void>>,
}

impl Dpc {
    /// Creates a new `Dpc` with the given callback function `func` and optional argument `arg`.
    pub const fn new<T>(func: DpcFunc, arg: Option<NonNull<T>>) -> Self {
        Self {
            node: DoublyLinkedListNode::new(),
            func,
            arg: match arg {
                Some(ptr) => Some(ptr.cast()),
                None => None,
            },
        }
    }

    /// Returns the argument pointer cast to `Option<NonNull<T>>`.
    pub fn arg<T>(&self) -> Option<NonNull<T>> {
        self.arg.map(NonNull::cast)
    }

    /// Called by `DpcRunner`.
    fn invoke(&self) {
        (self.func)(self);
    }
}

/// `Dpc`s are placed into different queues depending on their ServiceLevel. One queue for those
/// that need to execute with [`QueueType::LowLatency`] (e.g. signaling a `TimerDispatcher` from
/// interrupt context). The other queue ([`QueueType::General`]) is for the rest.
///
/// [`QueueType::LowLatency`] `Dpc`s are executed by a thread with a high-bandwidth scheduler
/// profile so take care to avoid creating undesirable PI interactions. In other words, don't use
/// [`QueueType::LowLatency`] unless you really need to, and be sure that the `Dpc` won't hold
/// likely-to-be-contested locks for a significant amount of time. See also
/// https://fxbug.dev/395669867.
///
/// [`QueueType::General`] `Dpc`s are serviced by a thread with a default scheduler profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueType {
    /// General DPC queue serviced by a thread with a default scheduler profile.
    General,
    /// Low-latency DPC queue serviced by a thread with a deadline scheduler profile.
    LowLatency,
}

/// Lifecycle state of a [`DpcQueue`]'s worker thread, guarded by `DpcLock`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueState {
    /// Normal operation: the worker drains `list` until asked to stop.
    Running,
    /// `shutdown` asked the worker to exit, and `do_work` has not committed to returning yet.
    /// `restore` can cancel this back to `Running` in place without joining.
    StopRequested,
    /// `do_work` observed `StopRequested` under `DpcLock` and is exiting (or has exited).
    /// `shutdown` must finish joining the worker before `rearm` + `init` or `take_from_locked`.
    Exiting,
}

/// `DpcQueue` encapsulates a list of `Dpc` tasks and a thread that pops tasks off the list and
/// executes them in order.
///
/// A `DpcQueue` must be initialized (`init`) prior to use. A `DpcQueue` that's been initialized
/// must be `shutdown`, and then either emptied with `take_from_locked` or re-armed with `rearm`,
/// before it may be reinitialized. `restore` cancels a pending stop request in place if the worker
/// has not committed to exiting yet, or waits for an exiting worker and re-arms and reinitializes
/// the queue.
#[ksync::guarded]
#[pin_data]
#[repr(C)]
struct DpcQueue {
    #[mutex(DpcLock)]
    lock: KMutex<PhantomMutex>,

    /// Lifecycle state of the worker thread, guarded by the static global `DpcLock`.
    #[guarded_by(lock)]
    state: QueueState,

    /// True while a caller is blocked in `ThreadPtr::join` outside `DpcLock`. Catches unserialized
    /// concurrent `shutdown`/`restore`/`take_from_locked`/`rearm`/`init` calls.
    #[guarded_by(lock)]
    joining: bool,

    #[pin]
    #[guarded_by(lock)]
    list: DoublyLinkedList<NonNull<Dpc>>,

    /// The thread that executes DPCs queued in `list`.
    #[guarded_by(lock)]
    thread: Option<ThreadPtr>,

    #[pin]
    event: Event,
}

zr::static_assert!(size_of::<DpcQueue>() == 96);
zr::static_assert!(align_of::<DpcQueue>() == 8);
zr::static_assert!(offset_of!(DpcQueue, state) == 0);
zr::static_assert!(offset_of!(DpcQueue, joining) == 1);
zr::static_assert!(offset_of!(DpcQueue, list) == 8);
zr::static_assert!(offset_of!(DpcQueue, thread) == 16);
zr::static_assert!(offset_of!(DpcQueue, event) == 24);

impl DpcQueue {
    fn new() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            lock: KMutex::new(PhantomMutex),
            state: QueueState::Running.into(),
            joining: false.into(),
            list <- ksync::kcell_init(DoublyLinkedList::new()),
            thread: None.into(),
            event <- Event::init_unsignaled(),
        })
    }

    fn as_ffi_arg(&'static self) -> *mut c_void {
        core::ptr::from_ref(self).cast_mut().cast()
    }

    /// Converts an FFI argument back into a `'static` reference to `DpcQueue`.
    ///
    /// # Safety
    ///
    /// `arg` must have been produced by `DpcQueue::as_ffi_arg`.
    unsafe fn from_ffi_arg(arg: *mut c_void) -> &'static Self {
        let ptr: *const Self = arg.cast();
        // SAFETY: The caller guarantees `arg` was produced by `DpcQueue::as_ffi_arg` from a
        // `'static` `DpcQueue` reference.
        unsafe { &*ptr }
    }

    /// Initializes `cpu`'s queue.
    ///
    /// Creates a thread with `name_prefix` and scheduler `profile` that will service this
    /// `DpcQueue`.
    fn init(&'static self, cpu: cpu_num_t, name_prefix: &str, profile: &SchedulerStateBaseProfile) {
        let mut name = StringBuffer::<{ ZX_MAX_NAME_LEN }>::new();
        let _ = write!(name, "{name_prefix}{cpu}");
        let name_cstr = name.as_cstr().unwrap();

        extern "C" fn entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` was passed via `self.as_ffi_arg()` from a `'static` `DpcQueue`.
            let queue = unsafe { DpcQueue::from_ffi_arg(arg) };
            // SAFETY: `entry` is the start routine of the DPC worker thread created below, so it
            // runs on that initialized `Thread` in blockable thread context
            // (`!blocking_disallowed()`) with interrupts enabled and no locks or
            // `ChainLockTransaction` held.
            unsafe { queue.do_work() }
        }

        // SAFETY: `name_cstr.as_ptr()` is a valid null-terminated C string, `entry` is a valid
        // thread start routine, and `self.as_ffi_arg()` points to this `'static` `DpcQueue`.
        let thread = unsafe {
            create_with_priority(name_cstr.as_ptr(), entry, self.as_ffi_arg(), DPC_THREAD_PRIORITY)
        }
        .expect("Failed to create DPC thread");

        // SAFETY: `thread` was just created and has not been resumed or joined yet, and `init` is
        // called from normal thread context with no spinlocks or `ChainLockTransaction` held.
        unsafe {
            thread.set_base_profile(profile);
            let _ = thread.set_cpu_affinity(cpu_num_to_mask(cpu));
        }

        {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();
            assert!(!*fields.joining, "DpcQueue::init while shutdown is joining");
            // A queue that already has a thread has been started twice.
            debug_assert!(fields.thread.is_none());
            // A queue that is still stopping was not re-armed (see `rearm`) or emptied (see
            // `take_from_locked`), so its new worker thread would exit at once.
            debug_assert_eq!(*fields.state, QueueState::Running);
            *fields.thread = Some(thread);
        }

        // SAFETY: `thread` is a valid newly created thread that has not been resumed or joined.
        unsafe {
            thread.resume();
        }
    }

    /// Begins the shutdown process for this `DpcQueue`. After a successful `shutdown`, either move
    /// this `DpcQueue`'s remaining contents elsewhere by calling `take_from_locked` on another
    /// `DpcQueue`, or keep them here and restore it with `restore`.
    ///
    /// Signals the worker thread to terminate and waits until it has terminated or `deadline` is
    /// reached. A `shutdown` that reaches `deadline` keeps the worker thread, which is still
    /// running, on this `DpcQueue`, so that a later `shutdown` waits for that same thread or
    /// `restore` cancels the stop request if the worker has not started exiting yet. A queue that
    /// has already finished shutting down returns `Ok(())` so retrying `DpcRunner::shutdown` after
    /// another queue timed out skips it.
    fn shutdown(&self, deadline: InstantMono) -> Result<(), Status> {
        let t;
        let event;
        {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();
            assert!(!*fields.joining, "concurrent DpcQueue::shutdown");

            // A prior `DpcRunner::shutdown` may have finished shutting down this queue before
            // another queue timed out. Retrying `shutdown` is a no-op once this queue has already
            // exited with no worker thread left to join.
            if *fields.state == QueueState::Exiting && fields.thread.is_none() {
                return Ok(());
            }

            // Ask the thread to terminate unless it is already `StopRequested` or `Exiting` from a
            // previous `shutdown` that reached its deadline.
            if *fields.state == QueueState::Running {
                *fields.state = QueueState::StopRequested;
            }

            // Remember this Event so we can signal it outside the spinlock.
            event = &self.event;

            // Remember the thread so we can join outside the spinlock. A queue without a thread
            // here was never initialized or was already migrated off.
            t = fields.thread.take().expect("DpcQueue::shutdown without a worker thread");
            *fields.joining = true;
        }

        // Wake the thread and wait for it to terminate.
        let _preempt_disabled = AutoPreemptDisabler::new();
        event.signal();
        // SAFETY: `t` was created in `init`, is never detached or forgotten, and was taken
        // exclusively from `self.thread` under `DpcLock` with `self.joining` set (and only
        // returned to `self.thread` on a failed `join`, when `join_wait_for_death` left `t` live
        // so retrying `join` is valid). Callers of `DpcRunner::{shutdown, restore_threads}` are
        // externally serialized and are not this queue's own DPC worker thread, hold no `&Thread`
        // reference to `t`, do not use `t` after `Ok`, and run in normal blockable thread context
        // with `DpcLock` released and without holding `t`'s lock, `Thread::get_list_lock()`, or an
        // active `ChainLockTransaction`.
        let joined = unsafe { t.join(deadline) };
        {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();
            assert!(*fields.joining);
            *fields.joining = false;
            if joined.is_err() {
                // The join did not finish by `deadline`, so `t` is still valid. Put it back so a
                // later `shutdown` waits for it or `restore` can cancel `StopRequested` in place.
                debug_assert!(fields.thread.is_none());
                *fields.thread = Some(t);
            } else {
                debug_assert_eq!(*fields.state, QueueState::Exiting);
                debug_assert!(fields.thread.is_none());
            }
        }
        joined.map(|_| ())
    }

    /// Moves any queued `Dpc`s from `source` to `self`. May only be called after a successful
    /// `shutdown` of `source`.
    ///
    /// Returns true if any `Dpc`s were moved.
    fn take_from_locked(&self, source: &Self, token: &mut LockToken<'_, DpcLock>) -> bool {
        pin_init::stack_pin_init!(let source_list = DoublyLinkedList::new());
        let moved;
        {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
            let mut source_guard = unsafe { source.guard_lock_mut(token) };
            let mut source_fields = source_guard.fields_mut();

            // The thread must have already been stopped by a call to `shutdown`.
            assert!(!*source_fields.joining, "DpcQueue::take_from_locked while joining");
            debug_assert_eq!(*source_fields.state, QueueState::Exiting);
            debug_assert!(source_fields.thread.is_none());

            moved = !source_fields.list.is_empty();
            source_list.as_mut().splice(source_fields.list.as_mut());

            // Reset `source`'s state so we can restart DPC processing if its CPU comes back online.
            let _ = source.event.unsignal();
            debug_assert!(source_fields.list.is_empty());
            *source_fields.state = QueueState::Running;
        }

        // Move the contents of `source.list` to the back of our `list`.
        // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
        let mut self_guard = unsafe { self.guard_lock_mut(token) };
        self_guard.list_mut().splice(source_list);

        moved
    }

    /// Re-arms this `DpcQueue` after a successful `shutdown`, without moving its `Dpc`s elsewhere,
    /// so that `init` can start a new worker thread for it. The `Dpc`s queued before or after the
    /// shutdown stay queued, and the new worker thread executes them.
    fn rearm(&self) {
        // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
        ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
        let fields = guard.as_mut().fields_mut();

        // The thread must have already been stopped by a call to `shutdown`.
        assert!(!*fields.joining, "DpcQueue::rearm while joining");
        debug_assert_eq!(*fields.state, QueueState::Exiting);
        debug_assert!(fields.thread.is_none());
        *fields.state = QueueState::Running;

        // `shutdown` left the event signaled. Keep it signaled if there are `Dpc`s to execute, so
        // that the new worker thread executes them, and unsignal it otherwise. A `Dpc` queued
        // after this signals the event itself.
        if fields.list.is_empty() {
            let _ = self.event.unsignal();
        }
    }

    /// Restores this `DpcQueue` after a `shutdown`, successful or not, without moving its `Dpc`s
    /// elsewhere. The `Dpc`s queued before or after the shutdown stay queued and are executed once
    /// the queue is running again.
    ///
    /// - If the queue is still `Running` (another queue failed before this one was asked to stop),
    ///   does nothing.
    /// - If the queue is in `StopRequested` (the worker has not observed the stop request under
    ///   `DpcLock` yet), cancels the stop request back to `Running` in place without blocking past
    ///   `deadline`, so the existing worker stays alive and drains `list`.
    /// - If the queue is in `Exiting`, finishes joining any remaining worker thread up to
    ///   `deadline`, then re-arms it with `rearm` and starts a new worker thread with `init`. If
    ///   the exiting thread does not finish by `deadline`, returns `Status::TIMED_OUT` and leaves
    ///   this queue in `Exiting` for a later `restore` or `shutdown` to finish joining it.
    fn restore(
        &'static self,
        cpu: cpu_num_t,
        name_prefix: &str,
        profile: &SchedulerStateBaseProfile,
        deadline: InstantMono,
    ) -> Result<(), Status> {
        let thread_to_join = {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();
            assert!(!*fields.joining, "concurrent DpcQueue::restore");

            match *fields.state {
                QueueState::Running => {
                    // This queue was never stopped, so its worker thread is still serving it.
                    debug_assert!(fields.thread.is_some());
                    return Ok(());
                }
                QueueState::StopRequested => {
                    // The worker has not committed to exiting yet. Cancel the stop request in
                    // place so it keeps draining `list` once its current DPC finishes, without
                    // blocking past `deadline`.
                    debug_assert!(fields.thread.is_some());
                    *fields.state = QueueState::Running;
                    return Ok(());
                }
                QueueState::Exiting => fields.thread.is_some(),
            }
        };

        if thread_to_join {
            // The worker already committed to exiting before `shutdown` timed out. Finish joining
            // it before starting a replacement.
            self.shutdown(deadline)?;
        }

        self.rearm();
        self.init(cpu, name_prefix, profile);
        Ok(())
    }

    /// Enqueues `dpc` at the tail of `self.list`.
    ///
    /// # Safety
    ///
    /// `dpc` must not currently be in a container, and must remain valid, pinned in memory, and
    /// not destroyed until dequeued by the worker thread under `DpcLock`.
    unsafe fn enqueue_locked(&self, token: &mut LockToken<'_, DpcLock>, dpc: &Dpc) {
        // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances, and the caller
        // guarantees `dpc` is not in any list and remains valid and unmoved while linked in `list`.
        unsafe {
            let mut token_guard = self.guard_lock_mut(token);
            token_guard.list_mut().push_back_raw(NonNull::from(dpc));
        }
    }

    fn signal(&self) {
        self.event.signal();
    }

    /// Runs queued `Dpc`s until the queue is stopped.
    ///
    /// # Safety
    ///
    /// The caller must be the start routine of this queue's worker thread: the calling CPU's
    /// current `Thread` pointer is initialized, in blockable thread context
    /// (`!blocking_disallowed()`), with interrupts enabled and no spinlocks,
    /// `ChainLockTransaction`, or other locks held.
    unsafe fn do_work(&self) -> i32 {
        loop {
            // Wait for a Dpc to fire.
            let err = self.event.wait_infinite();
            debug_assert!(err.is_ok());

            let dpc_local = {
                // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
                ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });

                if *guard.state() != QueueState::Running {
                    debug_assert_eq!(*guard.state(), QueueState::StopRequested);
                    *guard.as_mut().state_mut() = QueueState::Exiting;
                    return 0;
                }

                // Pop a Dpc off our list, and make a local copy.
                let dpc = guard.as_mut().list_mut().pop_front();

                // If our list is now empty, unsignal the event so we block until it is.
                let Some(dpc) = dpc else {
                    let _ = self.event.unsignal();
                    continue;
                };

                // Copy the Dpc to the stack.
                // SAFETY: `dpc` was queued via `DpcRunner::enqueue`, whose caller guarantees that
                // the `Dpc` remains valid and unmodified until dequeued under `DpcLock`.
                let dpc_ref = unsafe { dpc.as_ref() };
                Dpc { node: DoublyLinkedListNode::new(), func: dpc_ref.func, arg: dpc_ref.arg }
            };

            // Call the Dpc inside a deferred-destruction scope so objects dropped during the DPC
            // (for example, `ThreadDispatcher` / `ProcessDispatcher` freed by `Thread::FreeDpc`)
            // are destroyed iteratively after `invoke` unwinds.
            {
                let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                // SAFETY: `delete_scope` is fresh stack storage that is not active on any thread,
                // and `_deferred_delete` drops normally at block exit (not leaked) before
                // `delete_scope` goes out of scope. This function's preconditions give an
                // initialized `Thread` in blockable thread context (`!blocking_disallowed()`) with
                // interrupts enabled and no spinlocks, `ChainLockTransaction`, or other locks held;
                // `DpcLock` was released above and a `Dpc` callback returns in the context it was
                // called in, so the same holds when the guard drops and drains.
                let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
                dpc_local.invoke();
            }
        }
    }
}

/// A DpcRunner is responsible for running queued Dpcs. Under the hood, a given runner may
/// manage multiple independent queues of Dpcs.
///
/// Each cpu maintains a DpcRunner, in its percpu structure.
#[ksync::guarded]
#[pin_data]
#[repr(C)]
pub struct DpcRunner {
    #[mutex(DpcLock)]
    lock: KMutex<PhantomMutex>,

    /// The cpu that owns this `DpcRunner`.
    #[guarded_by(lock)]
    cpu: cpu_num_t,

    /// Whether the `DpcRunner` has been initialized for the owning cpu.
    #[guarded_by(lock)]
    initialized: bool,

    #[pin]
    queue_general: DpcQueue,
    #[pin]
    queue_low_latency: DpcQueue,
}

zr::static_assert!(size_of::<DpcRunner>() == 200);
zr::static_assert!(align_of::<DpcRunner>() == 8);
zr::static_assert!(offset_of!(DpcRunner, cpu) == 0);
zr::static_assert!(offset_of!(DpcRunner, initialized) == 4);
zr::static_assert!(offset_of!(DpcRunner, queue_general) == 8);
zr::static_assert!(offset_of!(DpcRunner, queue_low_latency) == 104);

impl DpcRunner {
    pub fn new() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            lock: KMutex::new(PhantomMutex),
            cpu: INVALID_CPU.into(),
            initialized: false.into(),
            queue_general <- DpcQueue::new(),
            queue_low_latency <- DpcQueue::new(),
        })
    }

    /// Initializes this DpcRunner for the current cpu.
    ///
    /// The calling thread must have hard-affinity to exactly one CPU.
    pub fn init_for_current_cpu(&'static self) {
        if cfg!(debug_assertions) {
            let current_thread = crate::kernel::thread::current_get();
            thread_lock_guard!(
                guard,
                // SAFETY: `current_thread` is the live running `Thread` (stays live past this
                // scope), no chain lock transaction is active on this CPU, and we do not block.
                unsafe {
                    ThreadLockGuard::target(
                        current_thread,
                        crate::clt_tag!("DpcRunner::InitForCurrentCpu"),
                    )
                }
            );
            let mask = guard.scheduler_state().hard_affinity();
            debug_assert!(mask.count_ones() == 1, "mask {mask:#x}");
        }

        let cpu = crate::arch_rs::curr_cpu_num();

        {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcRunner` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();

            // This cpu's DpcRunner was initialized on a previous hotplug event.
            if *fields.initialized {
                return;
            }

            debug_assert_eq!(*fields.cpu, INVALID_CPU);
            *fields.cpu = cpu;
            *fields.initialized = true;
        }

        self.start_queues(cpu);
    }

    /// Starts the worker threads of this DpcRunner's queues, pinned to `cpu`.
    fn start_queues(&'static self, cpu: cpu_num_t) {
        self.queue_general.init(cpu, GENERAL_THREAD_NAME_PREFIX, &Self::general_profile());
        self.queue_low_latency.init(
            cpu,
            LOW_LATENCY_THREAD_NAME_PREFIX,
            &Self::low_latency_profile(),
        );
    }

    /// The scheduler profile of the worker thread of a `QueueType::General` queue.
    fn general_profile() -> SchedulerStateBaseProfile {
        SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, true)
    }

    /// The scheduler profile of the worker thread of a `QueueType::LowLatency` queue.
    fn low_latency_profile() -> SchedulerStateBaseProfile {
        SchedulerStateBaseProfile::deadline(
            PROFILE_LOW_LATENCY_CAPACITY,
            PROFILE_LOW_LATENCY_DEADLINE,
        )
    }

    /// Restores the DPC threads after [`Self::shutdown`], for when the owning CPU stays online
    /// after all (e.g. because taking it offline failed). Call this instead of
    /// [`Self::transition_off_cpu`].
    ///
    /// Any queue whose worker has not observed the stop request yet is returned to `Running` in
    /// place without blocking past `deadline`, so the existing worker stays alive and drains
    /// queued DPCs. Any queue that already finished shutting down is re-armed and given a new
    /// worker thread pinned to the owning CPU.
    ///
    /// If a worker committed to exiting before [`Self::shutdown`] timed out, this waits for that
    /// exiting thread up to `deadline` before starting a replacement, so no two threads ever serve
    /// one queue. If it still has not exited by `deadline`, this restores the other queue, leaves
    /// that queue stopped for a later [`Self::restore_threads`] or [`Self::shutdown`] to finish
    /// joining it, and returns `Status::TIMED_OUT`.
    ///
    /// This must only be called after [`Self::shutdown`], successful or not, and must be
    /// externally serialized with [`Self::shutdown`] and [`Self::transition_off_cpu`] (production
    /// callers hold `mp::HotplugLock`). It may be called on any CPU, but not from this runner's own
    /// DPC worker threads.
    ///
    /// Like [`Self::init_for_current_cpu`] when an unplugged CPU is hotplugged again, this panics
    /// if it cannot create a DPC thread (e.g. when out of memory).
    pub fn restore_threads(&'static self, deadline: InstantMono) -> Result<(), Status> {
        let cpu = {
            // SAFETY: `DpcLock` is the global lock protecting all `DpcRunner` instances.
            ksync::lock!(let mut guard = unsafe { self.lock_lock(DpcLock::get()) });
            let fields = guard.as_mut().fields_mut();
            assert!(*fields.initialized);
            *fields.cpu
        };

        // Restore both queues, even if one of them cannot be restored yet.
        let general = self.queue_general.restore(
            cpu,
            GENERAL_THREAD_NAME_PREFIX,
            &Self::general_profile(),
            deadline,
        );
        let low_latency = self.queue_low_latency.restore(
            cpu,
            LOW_LATENCY_THREAD_NAME_PREFIX,
            &Self::low_latency_profile(),
            deadline,
        );
        general.and(low_latency)
    }

    /// Begins the `DpcRunner` shutdown process.
    ///
    /// Shutting down a `DpcRunner` is a two-phase process. This is the first phase. See
    /// [`Self::transition_off_cpu`] for the second phase.
    ///
    /// This method:
    /// - tells the owning CPU's `DpcRunner` threads to stop servicing their queues then
    /// - waits, up to `deadline`, for each to finish any in-progress DPC and join
    ///
    /// Because this method blocks until the threads have terminated, it is critical that the
    /// caller not hold any locks that might be needed by any previously queued DPCs. Otherwise,
    /// deadlock may occur.
    ///
    /// Callers must externally serialize [`Self::shutdown`], [`Self::restore_threads`], and
    /// [`Self::transition_off_cpu`] (production callers hold `mp::HotplugLock`), and must not call
    /// them from this runner's own DPC worker threads.
    ///
    /// Upon successful completion, this `DpcRunner` may contain unexecuted DPCs and new ones may
    /// be added by [`Self::enqueue`]. However, they will not execute (on any CPU) until
    /// [`Self::transition_off_cpu`] or [`Self::restore_threads`] is called.
    ///
    /// Once [`Self::shutdown`] has completed successfully, finish the shutdown process by calling
    /// [`Self::transition_off_cpu`] on some CPU other than the owning CPU, or, if the owning CPU
    /// stays online, call [`Self::restore_threads`].
    ///
    /// If [`Self::shutdown`] fails, a DPC thread of this `DpcRunner` did not stop before
    /// `deadline` and is still running. Its queue keeps the thread handle, so call
    /// [`Self::shutdown`] again (skipping any queue that already finished shutting down), or call
    /// [`Self::restore_threads`] if the owning CPU stays online. Do not call
    /// [`Self::transition_off_cpu`] until [`Self::shutdown`] has succeeded.
    pub fn shutdown(&self, deadline: InstantMono) -> Result<(), Status> {
        self.queue_general.shutdown(deadline)?;
        self.queue_low_latency.shutdown(deadline)
    }

    /// Moves queued `Dpc`s from `source` to this `DpcRunner`.
    ///
    /// This is the second phase of DPC shutdown. See [`Self::shutdown`].
    ///
    /// This must only be called after [`Self::shutdown`] has completed successfully, and must be
    /// externally serialized with [`Self::shutdown`] and [`Self::restore_threads`] (production
    /// callers hold `mp::HotplugLock`).
    ///
    /// This must only be called on the current CPU.
    pub fn transition_off_cpu(&self, source: &DpcRunner) {
        let took_from_general;
        let took_from_low_latency;

        {
            ksync::lock!(let mut guard = DpcLock::get().lock());
            let token = guard.token_mut();

            // |source|'s cpu is shutting down. Assert that we are migrating to the current cpu.
            {
                // SAFETY: `DpcLock` is the global lock protecting all `DpcRunner` instances.
                let self_guard = unsafe { self.guard_lock(&*token) };
                // SAFETY: `DpcLock` is the global lock protecting all `DpcRunner` instances.
                let source_guard = unsafe { source.guard_lock(&*token) };
                debug_assert_eq!(*self_guard.cpu(), crate::arch_rs::curr_cpu_num());
                debug_assert_ne!(*self_guard.cpu(), *source_guard.cpu());
            }

            took_from_general = self.queue_general.take_from_locked(&source.queue_general, token);
            took_from_low_latency =
                self.queue_low_latency.take_from_locked(&source.queue_low_latency, token);

            // SAFETY: `DpcLock` is the global lock protecting all `DpcRunner` instances.
            let mut source_guard = unsafe { source.guard_lock_mut(token) };
            let source_fields = source_guard.fields_mut();
            *source_fields.initialized = false;
            *source_fields.cpu = INVALID_CPU;
        }

        if took_from_general {
            self.queue_general.signal();
        }
        if took_from_low_latency {
            self.queue_low_latency.signal();
        }
    }

    /// Enqueue |dpc| in the specified queue |queue_type| and signal its worker thread to execute
    /// it.
    ///
    /// |enqueue| will not block, but it may wait briefly for a spinlock.
    ///
    /// |enqueue| may return before or after the Dpc has executed. It is the caller's
    /// responsibility to ensure that a queued Dpc object is not destroyed prior to its execution.
    ///
    /// Note: it is important that the thread calling enqueue() not be holding its own lock if
    /// there is _any_ possibility that the DPC thread could be involved in a PI interaction with
    /// the thread who is performing the enqueue operation.
    ///
    /// Returns Status::ALREADY_EXISTS if |dpc| is already queued.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `dpc` remains valid, pinned in memory (not moved), and is not
    /// destroyed prior to its execution, and that its callback function and argument are safe to
    /// invoke on the DPC worker thread.
    pub unsafe fn enqueue(dpc: &Dpc, queue_type: QueueType) -> Result<(), Status> {
        let queue;
        {
            ksync::lock!(let mut guard = DpcLock::get().lock());

            if dpc.node.in_container() {
                return Err(Status::ALREADY_EXISTS);
            }

            // Select the queue.
            let runner = &PerCpu::get_current().dpc_runner;
            queue = match queue_type {
                QueueType::General => &runner.queue_general,
                QueueType::LowLatency => &runner.queue_low_latency,
            };

            // Put this Dpc at the tail of the list. Signal the worker outside the lock.
            // SAFETY: We checked `!dpc.in_container()` under `DpcLock`, and the caller guarantees
            // `dpc` remains valid and unmoved until dequeued.
            unsafe {
                queue.enqueue_locked(guard.token_mut(), dpc);
            }
        }

        // Signal outside of the lock to avoid lock order inversion with the thread
        // lock.
        queue.signal();
        Ok(())
    }
}

fn dpc_init(_level: init::LkInitLevel) {
    // Initialize the DpcRunner for the main cpu.
    PerCpu::get_current().dpc_runner.init_for_current_cpu();
}

init::lk_init_hook!(dpc, dpc_init, init::LK_INIT_LEVEL_THREADING);

#[cfg(ktest)]
/// Tests of DPCs.
#[unittest::suite(name = "dpc_tests_rust")]
mod dpc_tests {
    use super::{
        AutoPreemptDisabler, Dpc, DpcLock, DpcRunner, DurationMono, Event, NonNull, PerCpu,
        PinInit, QueueState, QueueType, Status, ThreadPtr, cpu_num_to_mask, pin_data, pin_init,
    };
    use crate::arch_rs::curr_cpu_num;
    use crate::kernel::deadline::{Deadline, TimerSlack};
    use crate::kernel::mp;
    use crate::kernel::thread::sleep_relative;
    use crate::kernel::types::{BOOT_CPU_ID, highest_cpu_set};
    use crate::platform_rs::timer::current_mono_time;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use kalloc::prelude::*;
    use pin_init::stack_pin_init;
    use unittest::{assert_eq, assert_err, assert_ok, assert_true, unwrap_ok};

    /// basic test of Dpc::Queue
    #[test]
    fn test_dpc_queue() {
        #[pin_data]
        #[repr(C)]
        struct Context {
            dpc: Dpc,
            #[pin]
            event: Event,
            expected_cpu: AtomicU32,
            dpc_started: AtomicBool,
        }

        impl Context {
            fn init() -> impl PinInit<Self, core::convert::Infallible> {
                pin_init!(&this in Self {
                    dpc: Dpc::new(Self::signal_event, Some(this)),
                    event <- Event::init_unsignaled(),
                    expected_cpu: AtomicU32::new(0),
                    dpc_started: AtomicBool::new(false),
                })
            }

            fn signal_event(dpc: &Dpc) {
                // SAFETY: `dpc` was initialized with `Some(this)` pointing to its enclosing
                // `Context`, which remains alive until `event.wait_infinite()` returns.
                let context = unsafe { dpc.arg::<Context>().unwrap().as_ref() };
                context.dpc_started.store(true, Ordering::SeqCst);

                // DPCs allow interrupts and blocking.
                debug_assert!(!crate::arch_rs::ints_disabled());
                debug_assert!(!crate::arch_rs::blocking_disallowed());
                debug_assert_eq!(
                    context.expected_cpu.load(Ordering::SeqCst),
                    crate::arch_rs::curr_cpu_num()
                );

                context.event.signal();
            }
        }

        const NUM_DPCS: usize = 72;

        let context =
            unwrap_ok!(kalloc::Box::<[Context]>::try_pin_init_slice(NUM_DPCS, Context::init));

        // Init all the DPCs and supporting context.
        for item in context.iter() {
            item.dpc_started.store(false, Ordering::SeqCst);
        }

        // Fire off DPCs.
        for (i, item) in context.iter().enumerate() {
            let _preempt_disable = AutoPreemptDisabler::new();
            let int_state = crate::arch_rs::arch_interrupt_save();
            item.expected_cpu.store(crate::arch_rs::curr_cpu_num(), Ordering::SeqCst);
            // Use a mix of both general and low-latency.
            let queue_type = if (i % 2) != 0 { QueueType::General } else { QueueType::LowLatency };
            // SAFETY: `item.dpc` is pinned in the heap-allocated `context` array, which we wait on
            // via `item.event.wait_infinite()` below before dropping `context`.
            let _ = unsafe { DpcRunner::enqueue(&item.dpc, queue_type) };
            crate::arch_rs::arch_interrupt_restore(int_state);
        }
        for item in context.iter() {
            let _ = item.event.wait_infinite();
        }
    }

    /// repeatedly queue the same dpc
    // Test that it's safe to repeatedly queue up the same DPC over and over.
    #[test]
    fn test_dpc_requeue() {
        // Disable preemption to prevent the DPC worker, which is a deadline thread,
        // from immediately preempting the test thread. This also ensures that the
        // test thread remains on the same CPU as the DPC is enqueued on, otherwise
        // work stealing can move the test thread to another CPU while the DPC worker
        // executes, resulting in a race between the Dpc destructor in the test thread
        // and the DPC worker.
        let _preempt_disable = AutoPreemptDisabler::new();

        fn increment(d: &Dpc) {
            // SAFETY: `d` was initialized with a valid pointer to `actual_count` on the stack,
            // which outlives the flush DPC below.
            unsafe { d.arg::<AtomicU64>().unwrap().as_ref() }.fetch_add(1, Ordering::SeqCst);
        }

        let actual_count = AtomicU64::new(0);
        let dpc_increment = Dpc::new(increment, Some(NonNull::from(&actual_count)));

        const NUM_ITERATIONS: u64 = 10000;
        let mut expected_count = 0u64;
        for _ in 0..NUM_ITERATIONS {
            // If we queue faster than the DPC worker thread can dequeue, the call may fail with
            // `Status::ALREADY_EXISTS`. That's OK, we just won't increment `expected_count` in
            // that case.
            // SAFETY: `dpc_increment` remains alive and unmoved until after `dpc_flush` completes
            // on the same queue and CPU (with preemption disabled).
            let status = unsafe { DpcRunner::enqueue(&dpc_increment, QueueType::General) };
            if status.is_ok() {
                expected_count += 1;
            } else {
                assert_err!(status, Status::ALREADY_EXISTS);
            }
        }

        // There might still be one DPC queued up for execution. Wait for it to "flush" the queue.
        fn flush(d: &Dpc) {
            // SAFETY: `d` was initialized with a valid pointer to `event_flush` on the stack,
            // which outlives `event_flush.wait(...)`.
            unsafe { d.arg::<Event>().unwrap().as_ref() }.signal();
        }

        stack_pin_init!(let event_flush = Event::init_unsignaled());
        let dpc_flush = Dpc::new(flush, Some(NonNull::from(&*event_flush)));
        // SAFETY: `dpc_flush` remains alive and unmoved until `event_flush.wait(...)` returns.
        let _ = unsafe { DpcRunner::enqueue(&dpc_flush, QueueType::General) };
        let _ = event_flush.wait(&Deadline::infinite());

        assert_eq!(actual_count.load(Ordering::SeqCst), expected_count);
    }

    /// A worker thread that a shutdown does not stop in time stays with its queue
    #[test]
    fn test_dpc_shutdown_timeout_keeps_thread() {
        // So that a later `shutdown` or `restore_threads` waits for that same thread rather than
        // panicking on a missing one or starting a second thread to serve the queue. See
        // https://fxbug.dev/593579306.

        /// A `Dpc` that holds up its worker thread until the test releases it.
        #[pin_data]
        struct SlowDpc {
            dpc: Dpc,
            /// Signaled by `hold_worker` once it is holding up the worker thread.
            #[pin]
            running: Event,
            /// Signaled by the test to let `hold_worker` return.
            #[pin]
            release: Event,
            /// Signaled by `hold_worker` as it returns, so that the test can wait for it before
            /// it drops this `SlowDpc`.
            #[pin]
            finished: Event,
        }

        impl SlowDpc {
            fn init() -> impl PinInit<Self, core::convert::Infallible> {
                pin_init!(&this in Self {
                    dpc: Dpc::new(Self::hold_worker, Some(this)),
                    running <- Event::init_unsignaled(),
                    release <- Event::init_unsignaled(),
                    finished <- Event::init_unsignaled(),
                })
            }

            /// Holds up the worker thread until the test releases it, and gives up after a while,
            /// so that a regression fails this test rather than hanging it.
            fn hold_worker(dpc: &Dpc) {
                // SAFETY: `dpc` was initialized with `Some(this)` pointing to its enclosing
                // `SlowDpc`, which stays on the test thread's stack until `finished` is signaled
                // below.
                let slow = unsafe { dpc.arg::<SlowDpc>().unwrap().as_ref() };
                slow.running.signal();
                let _ = slow.release.wait(&Deadline::after_mono(
                    DurationMono::from_seconds(10),
                    TimerSlack::none(),
                ));
                let finished: *const Event = &raw const slow.finished;
                // SAFETY: `finished` points to the event in `slow`, which stays live until this
                // signal has released its wait lock (no reference to `slow` is used afterwards,
                // so the woken test thread may drop it), and no `ChainLockTransaction` is active
                // in DPC context.
                unsafe { Event::signal_worker(finished, Ok(()), None) };
            }
        }

        // Serialize against concurrent hotplug/unplug/suspend operations, matching production
        // callers of `DpcRunner::{shutdown, restore_threads}`.
        ksync::lock!(let _hotplug_lock = mp::HotplugLock::lock());

        // Stop and restart the `Dpc` threads of a secondary core if there is one, so that the boot
        // core keeps running its own `Dpc`s while this test holds one up.
        let online_secondaries = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        let cpu =
            if online_secondaries != 0 { highest_cpu_set(online_secondaries) } else { BOOT_CPU_ID };

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(cpu)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction`
            // held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        // Wait for the affinity change to move this thread, so that the `Dpc`s it queues and the
        // `DpcRunner` it shuts down both belong to `cpu`.
        let moved_by = current_mono_time() + DurationMono::from_seconds(10);
        while curr_cpu_num() != cpu && current_mono_time() < moved_by {
            let _ = sleep_relative(DurationMono::from_micros(200));
        }
        assert_eq!(curr_cpu_num(), cpu);
        let runner = &PerCpu::get_current().dpc_runner;

        fn signal_event(dpc: &Dpc) {
            let event_ptr = dpc.arg::<Event>().unwrap().as_ptr();
            // SAFETY: `event_ptr` points to an event on the test thread's stack, which stays live
            // until this signal has released its wait lock (taking `*const Event` avoids holding
            // a reference once the woken waiter may drop the event), and no
            // `ChainLockTransaction` is active in DPC context.
            unsafe { Event::signal_worker(event_ptr, Ok(()), None) };
        }

        let shutdown_deadline = DurationMono::from_millis(50);

        // Case 1: `shutdown` times out while a DPC blocks `held_queue`, then `restore_threads`
        // runs with an already-expired deadline before `slow` is released (the
        // `mp_unplug_cpu_mask_single_locked` error path). `restore_threads` cancels
        // `StopRequested -> Running` in place for `held_queue` without blocking and restarts
        // `queue_general` when `held_queue == QueueType::LowLatency`, so both queues run DPCs.
        for (held_queue, other_queue) in [
            (QueueType::General, QueueType::LowLatency),
            (QueueType::LowLatency, QueueType::General),
        ] {
            stack_pin_init!(let slow = SlowDpc::init());
            let slow: &SlowDpc = slow.as_ref().get_ref();
            stack_pin_init!(let queued_ran = Event::init_unsignaled());
            let queued_ran: &Event = queued_ran.as_ref().get_ref();
            let queued_dpc = Dpc::new(signal_event, Some(NonNull::from_ref(queued_ran)));
            let queued_enqueued = AtomicBool::new(false);

            // SAFETY: `slow` stays alive and unmoved on this thread's stack until `slow.dpc` has
            // run to its end, which the deferred wait for `slow.finished` below guarantees. A
            // failed `enqueue` does not queue `slow.dpc`.
            assert_ok!(unsafe { DpcRunner::enqueue(&slow.dpc, held_queue) });
            // Wait without a deadline, since `slow` lives on this thread's stack.
            let _ = slow.running.wait_infinite();
            let _finish_slow = zr::defer(|| {
                // However this test ends, let `slow.dpc` return, restore `runner`'s threads, and
                // drain `queued_dpc` if it was enqueued before `slow`/`queued_dpc`/`queued_ran`
                // go out of scope.
                slow.release.signal();
                let _ = slow.finished.wait_infinite();
                let _ =
                    runner.restore_threads(current_mono_time() + DurationMono::from_seconds(10));
                if queued_enqueued.load(Ordering::Acquire) {
                    let _ = queued_ran.wait_infinite();
                }
            });

            // Both `shutdown` calls time out and keep `held_queue`'s worker thread. For
            // `QueueType::LowLatency`, `queue_general` finishes shutting down on the first call
            // and is skipped by the second.
            assert_err!(
                runner.shutdown(current_mono_time() + shutdown_deadline),
                Status::TIMED_OUT
            );
            assert_err!(
                runner.shutdown(current_mono_time() + shutdown_deadline),
                Status::TIMED_OUT
            );

            // Queue a DPC onto `held_queue` while it is in `StopRequested`.
            // SAFETY: `queued_dpc` and `queued_ran` stay alive and unmoved on this thread's stack
            // until waited on below or in `_finish_slow`.
            assert_ok!(unsafe { DpcRunner::enqueue(&queued_dpc, held_queue) });
            queued_enqueued.store(true, Ordering::Release);

            // Restore with an already-expired deadline while `slow` still holds `held_queue`.
            // `held_queue` cancels `StopRequested -> Running` in place, and for
            // `QueueType::LowLatency` the already-stopped `queue_general` is restarted.
            assert_ok!(runner.restore_threads(current_mono_time()));

            // Verify `other_queue` runs DPCs immediately even while `slow` still holds `held_queue`.
            {
                stack_pin_init!(let other_ran = Event::init_unsignaled());
                let other_ran: &Event = other_ran.as_ref().get_ref();
                let other_dpc = Dpc::new(signal_event, Some(NonNull::from_ref(other_ran)));
                // SAFETY: `other_dpc` and `other_ran` stay alive until `other_ran.wait_infinite()`.
                assert_ok!(unsafe { DpcRunner::enqueue(&other_dpc, other_queue) });
                let _ = other_ran.wait_infinite();
            }

            // Releasing `slow` lets the existing worker on `held_queue` drain `queued_dpc`.
            slow.release.signal();
            let _ = queued_ran.wait_infinite();
            queued_enqueued.store(false, Ordering::Release);
        }

        // Case 2: direct retry of `shutdown` succeeding once `slow` is released (exercising
        // skipping already-stopped `queue_general` while joining `queue_low_latency`'s kept
        // thread), followed by enqueueing onto a fully stopped (`Exiting`) queue and restoring it.
        for held_queue in [QueueType::General, QueueType::LowLatency] {
            stack_pin_init!(let slow = SlowDpc::init());
            let slow: &SlowDpc = slow.as_ref().get_ref();
            stack_pin_init!(let queued_ran = Event::init_unsignaled());
            let queued_ran: &Event = queued_ran.as_ref().get_ref();
            let queued_dpc = Dpc::new(signal_event, Some(NonNull::from_ref(queued_ran)));
            let queued_enqueued = AtomicBool::new(false);

            // SAFETY: `slow` stays alive and unmoved until `_finish_slow` waits on `slow.finished`.
            assert_ok!(unsafe { DpcRunner::enqueue(&slow.dpc, held_queue) });
            let _ = slow.running.wait_infinite();
            let _finish_slow = zr::defer(|| {
                slow.release.signal();
                let _ = slow.finished.wait_infinite();
                let _ =
                    runner.restore_threads(current_mono_time() + DurationMono::from_seconds(10));
                if queued_enqueued.load(Ordering::Acquire) {
                    let _ = queued_ran.wait_infinite();
                }
            });

            assert_err!(
                runner.shutdown(current_mono_time() + shutdown_deadline),
                Status::TIMED_OUT
            );
            slow.release.signal();
            assert_ok!(runner.shutdown(current_mono_time() + DurationMono::from_seconds(10)));

            // Both queues are now stopped (`Exiting`). Enqueue a DPC onto `held_queue`, then
            // restore both queues and verify the queued DPC runs.
            // SAFETY: `queued_dpc` and `queued_ran` stay alive until waited on below or in
            // `_finish_slow`.
            assert_ok!(unsafe { DpcRunner::enqueue(&queued_dpc, held_queue) });
            queued_enqueued.store(true, Ordering::Release);
            assert_ok!(
                runner.restore_threads(current_mono_time() + DurationMono::from_seconds(10))
            );
            let _ = queued_ran.wait_infinite();
            queued_enqueued.store(false, Ordering::Release);

            // Both restored threads run fresh DPCs.
            for queue_type in [QueueType::General, QueueType::LowLatency] {
                stack_pin_init!(let ran = Event::init_unsignaled());
                let ran: &Event = ran.as_ref().get_ref();
                let dpc = Dpc::new(signal_event, Some(NonNull::from_ref(ran)));
                // SAFETY: `dpc` and `ran` stay alive and unmoved on this thread's stack until
                // `ran.wait_infinite()` returns after the `Dpc` has run.
                assert_ok!(unsafe { DpcRunner::enqueue(&dpc, queue_type) });
                let _ = ran.wait_infinite();
            }
        }

        // Case 3: `shutdown` times out while `slow` blocks `held_queue`, then `slow` finishes and
        // the worker transitions to `QueueState::Exiting` (with `thread.is_some()`) before
        // `restore_threads` runs. `DpcQueue::restore` must finish joining the exiting worker
        // before starting a replacement, and both queued and fresh DPCs must run.
        for held_queue in [QueueType::General, QueueType::LowLatency] {
            stack_pin_init!(let slow = SlowDpc::init());
            let slow: &SlowDpc = slow.as_ref().get_ref();
            stack_pin_init!(let queued_ran = Event::init_unsignaled());
            let queued_ran: &Event = queued_ran.as_ref().get_ref();
            let queued_dpc = Dpc::new(signal_event, Some(NonNull::from_ref(queued_ran)));
            let queued_enqueued = AtomicBool::new(false);

            // SAFETY: `slow` stays alive and unmoved until `_finish_slow` waits on `slow.finished`.
            assert_ok!(unsafe { DpcRunner::enqueue(&slow.dpc, held_queue) });
            let _ = slow.running.wait_infinite();
            let _finish_slow = zr::defer(|| {
                slow.release.signal();
                let _ = slow.finished.wait_infinite();
                let _ =
                    runner.restore_threads(current_mono_time() + DurationMono::from_seconds(10));
                if queued_enqueued.load(Ordering::Acquire) {
                    let _ = queued_ran.wait_infinite();
                }
            });

            assert_err!(
                runner.shutdown(current_mono_time() + shutdown_deadline),
                Status::TIMED_OUT
            );

            // Release `slow` and wait until the worker has committed to `QueueState::Exiting`
            // while its thread handle is still kept on the queue (`thread.is_some()`).
            slow.release.signal();
            let _ = slow.finished.wait_infinite();

            let queue = match held_queue {
                QueueType::General => &runner.queue_general,
                QueueType::LowLatency => &runner.queue_low_latency,
            };
            let exited_by = current_mono_time() + DurationMono::from_seconds(10);
            let (state, has_thread) = loop {
                let snapshot = {
                    // SAFETY: `DpcLock` is the global lock protecting all `DpcQueue` instances.
                    ksync::lock!(let guard = unsafe { queue.lock_lock(DpcLock::get()) });
                    (*guard.state(), guard.thread().is_some())
                };
                if snapshot.0 == QueueState::Exiting || current_mono_time() >= exited_by {
                    break snapshot;
                }
                let _ = sleep_relative(DurationMono::from_micros(200));
            };
            assert_eq!(state, QueueState::Exiting);
            assert_true!(has_thread);

            // Enqueue a DPC onto `held_queue` while it is in `(Exiting, Some(thread))`, then
            // restore both queues. `DpcQueue::restore` joins the exiting worker before starting a
            // replacement, which drains `queued_dpc`.
            // SAFETY: `queued_dpc` and `queued_ran` stay alive until waited on below or in
            // `_finish_slow`.
            assert_ok!(unsafe { DpcRunner::enqueue(&queued_dpc, held_queue) });
            queued_enqueued.store(true, Ordering::Release);
            assert_ok!(
                runner.restore_threads(current_mono_time() + DurationMono::from_seconds(10))
            );
            let _ = queued_ran.wait_infinite();
            queued_enqueued.store(false, Ordering::Release);

            // Both restored threads run fresh DPCs.
            for queue_type in [QueueType::General, QueueType::LowLatency] {
                stack_pin_init!(let ran = Event::init_unsignaled());
                let ran: &Event = ran.as_ref().get_ref();
                let dpc = Dpc::new(signal_event, Some(NonNull::from_ref(ran)));
                // SAFETY: `dpc` and `ran` stay alive and unmoved on this thread's stack until
                // `ran.wait_infinite()` returns after the `Dpc` has run.
                assert_ok!(unsafe { DpcRunner::enqueue(&dpc, queue_type) });
                let _ = ran.wait_infinite();
            }
        }
    }
}
