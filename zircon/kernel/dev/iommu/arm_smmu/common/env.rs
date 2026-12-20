// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Zero-cost environment seam (`SmmuEnv`) abstracting PMM page management, physmap conversions,
//! CPU data-cache cleaning, PTE write observation, `PinnedVmObject` physical range lookups,
//! interrupt control, deferred worker execution (`SmmuWorker`), thread-context wait events
//! (`SmmuWaitEvent`), and monotonic-clock / bounded-poll backoff across production kernel builds
//! (`cfg(is_kernel)`) and host tests (`cfg(not(is_kernel))`).

use core::ffi::c_void;
#[cfg(not(is_kernel))]
use core::ptr::NonNull;
#[cfg(is_kernel)]
use core::sync::atomic::{AtomicU8, Ordering};
#[cfg(is_kernel)]
use fbl::DoublyLinkedListContainable;
#[cfg(not(is_kernel))]
use fbl::DoublyLinkedListNode;
use zx_status::Status;

#[cfg(is_kernel)]
use crate::kernel::dpc::{Dpc, DpcRunner, QueueType};
#[cfg(is_kernel)]
use crate::kernel::event::Event;
#[cfg(is_kernel)]
use crate::kernel::thread::AutoPreemptDisabler;

use super::constants::{ArmSmmuMode, BtiPageLeakReason, InterruptPolarity, InterruptTriggerMode};
#[cfg(not(is_kernel))]
use super::host_env;
#[cfg(is_kernel)]
use super::smmu_mode::get_smmu_mode;
#[cfg(not(is_kernel))]
use super::smmu_mode::get_smmu_mode_bytes;
#[cfg(is_kernel)]
use crate::vm::vm_object::VmObjectInterface;

/// Raw spinlock type alias: the kernel's `TrackedSpinlock` in the kernel, and in host tests
/// (where `TrackedSpinlock` does not exist) a mutex which counts how many are held.
#[cfg(is_kernel)]
pub type SmmuRawSpinLock = crate::ksync_kernel::TrackedSpinlock;

/// Raw spinlock type alias for host tests. See [`host_env::HostSpinLock`].
#[cfg(not(is_kernel))]
pub type SmmuRawSpinLock = host_env::HostSpinLock;

/// Raw mutex type alias: the kernel's `TrackedMutex` in the kernel, and in host tests a lock which
/// a test that runs several threads can see being taken. See `host_env::HostMutex`.
#[cfg(is_kernel)]
pub type SmmuRawMutex = crate::ksync_kernel::TrackedMutex;

/// Raw mutex type alias for host tests. See [`host_env::HostMutex`].
#[cfg(not(is_kernel))]
pub type SmmuRawMutex = host_env::HostMutex;

pub use debug::DRIVER_OOPS_BANNER;

/// Banner used instead of [`DRIVER_OOPS_BANNER`] for expected fault reports from in-kernel
/// unit-test SMMU instances, so CI `tefmocheck` does not flag them as real `DRIVER OOPS` errors.
#[cfg(ktest)]
pub const DRIVER_TEST_OOPS_BANNER: &str = "\nDRIVER (TEST) OOPS\n";

/// Opaque representation of a host `vm_page_t` whose leading field at offset 0 is its intrusive
/// doubly-linked list node (`queue_node`).
#[cfg(not(is_kernel))]
#[repr(C)]
struct HostVmPage {
    queue_node: DoublyLinkedListNode<HostVmPage>,
}

#[cfg(not(is_kernel))]
zr::static_assert!(core::mem::size_of::<HostVmPage>() == 16);
#[cfg(not(is_kernel))]
zr::static_assert!(core::mem::align_of::<HostVmPage>() == 8);

/// Non-null handle to a physical page descriptor (`VmPage` in kernel, mock `vm_page_t` on host).
#[cfg_attr(is_kernel, repr(transparent))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuPage {
    #[cfg(is_kernel)]
    ptr: crate::vm::page::VmPagePtr,
    #[cfg(not(is_kernel))]
    ptr: NonNull<HostVmPage>,
    #[cfg(not(is_kernel))]
    pa: u64,
}

impl SmmuPage {
    /// Constructs an `SmmuPage` from a raw `vm_page_t` pointer, returning `None` if `ptr` is null.
    ///
    /// # Safety
    /// If non-null, `ptr` must point to a valid, live `vm_page_t` managed by the kernel PMM or host
    /// `host_env`.
    #[inline]
    pub unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
        #[cfg(is_kernel)]
        {
            // SAFETY: Caller guarantees `ptr` is null or a valid `VmPage` pointer.
            unsafe { crate::vm::page::VmPagePtr::from_raw(ptr.cast()).map(|ptr| Self { ptr }) }
        }
        #[cfg(not(is_kernel))]
        {
            NonNull::new(ptr.cast::<HostVmPage>()).map(|ptr| {
                // SAFETY: Caller guarantees non-null `ptr` points to a valid live host mock
                // `vm_page_t`. Caching its physical address inline avoids dereferencing `ptr` in
                // `SmmuPage::paddr`.
                let pa = unsafe { host_env::vm_page_paddr(ptr.as_ptr().cast()) };
                Self { ptr, pa }
            })
        }
    }

    /// Returns the raw `vm_page_t` pointer.
    #[inline]
    pub fn as_raw(self) -> *mut c_void {
        #[cfg(is_kernel)]
        {
            self.ptr.as_raw().cast()
        }
        #[cfg(not(is_kernel))]
        {
            self.ptr.as_ptr().cast()
        }
    }

    /// Returns the physical address of this page.
    #[inline]
    pub fn paddr(self) -> u64 {
        #[cfg(is_kernel)]
        {
            // SAFETY: In the kernel, `VmPage` descriptors reside in static PMM arenas for the
            // lifetime of the system, and `paddr_priv` is initialized once at arena boot and never
            // mutated thereafter. Reading `paddr()` through `self.ptr` therefore cannot race or
            // dereference freed memory.
            unsafe { u64::from(self.ptr.as_non_null().as_ref().paddr()) }
        }
        #[cfg(not(is_kernel))]
        {
            self.pa
        }
    }

    /// Returns the `next` pointer stored in this page's intrusive `queue_node`.
    ///
    /// # Safety
    /// - `self` must point to a live, allocated `VmPage` / `HostVmPage`.
    /// - `self`'s `queue_node` must not be linked into an `fbl::DoublyLinkedList`
    ///   (`VmPageDoublyLinkedList`), any non-null `next` pointer stored in `queue_node` must have
    ///   been written by [`SmmuPage::set_next`] and point to a live page (rather than an
    ///   `fbl::DoublyLinkedList` bit-0-tagged container sentinel), and the caller must have
    ///   exclusive access to the intrusive list containing `self`.
    #[inline]
    pub(crate) unsafe fn get_next(self) -> Option<Self> {
        #[cfg(is_kernel)]
        {
            // SAFETY: `self.ptr` is a valid live `VmPage` and caller owns the containing list.
            unsafe {
                let node = self.ptr.as_non_null().as_ref().get_node();
                crate::vm::page::VmPagePtr::from_raw(*node.next.get()).map(|ptr| Self { ptr })
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: `self.ptr` is a valid live `HostVmPage`, any non-null `next` pointer points
            // to a live `HostVmPage`, and caller owns the containing list.
            unsafe {
                let node = &self.ptr.as_ref().queue_node;
                Self::from_raw((*node.next.get()).cast())
            }
        }
    }

    /// Sets the `next` pointer stored in this page's intrusive `queue_node`.
    ///
    /// # Safety
    /// - `self` (and `next` when `Some`) must point to a live, allocated `VmPage` / `HostVmPage`.
    /// - `self`'s `queue_node` must not be linked into an `fbl::DoublyLinkedList`
    ///   (`VmPageDoublyLinkedList`), and the caller must have exclusive access to the intrusive
    ///   list containing `self`.
    #[inline]
    pub(crate) unsafe fn set_next(self, next: Option<Self>) {
        #[cfg(is_kernel)]
        {
            // SAFETY: `self.ptr` is a valid live `VmPage` and caller owns the containing list.
            unsafe {
                let node = self.ptr.as_non_null().as_ref().get_node();
                *node.next.get() = next.map_or(core::ptr::null_mut(), |p| p.ptr.as_raw());
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: `self.ptr` is a valid live `HostVmPage` and caller owns the containing list.
            unsafe {
                let node = &self.ptr.as_ref().queue_node;
                *node.next.get() = next.map_or(core::ptr::null_mut(), |p| p.ptr.as_ptr());
            }
        }
    }

    /// Returns the `prev` pointer stored in this page's intrusive `queue_node`.
    ///
    /// # Safety
    /// - `self` must point to a live, allocated `VmPage` / `HostVmPage`.
    /// - `self`'s `queue_node` must not be linked into an `fbl::DoublyLinkedList`
    ///   (`VmPageDoublyLinkedList`), any non-null `prev` pointer stored in `queue_node` must have
    ///   been written by [`SmmuPage::set_prev`] and point to a live page, and the caller must have
    ///   exclusive access to the intrusive list containing `self`.
    #[inline]
    pub(crate) unsafe fn get_prev(self) -> Option<Self> {
        #[cfg(is_kernel)]
        {
            // SAFETY: `self.ptr` is a valid live `VmPage` and caller owns the containing list.
            unsafe {
                let node = self.ptr.as_non_null().as_ref().get_node();
                crate::vm::page::VmPagePtr::from_raw(*node.prev.get()).map(|ptr| Self { ptr })
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: `self.ptr` is a valid live `HostVmPage`, any non-null `prev` pointer points
            // to a live `HostVmPage`, and caller owns the containing list.
            unsafe {
                let node = &self.ptr.as_ref().queue_node;
                Self::from_raw((*node.prev.get()).cast())
            }
        }
    }

    /// Sets the `prev` pointer stored in this page's intrusive `queue_node`.
    ///
    /// # Safety
    /// - `self` (and `prev` when `Some`) must point to a live, allocated `VmPage` / `HostVmPage`.
    /// - `self`'s `queue_node` must not be linked into an `fbl::DoublyLinkedList`
    ///   (`VmPageDoublyLinkedList`), and the caller must have exclusive access to the intrusive
    ///   list containing `self`.
    #[inline]
    pub(crate) unsafe fn set_prev(self, prev: Option<Self>) {
        #[cfg(is_kernel)]
        {
            // SAFETY: `self.ptr` is a valid live `VmPage` and caller owns the containing list.
            unsafe {
                let node = self.ptr.as_non_null().as_ref().get_node();
                *node.prev.get() = prev.map_or(core::ptr::null_mut(), |p| p.ptr.as_raw());
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: `self.ptr` is a valid live `HostVmPage` and caller owns the containing list.
            unsafe {
                let node = &self.ptr.as_ref().queue_node;
                *node.prev.get() = prev.map_or(core::ptr::null_mut(), |p| p.ptr.as_ptr());
            }
        }
    }
}

/// The kind of SMMUv3 in-memory structure a [`HwVisibleWrite::Structure`] store belongs to.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwStructKind {
    /// A level 1 stream table descriptor.
    L1StreamDesc = 0,
    /// A doubleword of a stream table entry.
    StreamEntry = 1,
    /// A doubleword of a context descriptor.
    ContextDesc = 2,
    /// A doubleword of a command queue entry.
    Command = 3,
}

impl HwStructKind {
    /// Base of the `level` codes used to carry a [`HwStructKind`] through the host PTE write
    /// observer, which is shared with translation table descriptor writes (levels `0..=3`).
    pub const LEVEL_CODE_BASE: u32 = 0x100;

    /// Returns the observer `level` code for this kind.
    #[inline]
    pub const fn level_code(self) -> u32 {
        Self::LEVEL_CODE_BASE + (self as u32)
    }

    /// Decodes an observer `level` code, or `None` if it denotes a translation table level.
    #[inline]
    pub const fn from_level_code(code: u32) -> Option<Self> {
        match code.wrapping_sub(Self::LEVEL_CODE_BASE) {
            0 => Some(Self::L1StreamDesc),
            1 => Some(Self::StreamEntry),
            2 => Some(Self::ContextDesc),
            3 => Some(Self::Command),
            _ => None,
        }
    }
}

/// A store into memory which the SMMU hardware reads, as reported to
/// [`SmmuEnv::observe_hw_visible_write`].
///
/// That memory is the stage 1 translation tables and, for SMMUv3, the in-memory configuration
/// structures and command queue entries.
#[cfg_attr(is_kernel, allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub enum HwVisibleWrite {
    /// One 64-bit translation table descriptor, in a table the writer believes is at `level`.
    Descriptor { level: u32, old_val: u64, new_val: u64 },
    /// One 64-bit doubleword of an SMMUv3 in-memory structure of the given kind.
    Structure { kind: HwStructKind, old_val: u64, new_val: u64 },
    /// `len` bytes of a translation table being zero-filled, which clears every descriptor in
    /// the range.
    TableZeroFill { len: usize },
}

#[cfg(is_kernel)]
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    Stopped = 0,
    Idle = 1,
    Queued = 2,
    Running = 3,
    Rerun = 4,
    Stopping = 5,
    Starting = 6,
}

#[cfg(is_kernel)]
impl WorkerState {
    #[inline]
    const fn from_u8(val: u8) -> Self {
        match val {
            0 => Self::Stopped,
            1 => Self::Idle,
            2 => Self::Queued,
            3 => Self::Running,
            4 => Self::Rerun,
            5 => Self::Stopping,
            6 => Self::Starting,
            _ => unreachable!(),
        }
    }
}

/// Work which an interrupt handler hands to thread context.
///
/// [`SmmuWorker::schedule`] may be called from an interrupt handler. Some time after each call,
/// the function given to [`SmmuWorker::start`] runs in thread context, where it may take mutexes,
/// wait and log at length. Calls made while the function has yet to run are merged into one, and
/// calls made while the function is running cause one further serialized run afterwards without
/// ever running `func` on two CPUs at once.
///
/// In the kernel this runs on [`DpcRunner`]'s [`QueueType::General`] queue using an inline [`Dpc`]
/// node, so scheduling allocates nothing and queues at most one [`Dpc`] per worker. On the host
/// the function runs as soon as the simulated interrupt handler which scheduled it has returned
/// (`host_env::interrupt_mock_trigger`), unless the test has given the worker a thread of its
/// own (`host_env::set_work_has_own_thread`).
#[cfg(is_kernel)]
#[pin_init::pin_data(PinnedDrop)]
pub(crate) struct SmmuWorker {
    // Safety invariant: structurally pinned because `dpc`'s intrusive list node is linked into
    // `DpcRunner`'s queue while `state` is `Queued`, and its `arg` points back to `Self`. Only
    // enqueued on an `Idle -> Queued` or `Rerun -> Queued` transition when not already queued, and
    // always drained before `stop()` returns.
    #[pin]
    dpc: Dpc,
    #[pin]
    done: Event,
    state: AtomicU8,
    // Safety invariant: written only by `start` while `state == Starting` and cleared by `stop`
    // while `state == Stopping` after any queued/running `dpc_thunk` has signaled `done`; read
    // only by `dpc_thunk` while `state == Running`. The stored `(func, arg)` pair is sound to
    // invoke serially from `QueueType::General` DPC threads until `stop()` returns.
    work: core::cell::UnsafeCell<Option<(unsafe extern "C" fn(*const c_void), *const c_void)>>,
}

#[cfg(is_kernel)]
impl core::fmt::Debug for SmmuWorker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SmmuWorker")
            .field("state", &WorkerState::from_u8(self.state.load(Ordering::Relaxed)))
            .finish_non_exhaustive()
    }
}

#[cfg(is_kernel)]
#[pin_init::pinned_drop]
impl pin_init::PinnedDrop for SmmuWorker {
    fn drop(self: core::pin::Pin<&mut Self>) {
        assert_eq!(
            WorkerState::from_u8(self.state.load(Ordering::Acquire)),
            WorkerState::Stopped,
            "SmmuWorker dropped without calling stop()"
        );
    }
}

// SAFETY: Moving a stopped `SmmuWorker` (or transferring ownership of a pinned `SmmuWorker` across
// threads) is sound: `dpc`'s `!Send` intrusive `DoublyLinkedListNode<Dpc>` is only linked while
// `state == Queued` and its `arg: Option<NonNull<c_void>>` points to the pinned `Self`; `work`'s
// raw `*const c_void` is only dereferenced by `func` under `start()`'s safety contract; and
// `done`/`state` are `Send`.
#[cfg(is_kernel)]
unsafe impl Send for SmmuWorker {}
// SAFETY: Concurrent shared access via `&SmmuWorker` is synchronized by `state`, `done`, and
// `DpcRunner`'s internal queue lock: `dpc` (including its `!Sync` intrusive node and `arg`
// pointer) is only enqueued on exclusive `Idle -> Queued` / `Rerun -> Queued` transitions and
// popped by `DpcRunner`; `work` is mutated only while `state` is `Starting` (in `start`) or
// `Stopping` after `done` is signaled (in `stop`) and read only by `dpc_thunk` while `Running`.
#[cfg(is_kernel)]
unsafe impl Sync for SmmuWorker {}

#[cfg(is_kernel)]
impl SmmuWorker {
    /// Returns an initializer for a worker which has not been started.
    ///
    /// Note: because `init()` captures the address of `Self` into `self.dpc`'s `arg` pointer,
    /// heap allocations of `SmmuWorker` (or structs containing it) should be initialized from the
    /// root allocation provenance (e.g., `kalloc::Box::try_pin_init`, or `try_new_uninit` +
    /// `into_raw_with_allocator` + `__pinned_init` for raw/custom smart pointers) rather than
    /// through a reborrowed `DerefMut` pointer.
    pub(crate) fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(&this in Self {
            dpc: Dpc::new(Self::dpc_thunk, Some(this)),
            done <- Event::init_unsignaled(),
            state: AtomicU8::new(WorkerState::Stopped as u8),
            work: core::cell::UnsafeCell::new(None),
        })
    }

    /// Starts the worker: from now on each [`SmmuWorker::schedule`] leads to a serialized call of
    /// `func(arg)` in thread context.
    ///
    /// # Safety
    /// - `self` must currently be in the stopped state (either freshly initialized or after a
    ///   completed [`SmmuWorker::stop`]), and `start` must not be called concurrently with another
    ///   `start` or `stop`.
    /// - `self` must remain pinned in place at its initialized address and valid until
    ///   [`SmmuWorker::stop`] has returned.
    /// - `func(arg)` must be sound to call serially zero or more times from `QueueType::General`
    ///   DPC threads until [`SmmuWorker::stop`] has returned.
    pub(crate) unsafe fn start(
        &self,
        func: unsafe extern "C" fn(*const c_void),
        arg: *const c_void,
    ) {
        self.state
            .compare_exchange(
                WorkerState::Stopped as u8,
                WorkerState::Starting as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .expect("SmmuWorker::start called while not Stopped");
        let _ = self.done.unsignal();
        // SAFETY: `state` transitioned exclusively from `Stopped` to `Starting`, so no `dpc_thunk`
        // is queued or running and no concurrent `start` or `stop` can access `work`.
        unsafe {
            *self.work.get() = Some((func, arg));
        }
        self.state.store(WorkerState::Idle as u8, Ordering::Release);
    }

    fn dpc_thunk(dpc: &Dpc) {
        let this_ptr = dpc.arg::<Self>().expect("SmmuWorker::dpc_thunk missing self").as_ptr();

        // Project raw field pointers without forming `&Self` across terminal transitions
        // (`Running -> Idle` or `Event::signal_worker` for `Stopping`), so that an owner returning
        // from `stop()` on another CPU may drop `Self` immediately.
        //
        // SAFETY: `this_ptr` is non-null and aligned, and points to the pinned `SmmuWorker` whose
        // `dpc` was queued; raw place projection does not dereference memory or create `&Self`.
        let (dpc_ptr, done_ptr, state_ptr, work_ptr) = unsafe {
            (
                &raw const (*this_ptr).dpc,
                &raw const (*this_ptr).done,
                &raw const (*this_ptr).state,
                &raw const (*this_ptr).work,
            )
        };

        // Transition `Queued -> Running`, unless `stop` already moved us to `Stopping`.
        //
        // SAFETY: `this_ptr` stays alive at least until `Running -> Idle` or `Event::signal_worker`
        // below completes.
        let entered_running = match unsafe { &*state_ptr }.compare_exchange(
            WorkerState::Queued as u8,
            WorkerState::Running as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(observed) => {
                debug_assert_eq!(WorkerState::from_u8(observed), WorkerState::Stopping);
                false
            }
        };

        if !entered_running {
            // `stop` is waiting in `done.wait_infinite()`; drop queued work without running it,
            // leaving `state == Stopping` until `stop` clears `work` and stores `Stopped`.
            // SAFETY: `this_ptr` stays valid until `Event::signal_worker` releases `done`'s wait
            // queue lock, and `dpc_thunk` runs in thread context with no chainlock active.
            unsafe {
                Event::signal_worker(done_ptr, Ok(()), None);
            }
            return;
        }

        // SAFETY: `start` wrote `work` before `Release`-storing `Idle`, and `stop` does not touch
        // `work` until after `done` is signaled below.
        let work = unsafe { *(*work_ptr).get() };
        if let Some((func, arg)) = work {
            // SAFETY: `start`'s caller guarantees `func(arg)` is sound to call until `stop`
            // returns, and `stop` waits for this `RUNNING` turn to finish.
            unsafe { func(arg) };
        }

        // SAFETY: `state` is still `Running`, `Rerun`, or `Stopping`, so `stop()` has not yet
        // returned and `this_ptr` remains valid.
        let mut state = unsafe { (*state_ptr).load(Ordering::Acquire) };
        loop {
            match WorkerState::from_u8(state) {
                WorkerState::Running => {
                    // SAFETY: As above; if the CAS succeeds we touch nothing of `this_ptr` after
                    // publishing `Idle`.
                    match unsafe { &*state_ptr }.compare_exchange_weak(
                        WorkerState::Running as u8,
                        WorkerState::Idle as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(observed) => state = observed,
                    }
                }
                WorkerState::Rerun => {
                    // Re-enqueue at the tail of `QueueType::General` rather than looping inline so
                    // other general DPCs on this CPU cannot be starved. Holding
                    // `AutoPreemptDisabler` ensures `dpc` cannot be popped on another turn until
                    // `enqueue` has returned.
                    let _preempt_disable = AutoPreemptDisabler::new();
                    // SAFETY: `state` has not yet reached `Idle` or `Stopped`, so `this_ptr` is
                    // valid; on `Ok`, `Queued` keeps `stop()` waiting until the newly queued turn
                    // runs `dpc_thunk`.
                    match unsafe { &*state_ptr }.compare_exchange_weak(
                        WorkerState::Rerun as u8,
                        WorkerState::Queued as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: `this_ptr` is pinned and stays valid until `stop()` observes
                            // the queued `dpc_thunk` finish; `dpc` was already popped before this
                            // `dpc_thunk` ran, so it is not in any `DpcQueue`.
                            let res = unsafe { DpcRunner::enqueue(&*dpc_ptr, QueueType::General) };
                            debug_assert!(res.is_ok());
                            return;
                        }
                        Err(observed) => state = observed,
                    }
                }
                WorkerState::Stopping => {
                    // Leave `state == Stopping` so `stop()` keeps exclusive ownership until it
                    // clears `work` and stores `Stopped`.
                    // SAFETY: `stop` is blocked on `done`, keeping `this_ptr` valid until
                    // `Event::signal_worker` releases `done`'s wait queue lock.
                    unsafe {
                        Event::signal_worker(done_ptr, Ok(()), None);
                    }
                    return;
                }
                WorkerState::Stopped
                | WorkerState::Starting
                | WorkerState::Idle
                | WorkerState::Queued => unreachable!(),
            }
        }
    }

    /// Asks for the worker's function to be run. Safe to call from an interrupt handler, and
    /// before `start` or after `stop`, where it does nothing.
    ///
    /// As with `Event::signal`, a thread-context caller which has disabled interrupts but not
    /// preemption (without holding a spinlock) may be switched to the woken DPC thread before
    /// `schedule()` returns, so such callers must disable preemption first.
    ///
    /// Callers must synchronize shared work state with `func` using a lock (e.g., `irq_lock`) or
    /// `SeqCst` atomics; `schedule()` uses `Acquire`/`AcqRel` transitions on `state`, which do not
    /// by themselves provide a `SeqCst` Dekker fence against lock-free `Release`/`Acquire` work
    /// queues.
    #[inline]
    pub(crate) fn schedule(&self) {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            match WorkerState::from_u8(state) {
                WorkerState::Stopped
                | WorkerState::Starting
                | WorkerState::Queued
                | WorkerState::Rerun
                | WorkerState::Stopping => return,
                WorkerState::Running => {
                    match self.state.compare_exchange_weak(
                        WorkerState::Running as u8,
                        WorkerState::Rerun as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(observed) => state = observed,
                    }
                }
                WorkerState::Idle => {
                    // Disable preemption across `Idle -> Queued` and `DpcRunner::enqueue` so the
                    // current CPU's pinned `dpcg` thread cannot pop `self.dpc` (and let a
                    // concurrent `stop()` drop `self`) before `enqueue` returns. Disabled
                    // interrupts alone are not enough: when `enqueue`'s `Event::signal` wakes
                    // `dpcg` with a zero preempt disable count, it switches to `dpcg` before
                    // returning, even with interrupts disabled. In hard IRQ context,
                    // `int_handler_start` already holds a preempt disable count, so this nests
                    // without flushing.
                    let _preempt_disable = AutoPreemptDisabler::new();
                    match self.state.compare_exchange_weak(
                        WorkerState::Idle as u8,
                        WorkerState::Queued as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: `self` is pinned by `start`'s contract and cannot be dropped
                            // until `stop()` returns, which waits for any `Queued` DPC to be popped
                            // and complete `dpc_thunk`.
                            let res = unsafe { DpcRunner::enqueue(&self.dpc, QueueType::General) };
                            debug_assert!(res.is_ok());
                            return;
                        }
                        Err(observed) => state = observed,
                    }
                }
            }
        }
    }

    /// Stops the worker and waits for any queued or running [`Dpc`] turn on any CPU to finish.
    /// Work scheduled but not yet run is dropped.
    ///
    /// Must be called from normal thread context (never from `func` itself or from any general
    /// [`Dpc`] callback, since `stop` blocks on `done` until the current CPU's `QueueType::General`
    /// thread drains `dpc_thunk`), and without holding any lock that `func` acquires. Each worker
    /// callback bounds its per-turn batch size (`MAX_FAULTS_PER_DPC_TURN` /
    /// `MAX_BATCHES_PER_DPC_TURN`) and per-poll TLB/command timeout (`utils::POLL_TIMEOUT_NS`,
    /// 10 s, after which the driver panics); a worker turn can hold its CPU's general DPC thread
    /// for at least that long.
    ///
    /// # Panics
    /// Panics if called concurrently with another `stop` or `start` on the same `SmmuWorker`.
    pub(crate) fn stop(&self) {
        SmmuEnv::assert_may_block("SmmuWorker::stop");
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            match WorkerState::from_u8(state) {
                WorkerState::Stopped => return,
                WorkerState::Idle => {
                    match self.state.compare_exchange_weak(
                        WorkerState::Idle as u8,
                        WorkerState::Stopping as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: `state` transitioned directly from `Idle` to `Stopping`, so
                            // no `dpc_thunk` is queued or running, and `Stopping` prevents any
                            // concurrent `schedule`, `start`, or `stop` from accessing `work` until
                            // `Stopped` is stored below.
                            unsafe {
                                *self.work.get() = None;
                            }
                            self.state.store(WorkerState::Stopped as u8, Ordering::Release);
                            return;
                        }
                        Err(observed) => state = observed,
                    }
                }
                WorkerState::Queued | WorkerState::Running | WorkerState::Rerun => {
                    match self.state.compare_exchange_weak(
                        state,
                        WorkerState::Stopping as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            let res = self.done.wait_infinite();
                            assert!(res.is_ok(), "SmmuWorker::stop wait_infinite failed: {res:?}");
                            assert_eq!(
                                WorkerState::from_u8(self.state.load(Ordering::Acquire)),
                                WorkerState::Stopping
                            );
                            // SAFETY: `dpc_thunk` has signaled `done` while leaving `state` at
                            // `Stopping`, so no `dpc_thunk` is running or queued, and `Stopping`
                            // excludes concurrent `schedule`, `start`, or `stop` until `Stopped` is
                            // stored below.
                            unsafe {
                                *self.work.get() = None;
                            }
                            self.state.store(WorkerState::Stopped as u8, Ordering::Release);
                            return;
                        }
                        Err(observed) => state = observed,
                    }
                }
                WorkerState::Starting => {
                    panic!("concurrent SmmuWorker::start and stop calls are not supported");
                }
                WorkerState::Stopping => {
                    panic!("concurrent SmmuWorker::stop calls are not supported");
                }
            }
        }
    }
}

#[cfg(not(is_kernel))]
enum HostWorkerState {
    Stopped,
    Idle { owner_env_id: u64, func: unsafe extern "C" fn(*const c_void), arg: *const c_void },
    Queued { owner_env_id: u64, func: unsafe extern "C" fn(*const c_void), arg: *const c_void },
    Running { owner_env_id: u64, func: unsafe extern "C" fn(*const c_void), arg: *const c_void },
    Rerun { owner_env_id: u64, func: unsafe extern "C" fn(*const c_void), arg: *const c_void },
    Stopping,
}

/// The host form of the worker: see the kernel one above.
#[cfg(not(is_kernel))]
#[pin_init::pin_data(PinnedDrop)]
pub(crate) struct SmmuWorker {
    state: std::sync::Mutex<HostWorkerState>,
    #[pin]
    _pin: core::marker::PhantomPinned,
}

// SAFETY: `SmmuWorker` synchronizes all state transitions (including the raw `arg: *const c_void`
// pointer stored inside `HostWorkerState`) behind `self.state: Mutex<_>`, and `start()`'s caller
// guarantees `func(arg)` is sound to invoke until `stop()` returns.
#[cfg(not(is_kernel))]
unsafe impl Send for SmmuWorker {}
// SAFETY: As above.
#[cfg(not(is_kernel))]
unsafe impl Sync for SmmuWorker {}

#[cfg(not(is_kernel))]
impl core::fmt::Debug for SmmuWorker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SmmuWorker").finish_non_exhaustive()
    }
}

#[cfg(not(is_kernel))]
#[pin_init::pinned_drop]
impl pin_init::PinnedDrop for SmmuWorker {
    fn drop(self: core::pin::Pin<&mut Self>) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            matches!(*guard, HostWorkerState::Stopped),
            "SmmuWorker dropped without calling stop()"
        );
    }
}

#[cfg(not(is_kernel))]
impl SmmuWorker {
    /// Returns an initializer for a worker which has not been started.
    pub(crate) fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            state: std::sync::Mutex::new(HostWorkerState::Stopped),
            _pin: core::marker::PhantomPinned,
        })
    }

    #[inline]
    fn worker_id(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    /// Trampoline invoked by `host_env` deferred-work execution.
    ///
    /// # Safety
    /// `worker` must point to a pinned, live [`SmmuWorker`] whose `defer_work` entry has not been
    /// cancelled.
    unsafe extern "C" fn host_thunk(worker: *const c_void) {
        // SAFETY: Caller (`host_env`) invokes this only for an uncancelled `defer_work` item, and
        // `start()` guarantees `SmmuWorker` stays pinned and alive until `stop()` cancels it.
        let this = unsafe { &*worker.cast::<Self>() };
        let (func, arg) = {
            let mut guard = this.state.lock().unwrap();
            match *guard {
                HostWorkerState::Queued { owner_env_id, func, arg } => {
                    assert_eq!(
                        owner_env_id,
                        host_env::current_env_id(),
                        "SmmuWorker deferred work ran in a different host_env than start()"
                    );
                    *guard = HostWorkerState::Running { owner_env_id, func, arg };
                    (func, arg)
                }
                _ => unreachable!("host_thunk invoked while SmmuWorker was not Queued"),
            }
        };
        // SAFETY: `start()`'s caller guarantees `func(arg)` is sound to call until `stop()`
        // returns, and `state` is `Running` so `stop()` cannot return while we execute.
        unsafe { func(arg) };
        let mut guard = this.state.lock().unwrap();
        match *guard {
            HostWorkerState::Running { owner_env_id, func, arg } => {
                *guard = HostWorkerState::Idle { owner_env_id, func, arg };
            }
            HostWorkerState::Rerun { owner_env_id, func, arg } => {
                *guard = HostWorkerState::Queued { owner_env_id, func, arg };
                // SAFETY: `this` remains pinned and alive until `stop()` cancels any queued work.
                unsafe {
                    host_env::defer_work(
                        this.worker_id(),
                        Self::host_thunk,
                        core::ptr::from_ref(this).cast(),
                    );
                }
            }
            HostWorkerState::Stopping => {
                *guard = HostWorkerState::Stopped;
            }
            _ => unreachable!("SmmuWorker state corrupted while Running"),
        }
    }

    /// See the kernel form.
    ///
    /// # Safety
    /// - `self` must currently be in the stopped state and remain pinned in place until
    ///   [`SmmuWorker::stop`] has returned.
    /// - `func(arg)` must be sound to call until [`SmmuWorker::stop`] has returned.
    /// - On the host, all subsequent [`SmmuWorker::schedule`], [`SmmuWorker::stop`], and
    ///   deferred-work executions for `self` must occur within the same `host_env` environment
    ///   that called `start()`.
    pub(crate) unsafe fn start(
        &self,
        func: unsafe extern "C" fn(*const c_void),
        arg: *const c_void,
    ) {
        let mut guard = self.state.lock().unwrap();
        assert!(
            matches!(*guard, HostWorkerState::Stopped),
            "SmmuWorker::start called while worker is not stopped"
        );
        *guard = HostWorkerState::Idle { owner_env_id: host_env::current_env_id(), func, arg };
    }

    /// See the kernel form.
    #[inline]
    pub(crate) fn schedule(&self) {
        let mut guard = self.state.lock().unwrap();
        match *guard {
            HostWorkerState::Stopped | HostWorkerState::Stopping => {}
            HostWorkerState::Idle { owner_env_id, func, arg } => {
                assert_eq!(
                    owner_env_id,
                    host_env::current_env_id(),
                    "SmmuWorker::schedule called from a different host_env than start()"
                );
                *guard = HostWorkerState::Queued { owner_env_id, func, arg };
                // SAFETY: `self` remains pinned and `func(arg)` stays valid until `stop()` cancels
                // any queued work; holding `self.state` prevents `stop()` from racing.
                unsafe {
                    host_env::defer_work(
                        self.worker_id(),
                        Self::host_thunk,
                        core::ptr::from_ref(self).cast(),
                    );
                }
            }
            HostWorkerState::Queued { owner_env_id, .. }
            | HostWorkerState::Rerun { owner_env_id, .. } => {
                assert_eq!(
                    owner_env_id,
                    host_env::current_env_id(),
                    "SmmuWorker::schedule called from a different host_env than start()"
                );
            }
            HostWorkerState::Running { owner_env_id, func, arg } => {
                assert_eq!(
                    owner_env_id,
                    host_env::current_env_id(),
                    "SmmuWorker::schedule called from a different host_env than start()"
                );
                *guard = HostWorkerState::Rerun { owner_env_id, func, arg };
            }
        }
    }

    /// See the kernel form.
    pub(crate) fn stop(&self) {
        SmmuEnv::assert_may_block("SmmuWorker::stop");
        let wait_for_running = {
            let mut guard = self.state.lock().unwrap();
            match *guard {
                HostWorkerState::Stopped => false,
                HostWorkerState::Stopping => {
                    panic!("concurrent SmmuWorker::stop calls are not supported");
                }
                HostWorkerState::Running { owner_env_id, .. }
                | HostWorkerState::Rerun { owner_env_id, .. } => {
                    assert_eq!(
                        owner_env_id,
                        host_env::current_env_id(),
                        "SmmuWorker::stop called from a different host_env than start()"
                    );
                    if host_env::in_concurrent_run() {
                        *guard = HostWorkerState::Stopping;
                        true
                    } else {
                        panic!(
                            "SmmuWorker::stop called while callback is running (re-entrant stop \
                             is not supported)"
                        );
                    }
                }
                HostWorkerState::Idle { owner_env_id, .. }
                | HostWorkerState::Queued { owner_env_id, .. } => {
                    assert_eq!(
                        owner_env_id,
                        host_env::current_env_id(),
                        "SmmuWorker::stop called from a different host_env than start()"
                    );
                    host_env::cancel_deferred_work(self.worker_id());
                    *guard = HostWorkerState::Stopped;
                    false
                }
            }
        };
        if wait_for_running {
            while matches!(*self.state.lock().unwrap(), HostWorkerState::Stopping) {
                host_env::sched_wait_for_other("worker_stop");
            }
        }
    }
}

/// Thread-context wait event (`Event` in the kernel; atomic flag in host tests).
#[cfg(is_kernel)]
#[pin_init::pin_data]
pub(crate) struct SmmuWaitEvent {
    #[pin]
    event: Event,
}

#[cfg(is_kernel)]
impl SmmuWaitEvent {
    /// Returns an initializer for an initially unsignaled wait event.
    pub(crate) fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self { event <- Event::init_unsignaled() })
    }

    /// Signals the event, waking any blocked waiter. Must be called from thread context (no
    /// spinlock held).
    #[inline]
    pub(crate) fn signal(&self) {
        self.event.signal();
    }

    /// Resets the event to the unsignaled state. Must be called from thread context (no spinlock
    /// held).
    #[inline]
    pub(crate) fn unsignal(&self) {
        let _ = self.event.unsignal();
    }

    /// Blocks the calling thread until the event is signaled.
    #[inline]
    pub(crate) fn wait(&self) {
        SmmuEnv::assert_may_block("SmmuWaitEvent::wait");
        let res = self.event.wait_infinite();
        debug_assert!(res.is_ok());
    }
}

/// Host form of [`SmmuWaitEvent`].
#[cfg(not(is_kernel))]
#[pin_init::pin_data]
pub(crate) struct SmmuWaitEvent {
    signaled: core::sync::atomic::AtomicBool,
    #[pin]
    _pin: core::marker::PhantomPinned,
}

#[cfg(not(is_kernel))]
impl SmmuWaitEvent {
    /// Returns an initializer for an initially unsignaled wait event.
    pub(crate) fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            signaled: core::sync::atomic::AtomicBool::new(false),
            _pin: core::marker::PhantomPinned,
        })
    }

    /// Signals the event.
    #[inline]
    pub(crate) fn signal(&self) {
        host_env::assert_thread_context("SmmuWaitEvent::signal");
        // `Release` pairs with `wait`'s `Acquire` load so state written before `signal()` is
        // visible once `wait()` observes `true`.
        self.signaled.store(true, core::sync::atomic::Ordering::Release);
    }

    /// Resets the event to the unsignaled state.
    #[inline]
    pub(crate) fn unsignal(&self) {
        host_env::assert_thread_context("SmmuWaitEvent::unsignal");
        // `Relaxed` is sufficient: `wait()` does not synchronize-with `false`, and callers order
        // `unsignal()` before the matching `signal()` externally.
        self.signaled.store(false, core::sync::atomic::Ordering::Relaxed);
    }

    /// Waits for the event to be signaled, firing [`host_env::TestPoint::Sleep`] and either
    /// yielding through [`host_env::schedule_point`] in a concurrent run or driving pending
    /// single-threaded deferred work.
    #[inline]
    pub(crate) fn wait(&self) {
        SmmuEnv::assert_may_block("SmmuWaitEvent::wait");
        // `Acquire` pairs with `signal`'s `Release` store.
        if !self.signaled.load(core::sync::atomic::Ordering::Acquire) {
            host_env::at_test_point(host_env::TestPoint::Sleep);
        }
        while !self.signaled.load(core::sync::atomic::Ordering::Acquire) {
            if host_env::in_concurrent_run() {
                let ran_work = host_env::run_one_deferred_work();
                if !self.signaled.load(core::sync::atomic::Ordering::Acquire) {
                    if ran_work {
                        host_env::schedule_point("event_wait", true);
                    } else {
                        host_env::sched_wait_for_other("event_wait");
                    }
                }
            } else {
                assert!(
                    host_env::run_one_deferred_work(),
                    "SmmuWaitEvent::wait blocked with no deferred work to signal it"
                );
            }
        }
    }
}

/// What a `PageCache` is doing with translation table pages, as reported to
/// [`SmmuEnv::observe_table_cache`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableCacheEvent {
    /// A table page was unlinked from its translation tables and put in the cache. The hardware
    /// may still walk into it until the invalidation which follows has completed.
    Retired = 0,
    /// A page was taken out of the cache to be used as a table again.
    Reused = 1,
    /// The cache is about to be trimmed: pages may go back to the PMM.
    Trim = 2,
}

/// Zero-cost environment façade for SMMU page-table and page-cache operations.
///
/// [`SmmuEnv`] provides a unified static API over PMM allocation, physmap conversion, cache
/// maintenance, thread sleep, interrupt control, and PTE write observation that compiles to direct
/// Zircon kernel calls under `cfg(is_kernel)` and routes to the host test environment (`host_env`)
/// under `cfg(not(is_kernel))`.
pub struct SmmuEnv;

impl SmmuEnv {
    /// Allocates a single physical page from the PMM.
    #[inline]
    pub fn alloc_page(alloc_flags: u32) -> Result<SmmuPage, Status> {
        #[cfg(is_kernel)]
        {
            let (ptr, _pa) = crate::vm::pmm::alloc_page(alloc_flags)?;
            Ok(SmmuPage { ptr })
        }
        #[cfg(not(is_kernel))]
        {
            let mut raw_page: *mut c_void = core::ptr::null_mut();
            // SAFETY: `raw_page` is a valid stack out-pointer.
            let status = unsafe { host_env::pmm_alloc_page(alloc_flags, &raw mut raw_page) };
            Status::ok(status)?;
            // SAFETY: `host_env::pmm_alloc_page` succeeded and populated `raw_page`.
            unsafe { SmmuPage::from_raw(raw_page).ok_or(Status::NO_MEMORY) }
        }
    }

    /// Returns a single unlinked physical page to the PMM.
    ///
    /// # Safety
    /// `page` must have been allocated via [`SmmuEnv::alloc_page`] or [`SmmuEnv::alloc_contiguous`],
    /// must not be linked into any intrusive list, and must no longer be referenced by any live CPU
    /// reference, active translation table, or IOTLB.
    #[inline]
    pub unsafe fn free_page(page: SmmuPage) {
        #[cfg(is_kernel)]
        {
            // SAFETY: Caller guarantees `page` is unlinked and uniquely owned for reclamation.
            unsafe {
                crate::vm::pmm::free_page(page.ptr);
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: Caller guarantees `page` is unlinked and uniquely owned for reclamation.
            unsafe {
                host_env::pmm_free_page(page.as_raw());
            }
        }
    }

    /// Frees a chain of physical pages back to the PMM, taking the PMM lock once for the whole
    /// chain rather than once per page.
    ///
    /// `first` is the first page of a singly-linked chain connected through the pages' intrusive
    /// `queue_node` `next` pointers.
    ///
    /// # Safety
    /// - The chain starting at `first` must be acyclic, null-terminated, and linked exclusively
    ///   through `next` pointers written by [`SmmuPage::set_next`].
    /// - Every page in the chain must be a valid allocated PMM page uniquely owned by the caller
    ///   for reclamation, with no live CPU references, active translation-table entries, or IOTLB
    ///   entries referencing it.
    /// - The chain must not be reachable from any other list, and `first`'s `prev` pointer must be
    ///   null.
    pub unsafe fn free_page_chain(first: SmmuPage) {
        #[cfg(is_kernel)]
        {
            // Move the chain onto a proper `VmPageDoublyLinkedList`, which is what the PMM's
            // batched free consumes.
            pin_init::stack_pin_init!(let list = crate::vm::page::VmPageDoublyLinkedList::new());
            let mut cur = Some(first);
            while let Some(page) = cur {
                // SAFETY:
                // - `page.get_next()`: caller guarantees `page` is a live, uniquely owned PMM page
                //   whose `next` link was written by `SmmuPage::set_next` and is null or live.
                // - `page.set_next(None)` / `page.set_prev(None)`: caller owns the chain
                //   exclusively, unlinking `page` before moving it to `list`.
                // - `list.as_mut().push_back_raw(...)`: `list` is stack-pinned and never moved,
                //   and `page` is now unlinked from all lists.
                unsafe {
                    cur = page.get_next();
                    page.set_next(None);
                    page.set_prev(None);
                    list.as_mut().push_back_raw(page.ptr.as_non_null());
                }
            }
            // SAFETY: Caller guarantees every page now on `list` is a valid allocated PMM page
            // owned by us. `free_list` drains `list`, leaving it empty.
            unsafe {
                crate::vm::pmm::free_list(list);
            }
        }
        #[cfg(not(is_kernel))]
        {
            let mut cur = Some(first);
            while let Some(page) = cur {
                // SAFETY:
                // - `page.get_next()`: caller guarantees `page` is a live, uniquely owned host
                //   page whose `next` link was written by `SmmuPage::set_next` and is null or live.
                // - `page.set_next(None)` / `page.set_prev(None)`: caller owns the chain
                //   exclusively, fully unlinking `page` before freeing.
                // - `host_env::pmm_free_page(...)`: `page` is now unlinked, uniquely owned, and no
                //   longer referenced by CPU, translation tables, or IOTLB.
                unsafe {
                    cur = page.get_next();
                    page.set_next(None);
                    page.set_prev(None);
                    host_env::pmm_free_page(page.as_raw());
                }
            }
        }
    }

    /// Allocates `count` physically contiguous pages aligned to `1 << align_log2` bytes and
    /// returns the physical address of the first.
    pub fn alloc_contiguous(count: usize, align_log2: u8) -> Result<u64, Status> {
        if count == 0 || align_log2 > 31 {
            return Err(Status::INVALID_ARGS);
        }
        #[cfg(is_kernel)]
        {
            pin_init::stack_pin_init!(let list = crate::vm::page::VmPageDoublyLinkedList::new());
            let pa = crate::vm::pmm::alloc_contiguous(count, 0, align_log2, list.as_mut())?;
            // The pages are tracked by their physical address from here on, and are handed back
            // as a batch by `free_contiguous`, so take them off the list.
            while list.as_mut().pop_front().is_some() {}
            Ok(pa.0 as u64)
        }
        #[cfg(not(is_kernel))]
        {
            host_env::pmm_alloc_contiguous(count, align_log2)
        }
    }

    /// Returns `count` pages starting at physical address `pa`, as allocated by
    /// [`SmmuEnv::alloc_contiguous`], to the PMM.
    ///
    /// # Safety
    /// - `pa` must be page-aligned and `[pa, pa + count * PAGE_SIZE)` must be the exact range
    ///   returned by a single [`SmmuEnv::alloc_contiguous`] call.
    /// - The caller must have exclusive ownership of all `count` pages (no double-free), with no
    ///   live CPU references, intrusive list links, or concurrent hardware accesses.
    pub unsafe fn free_contiguous(pa: u64, count: usize) {
        if count == 0 {
            return;
        }
        #[cfg(is_kernel)]
        {
            pin_init::stack_pin_init!(let list = crate::vm::page::VmPageDoublyLinkedList::new());
            for i in 0..count {
                let page_pa = pa + (i as u64) * super::constants::PAGE_SIZE;
                let page = Self::paddr_to_page(page_pa)
                    .expect("free_contiguous: invalid page physical address");
                // SAFETY: Caller guarantees every page in `[pa, pa + count * PAGE_SIZE)` is
                // uniquely owned, unlinked, and valid; `list` is stack-pinned and never moved.
                unsafe {
                    list.as_mut().push_back_raw(page.ptr.as_non_null());
                }
            }
            // SAFETY: Caller guarantees every page on `list` is a valid allocated PMM page
            // owned by us. `free_list` drains `list`, leaving it empty.
            unsafe {
                crate::vm::pmm::free_list(list);
            }
        }
        #[cfg(not(is_kernel))]
        {
            for i in 0..count {
                let page_pa = pa + (i as u64) * super::constants::PAGE_SIZE;
                let page = Self::paddr_to_page(page_pa)
                    .expect("free_contiguous: invalid page physical address");
                // SAFETY: Caller guarantees every page in `[pa, pa + count * PAGE_SIZE)` was
                // allocated by `alloc_contiguous`, is uniquely owned and unlinked, and has no live
                // CPU or hardware references.
                unsafe { Self::free_page(page) };
            }
        }
    }

    /// Looks up the [`SmmuPage`] corresponding to physical address `pa`.
    #[inline]
    pub fn paddr_to_page(pa: u64) -> Option<SmmuPage> {
        #[cfg(is_kernel)]
        {
            crate::vm::pmm::paddr_to_vm_page(crate::kernel::types::PAddr(pa as usize))
                .map(|ptr| SmmuPage { ptr })
        }
        #[cfg(not(is_kernel))]
        {
            let raw = host_env::paddr_to_vm_page(pa);
            // SAFETY: `host_env::paddr_to_vm_page` returns either null or a pointer to a live
            // `PageRec` descriptor owned by `host_env`.
            unsafe { SmmuPage::from_raw(raw) }
        }
    }

    /// Converts physical address `pa` to its virtual address in the kernel/mock physmap.
    #[inline]
    pub fn paddr_to_physmap(pa: u64) -> usize {
        #[cfg(is_kernel)]
        {
            crate::vm::physmap::paddr_to_physmap(crate::kernel::types::PAddr(pa as usize)).0
        }
        #[cfg(not(is_kernel))]
        {
            host_env::paddr_to_physmap(pa)
        }
    }

    /// Converts virtual address `vaddr` in the kernel/mock physmap back to its physical address.
    #[inline]
    pub fn physmap_to_paddr(vaddr: usize) -> u64 {
        #[cfg(is_kernel)]
        {
            u64::from(crate::vm::physmap::physmap_to_paddr(crate::kernel::types::VAddr(vaddr)))
        }
        #[cfg(not(is_kernel))]
        {
            host_env::physmap_to_paddr(vaddr)
        }
    }

    /// Cleans CPU data cache lines covering `[start, start + len)` to the Point of Coherency.
    ///
    /// On arm64 this ends with a `dsb sy` (`CleanDataCacheRange`), so it returns only once the
    /// cleaned stores are in memory. Callers rely on that where a later store, with no barrier
    /// of its own in between, makes the cleaned memory reachable by the SMMU; each such call
    /// site says so. An implementation without the barrier would need one added at those sites.
    ///
    /// # Safety
    /// `[start, start + len)` must be a mapped kernel virtual address range (in practice, the
    /// physmap address of a translation table page), or the mock physmap equivalent in host tests.
    #[inline]
    pub unsafe fn clean_dcache_range(start: usize, len: usize) {
        #[cfg(is_kernel)]
        {
            // SAFETY: Guaranteed by the caller.
            unsafe {
                crate::arch_rs::clean_dcache_range(start, len);
            }
        }
        #[cfg(not(is_kernel))]
        {
            host_env::clean_dcache_range(start, len);
        }
    }

    /// Discards the CPU's cached copy of `[start, start + len)` (no-op when `len == 0`), so that
    /// later loads observe what a non-coherent device has written to memory.
    ///
    /// # Safety
    /// If `len != 0`, the outward range aligned to the cache writeback granule (`CTR_EL0.CWG`, up
    /// to 2 KiB and at least `arm64_dcache_size`) covering `[start, start + len)` must be a valid
    /// mapped kernel virtual address range (or the mock physmap equivalent in host tests) without
    /// wrapping `usize`, and no concurrent or uncleaned CPU writes may share any cache line in
    /// that outward range (`dc ivac` discards dirty data). (`len == 0` is a no-op.)
    #[inline]
    pub unsafe fn invalidate_dcache_range(start: usize, len: usize) {
        #[cfg(is_kernel)]
        {
            // SAFETY: Guaranteed by the caller.
            unsafe {
                crate::arch_rs::invalidate_dcache_range(start, len);
            }
        }
        #[cfg(not(is_kernel))]
        {
            host_env::invalidate_dcache_range(start, len);
        }
    }

    /// Tells the host simulation hardware model about a store into memory which the SMMU
    /// hardware reads, before the store is made. Compiles to a zero-cost no-op in production
    /// kernel builds.
    ///
    /// This is the single observation point for such memory. Every store into a translation
    /// table (`vmsav8_64::write_pte` and `vmsav8_64::zero_table_page`) or an SMMUv3 STE, CD,
    /// L1 descriptor, or command-queue slot (`v3::structures::store_dw`) goes through it, so
    /// the model sees each one. `vaddr` is the physmap address the store is about to write.
    ///
    /// # Safety
    /// - For [`HwVisibleWrite::Descriptor`] and [`HwVisibleWrite::Structure`], `vaddr` is not
    ///   dereferenced, but on the host it must be an 8-byte-aligned address within an allocated
    ///   `host_env` page (panicking via `assert!` otherwise).
    /// - For [`HwVisibleWrite::TableZeroFill`], `[vaddr, vaddr + len)` must be an 8-byte-aligned
    ///   run of initialized 64-bit slots within a single live allocated 4 KiB page owned by the
    ///   calling thread's `host_env`, with no concurrent conflicting writes.
    #[inline]
    pub(crate) unsafe fn observe_hw_visible_write(vaddr: usize, write: HwVisibleWrite) {
        #[cfg(is_kernel)]
        {
            let _ = (vaddr, write);
        }
        #[cfg(not(is_kernel))]
        {
            match write {
                HwVisibleWrite::Descriptor { level, old_val, new_val } => {
                    host_env::on_pte_write(vaddr, old_val, new_val, level);
                }
                HwVisibleWrite::Structure { kind, old_val, new_val } => {
                    host_env::on_pte_write(vaddr, old_val, new_val, kind.level_code());
                }
                HwVisibleWrite::TableZeroFill { len } => {
                    // SAFETY: Caller guarantees `[vaddr, vaddr + len)` is an 8-byte-aligned run of
                    // initialized 64-bit slots within one live allocated `host_env` page with no
                    // concurrent conflicting writes.
                    unsafe {
                        host_env::on_table_zero(vaddr, len);
                    }
                }
            }
        }
    }

    /// Tells the host simulation hardware model what a `PageCache` is about to do with a
    /// translation table page (`None` for [`TableCacheEvent::Trim`]). Compiles to a zero-cost
    /// no-op in production kernel builds.
    ///
    /// A page kept in the cache is not freed, so the model would otherwise see nothing between a
    /// table being unlinked and, some unrelated unmap later, its page reaching the PMM. With
    /// this it can hold the driver to the order which makes the cache safe: nothing leaves the
    /// cache, to the PMM or for reuse, while a table retired to it still awaits its
    /// invalidation. `cache` says which cache, as any number which is the same each time: the
    /// rule is each cache's own, and two of them may be at work at once.
    #[inline]
    pub fn observe_table_cache(event: TableCacheEvent, page: Option<SmmuPage>, cache: usize) {
        #[cfg(is_kernel)]
        {
            let _ = (event, page, cache);
        }
        #[cfg(not(is_kernel))]
        {
            host_env::on_table_cache_event(event as u32, page.map_or(0, |p| p.paddr()), cache);
        }
    }

    /// Returns the exclusive upper physical address bound (`base + size`) across all registered
    /// system PMM RAM arenas (`0` if none).
    #[inline]
    pub fn max_ram_paddr_exclusive() -> u64 {
        #[cfg(is_kernel)]
        {
            let num_arenas = crate::vm::pmm::num_arenas();
            let mut max_end = 0u64;
            for i in 0..num_arenas {
                let mut arena =
                    core::mem::MaybeUninit::<crate::vm::pmm_arena::PmmArenaInfo>::uninit();
                let Ok([info]) =
                    crate::vm::pmm::get_arena_info(i, core::slice::from_mut(&mut arena))
                else {
                    return u64::MAX;
                };
                let end = u64::from(info.base).saturating_add(info.size as u64);
                if end > max_end {
                    max_end = end;
                }
            }
            max_end
        }
        #[cfg(not(is_kernel))]
        {
            host_env::max_ram_paddr_exclusive()
        }
    }

    /// Returns the physical address of the platform interrupt controller's 32-bit SPI set-pending
    /// MSI doorbell register (such as `GICD_SETSPI_NSR`), or `None` if unsupported.
    #[inline]
    pub fn msi_setspi_doorbell_paddr() -> Option<u64> {
        #[cfg(is_kernel)]
        {
            crate::pdev_interrupt::interrupt_get_msi_setspi_doorbell_paddr().map(|pa| pa.0 as u64)
        }
        #[cfg(not(is_kernel))]
        {
            host_env::msi_setspi_doorbell_paddr()
        }
    }

    /// Converts a peripheral physical address `paddr` to its mapped virtual address (`0` if
    /// unmapped).
    #[inline]
    pub fn periph_paddr_to_vaddr(paddr: u64) -> usize {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::periph_paddr_to_vaddr(crate::kernel::types::PAddr::from(paddr))
                .map_or(0, |v| v.0)
        }
        #[cfg(not(is_kernel))]
        {
            host_env::periph_paddr_to_vaddr(paddr)
        }
    }

    /// Converts a peripheral physical range `[paddr, paddr + len)` to its mapped virtual base
    /// address (`0` if `len == 0`, `paddr + len` wraps, or the entire range is not covered by a
    /// single peripheral mapping).
    #[inline]
    pub fn periph_paddr_range_to_vaddr(paddr: u64, len: usize) -> usize {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::periph_paddr_range_to_vaddr(
                crate::kernel::types::PAddr::from(paddr),
                len,
            )
            .map_or(0, |v| v.0)
        }
        #[cfg(not(is_kernel))]
        {
            host_env::periph_paddr_range_to_vaddr(paddr, len)
        }
    }

    /// Converts a peripheral virtual address `vaddr` back to its physical address (`0` if
    /// unmapped).
    #[inline]
    pub fn periph_vaddr_to_paddr(vaddr: usize) -> u64 {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::periph_vaddr_to_paddr(crate::kernel::types::VAddr(vaddr))
                .map_or(0, u64::from)
        }
        #[cfg(not(is_kernel))]
        {
            host_env::periph_vaddr_to_paddr(vaddr)
        }
    }

    /// Executes a full-system Device Memory Barrier (`dsb sy` on arm64). On the host it is
    /// recorded, so that a hardware model can require one; see
    /// [`SmmuEnv::host_unbarriered_hw_store`].
    #[inline]
    pub fn device_memory_barrier() {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::device_memory_barrier();
        }
        #[cfg(not(is_kernel))]
        {
            host_env::device_memory_barrier();
        }
    }

    /// Returns `true` if a store into hardware-visible memory, or a cache clean, has been made
    /// since the last [`SmmuEnv::device_memory_barrier`]. The barrier which ends a clean on arm64
    /// is not counted: see `host_env::device_memory_barrier`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub fn host_unbarriered_hw_store() -> bool {
        host_env::unbarriered_hw_store()
    }

    /// Hints to the processor that the caller is in a busy-wait spin loop.
    ///
    /// Issues the architectural spin-wait yield instruction (`yield` on aarch64, `pause` on
    /// x86_64) via `libarch::r#yield()` rather than `core::hint::spin_loop()`, which on aarch64
    /// emits an `isb` (a pipeline flush on every poll) and omits the compiler memory clobber.
    #[inline]
    pub fn yield_cpu() {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::r#yield();
        }
        #[cfg(not(is_kernel))]
        {
            libarch::r#yield();
        }
    }

    /// Reads a 32-bit register at `base + offset` in host test builds via `host_env`.
    ///
    /// # Safety
    /// Either `base + offset` must fall within a registered `host_env` MMIO frame, or it must be a
    /// valid, 4-byte-aligned address with exposed provenance for a volatile `u32` read.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_mmio_read32(base: usize, offset: u32) -> u32 {
        // SAFETY: Caller guarantees `base + offset` is in a registered `host_env` MMIO frame or is
        // a valid, 4-byte-aligned address with exposed provenance for a volatile `u32` read.
        unsafe { host_env::mmio_read32(base, offset) }
    }

    /// Writes a 32-bit register at `base + offset` in host test builds via `host_env`.
    ///
    /// # Safety
    /// Either `base + offset` must fall within a registered `host_env` MMIO frame, or it must be a
    /// valid, 4-byte-aligned address with exposed provenance for a volatile `u32` write.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_mmio_write32(base: usize, offset: u32, val: u32) {
        // SAFETY: Caller guarantees `base + offset` is in a registered `host_env` MMIO frame or is
        // a valid, 4-byte-aligned address with exposed provenance for a volatile `u32` write.
        unsafe {
            host_env::mmio_write32(base, offset, val);
        }
    }

    /// Reads a 64-bit register at `base + offset` in host test builds via `host_env`.
    ///
    /// # Safety
    /// Either `base + offset` must fall within a registered `host_env` MMIO frame, or it must be a
    /// valid, 8-byte-aligned address with exposed provenance for a volatile `u64` read.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_mmio_read64(base: usize, offset: u32) -> u64 {
        // SAFETY: Caller guarantees `base + offset` is in a registered `host_env` MMIO frame or is
        // a valid, 8-byte-aligned address with exposed provenance for a volatile `u64` read.
        unsafe { host_env::mmio_read64(base, offset) }
    }

    /// Writes a 64-bit register at `base + offset` in host test builds via `host_env`.
    ///
    /// # Safety
    /// Either `base + offset` must fall within a registered `host_env` MMIO frame, or it must be a
    /// valid, 8-byte-aligned address with exposed provenance for a volatile `u64` write.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_mmio_write64(base: usize, offset: u32, val: u64) {
        // SAFETY: Caller guarantees `base + offset` is in a registered `host_env` MMIO frame or is
        // a valid, 8-byte-aligned address with exposed provenance for a volatile `u64` write.
        unsafe {
            host_env::mmio_write64(base, offset, val);
        }
    }

    /// Returns the number of physical pages currently allocated from `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_allocated_page_count() -> usize {
        host_env::pmm_allocated_page_count()
    }

    /// Sets the maximum number of allocated physical pages allowed by `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_set_allocation_limit(limit: u64) {
        host_env::pmm_set_allocation_limit(limit);
    }

    /// Clears any physical page allocation limit on `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_clear_allocation_limit() {
        host_env::pmm_clear_allocation_limit();
    }

    /// Returns the current remaining physical page allocation limit on `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_get_allocation_limit() -> Option<u64> {
        host_env::pmm_get_allocation_limit()
    }

    /// Reads a 64-bit word from `host_env` PoC DRAM view at physical address `pa`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_read_poc_dram64(pa: u64) -> Option<u64> {
        host_env::pmm_read_poc_dram64(pa)
    }

    /// Reads an entire 4 KiB page from `host_env` PoC DRAM view at page-aligned physical address
    /// `page_pa`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_read_poc_dram_page(
        page_pa: u64,
    ) -> Option<[u64; super::constants::PAGE_SIZE_USIZE / 8]> {
        host_env::pmm_read_poc_dram_page(page_pa)
    }

    /// Writes a 64-bit word into the `host_env` PoC DRAM view at `pa`, as a device would.
    /// Returns `false` if `pa` is not 8-byte aligned or not in an allocated page.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_write_poc_dram64(pa: u64, val: u64) -> bool {
        host_env::pmm_write_poc_dram64(pa, val)
    }

    /// Compares the two views of the page at `page_pa`. See `host_env::pmm_first_view_mismatch`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_first_view_mismatch(page_pa: u64) -> Option<(usize, u64, u64)> {
        host_env::pmm_first_view_mismatch(page_pa)
    }

    /// Reads a 64-bit word from `host_env` CPU L1/L2 cache view at physical address `pa`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_pmm_read_cpu_cache64(pa: u64) -> Option<u64> {
        host_env::pmm_read_cpu_cache64(pa)
    }

    /// Registers a Rust MMIO callback handler in `host_env`.
    ///
    /// # Safety
    /// - `ctx` must remain pinned and valid for the callbacks until
    ///   [`SmmuEnv::host_unregister_mmio_handler`] is called.
    /// - `ctx`'s pointee must use interior mutability (`UnsafeCell`) and never coexist with a live
    ///   `&mut` reference while callbacks may run (including reentrantly during interrupt delivery
    ///   or deferred work, since `host_env` drops its `RefCell` borrow across callback
    ///   invocations).
    /// - Invoking `read32`, `write32`, `read64`, and `write64` with `ctx` and any in-bounds offset
    ///   must be sound and must not unwind across the `extern "C"` callback boundary.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_register_mmio_handler(
        mmio_phys_base: u64,
        mmio_size: u64,
        ctx: *mut c_void,
        read32: unsafe extern "C" fn(*mut c_void, u64) -> u32,
        write32: unsafe extern "C" fn(*mut c_void, u64, u32),
        read64: unsafe extern "C" fn(*mut c_void, u64) -> u64,
        write64: unsafe extern "C" fn(*mut c_void, u64, u64),
    ) {
        // SAFETY: Caller guarantees `ctx` and callback pointers remain valid while registered.
        unsafe {
            host_env::register_mmio_handler(
                mmio_phys_base,
                mmio_size,
                ctx,
                Some(read32),
                Some(write32),
                Some(read64),
                Some(write64),
            );
        }
    }

    /// Unregisters a Rust MMIO callback handler from `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_unregister_mmio_handler(mmio_phys_base: u64) {
        host_env::unregister_mmio_handler(mmio_phys_base);
    }

    /// Unregisters a Rust MMIO callback handler from `host_env` only if its registered context
    /// matches `ctx`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_unregister_mmio_handler_for_ctx(
        mmio_phys_base: u64,
        ctx: *mut core::ffi::c_void,
    ) {
        host_env::unregister_mmio_handler_for_ctx(mmio_phys_base, ctx);
    }

    /// Registers Rust observer callbacks on `host_env`.
    ///
    /// # Safety
    /// - `ctx` must remain pinned and valid for the callbacks until unregistered via
    ///   [`SmmuEnv::host_unregister_pmm_observers`] or
    ///   [`SmmuEnv::host_unregister_pmm_observers_for_ctx`].
    /// - `ctx`'s pointee must use interior mutability (`UnsafeCell`) and never coexist with a live
    ///   `&mut` reference while callbacks may run (including reentrantly during driver operations
    ///   or interrupt delivery, since `host_env` drops its `RefCell` borrow across callback
    ///   invocations).
    /// - Invoking `on_pte_write`, `on_cache_clean`, `on_page_free`, and `on_page_alloc` with `ctx`
    ///   and any valid `host_env` arguments must be sound and must not unwind across the
    ///   `extern "C"` callback boundary.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_register_pmm_observers(
        ctx: *mut c_void,
        on_pte_write: unsafe extern "C" fn(*mut c_void, u64, u32, u64, u64, u32),
        on_cache_clean: unsafe extern "C" fn(*mut c_void, u64, usize, usize),
        on_page_free: unsafe extern "C" fn(*mut c_void, u64),
        on_page_alloc: unsafe extern "C" fn(*mut c_void, u64),
    ) {
        // SAFETY: Caller guarantees `ctx` and callback pointers remain valid while registered.
        unsafe {
            host_env::register_pmm_observers(
                ctx,
                Some(on_pte_write),
                Some(on_cache_clean),
                Some(on_page_free),
                Some(on_page_alloc),
            );
        }
    }

    /// Adds an observer of the last pin of a page of a test VMO being released. See
    /// `host_env::set_unpin_observer`.
    ///
    /// # Safety
    /// As for [`SmmuEnv::host_register_pmm_observers`], which must have been called first.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_set_unpin_observer(
        on_page_unpinned: unsafe extern "C" fn(*mut c_void, u64),
    ) {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            host_env::set_unpin_observer(Some(on_page_unpinned));
        }
    }

    /// Adds an observer of [`SmmuEnv::observe_table_cache`], called with the event's code, the
    /// page's physical address (zero for a trim) and the cache.
    ///
    /// # Safety
    /// As for [`SmmuEnv::host_register_pmm_observers`], which must have been called first.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) unsafe fn host_set_table_cache_observer(
        on_table_cache: unsafe extern "C" fn(*mut c_void, u32, u64, usize),
    ) {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            host_env::set_table_cache_observer(Some(on_table_cache));
        }
    }

    /// Moves the host's monotonic clock forward by `ns`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_advance_clock(ns: i64) {
        host_env::advance_clock(ns);
    }

    /// Runs the work which [`SmmuWorker::schedule`] has queued, as the worker thread would.
    /// Interrupt delivery does this by itself; this is for work scheduled any other way.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_run_deferred_work() {
        host_env::run_deferred_work();
    }

    /// Runs a single queued [`SmmuWorker`] item without draining items scheduled during or after
    /// that turn, returning `true` if one ran.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_run_one_deferred_work() -> bool {
        host_env::run_one_deferred_work()
    }

    /// Unregisters observer callbacks on `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_unregister_pmm_observers() {
        host_env::unregister_pmm_observers();
    }

    /// Unregisters observer callbacks on `host_env` if registered with `ctx`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_unregister_pmm_observers_for_ctx(ctx: *const c_void) {
        host_env::unregister_pmm_observers_for_ctx(ctx);
    }

    /// Selects the active interrupt table slot (`0` or `1`) in `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_select_slot(slot: u32) {
        host_env::interrupt_mock_select_slot(slot);
    }

    /// Resets the active interrupt table slot in `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_reset() {
        host_env::interrupt_mock_reset();
    }

    /// Returns `true` if `vector` is currently masked in `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_is_masked(vector: u32) -> bool {
        host_env::interrupt_mock_is_masked(vector)
    }

    /// Sets or clears the simulated exclusive upper physical address bound of system PMM RAM in
    /// `host_env` (cleared automatically by `host_env::reset`).
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_set_max_ram_paddr_exclusive(limit: Option<u64>) {
        host_env::set_max_ram_paddr_exclusive(limit);
    }

    /// Sets or clears the simulated 32-bit SPI set-pending MSI doorbell physical address in
    /// `host_env` (cleared automatically by `host_env::reset`).
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_set_msi_setspi_doorbell_paddr(paddr: Option<u64>) {
        host_env::set_msi_setspi_doorbell_paddr(paddr);
    }

    /// Makes `host_env` refuse to configure an interrupt with a polarity other than high, as
    /// Zircon's GICv3 driver does, or stops it doing so.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_reject_low_polarity(reject: bool) {
        host_env::interrupt_mock_reject_low_polarity(reject);
    }

    /// Makes the next `count` unmasks of any interrupt fail in `host_env`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_fail_unmasks(count: u32) {
        host_env::interrupt_mock_fail_unmasks(count);
    }

    /// Triggers `vector` in `host_env` and runs any deferred work scheduled, returning `true` if a
    /// handler ran.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_trigger(vector: u32) -> bool {
        host_env::interrupt_mock_trigger(vector)
    }

    /// As [`SmmuEnv::host_interrupt_mock_trigger`], when `vector` is unmasked, leaving what the
    /// handler handed to a thread for [`SmmuEnv::host_run_deferred_work`].
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_trigger_handler(vector: u32) -> bool {
        host_env::interrupt_mock_trigger_handler(vector)
    }

    /// Returns whether an interrupt handler is registered on `vector` in `host_env` (regardless of
    /// mask state).
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_has_handler(vector: u32) -> bool {
        host_env::interrupt_mock_has_handler(vector)
    }

    /// Triggers only the interrupt handler of `vector` in `host_env` regardless of mask state,
    /// without draining deferred work.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_interrupt_mock_force_trigger_handler(vector: u32) -> bool {
        host_env::interrupt_mock_force_trigger_handler(vector)
    }

    /// Has `action` run when the driver next reaches `point` (after passing it `skip` times):
    /// see `host_env`, "Test hooks".
    #[cfg(not(is_kernel))]
    pub(crate) fn host_add_test_hook(
        point: host_env::TestPoint,
        skip: u32,
        what: &'static str,
        action: std::boxed::Box<dyn FnOnce()>,
    ) {
        host_env::add_test_hook(point, skip, what, action);
    }

    /// Returns how many test hooks have not run.
    #[cfg(not(is_kernel))]
    pub(crate) fn host_pending_test_hooks() -> usize {
        host_env::pending_test_hooks()
    }

    /// Forgets every test hook which has not run.
    #[cfg(not(is_kernel))]
    pub(crate) fn host_clear_test_hooks() {
        host_env::clear_test_hooks();
    }

    /// A named point in the driver at which a host test can have something run, as another
    /// thread might at that moment (`host_env::add_test_hook`). Nothing at all in the kernel.
    ///
    /// These exist where a test needs to act between two steps of the driver which have no
    /// register access, allocation or sleep between them for it to act at instead. Each name is
    /// used by the tests: do not move or remove one without looking for it there.
    #[inline(always)]
    pub fn test_point(name: &'static str) {
        #[cfg(is_kernel)]
        let _ = name;
        #[cfg(not(is_kernel))]
        host_env::at_test_point(host_env::TestPoint::Named(name));
    }

    /// Sets the `arm_smmu_mode` boot option string in host test builds.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_set_boot_option_mode(mode: &str) {
        // SAFETY: `mode` is a valid byte slice for the duration of the call.
        unsafe {
            host_env::set_boot_option_mode(mode.as_ptr(), mode.len());
        }
    }

    /// Asserts that the caller may block: in host tests, it holds no spinlock and is not an
    /// interrupt handler; in kernel debug builds, interrupts are enabled and blocking is allowed.
    #[inline]
    pub(crate) fn assert_may_block(what: &str) {
        #[cfg(is_kernel)]
        {
            let _ = what;
            debug_assert!(
                !crate::arch_rs::ints_disabled() && !crate::arch_rs::blocking_disallowed(),
                "blocking operation ({what}) called with interrupts disabled or blocking disallowed"
            );
        }
        #[cfg(not(is_kernel))]
        {
            host_env::assert_may_block(what);
        }
    }

    /// Returns the monotonic time in nanoseconds.
    ///
    /// On the host this is a clock which only the caller moves: it advances a little each time
    /// it is read and by `delay_ns` for each [`SmmuEnv::poll_backoff`] (or a millisecond for
    /// [`SmmuEnv::host_yield_thread`]), so that a wait which times out does so at once and the
    /// same way every time.
    #[inline]
    pub(crate) fn monotonic_ns() -> i64 {
        #[cfg(is_kernel)]
        {
            crate::platform_rs::timer::current_mono_time().0
        }
        #[cfg(not(is_kernel))]
        {
            host_env::monotonic_ns()
        }
    }

    /// Returns the boot time in nanoseconds.
    ///
    /// Unlike [`Self::monotonic_ns`], boot time never pauses during suspend and never spins on a
    /// `ZX_TIME_INFINITE_PAST` monotonic-modifier transition, so it is safe in halt/panic contexts.
    #[inline]
    pub(crate) fn boot_ns() -> i64 {
        #[cfg(is_kernel)]
        {
            crate::platform_rs::timer::current_boot_time().0
        }
        #[cfg(not(is_kernel))]
        {
            host_env::monotonic_ns()
        }
    }

    /// Returns the current CPU number (or a stable per-thread ID in host tests).
    #[inline]
    pub(crate) fn curr_cpu_num() -> u32 {
        #[cfg(is_kernel)]
        {
            crate::arch_rs::arch_curr_cpu_num()
        }
        #[cfg(not(is_kernel))]
        {
            host_env::curr_cpu_num()
        }
    }

    /// Sleeps for `delay_ns` nanoseconds during a bounded hardware poll backoff (`poll_until`).
    /// Must not be called with a spinlock held or from an interrupt handler.
    #[inline]
    pub(crate) fn poll_backoff(delay_ns: i64) {
        debug_assert!(delay_ns > 0);
        #[cfg(is_kernel)]
        {
            let _ = crate::kernel::thread::sleep_relative(crate::platform_rs::timer::DurationMono(
                delay_ns,
            ));
        }
        #[cfg(not(is_kernel))]
        {
            host_env::poll_backoff(delay_ns);
        }
    }

    /// Gives up the rest of the calling thread's time slice in host test schedules. Must not be
    /// called with a spinlock held or from an interrupt handler.
    #[cfg(not(is_kernel))]
    #[inline]
    pub(crate) fn host_yield_thread() {
        host_env::yield_thread();
    }

    /// Queries `BootOptions::get().arm64_smmu_mode` (or the host test `arm_smmu_mode` setting) and
    /// parses the mode for `base_addr`, falling back to [`ArmSmmuMode::Disabled`] if the boot
    /// option string is invalid.
    pub fn boot_option_smmu_mode(base_addr: Option<u64>) -> ArmSmmuMode {
        #[cfg(is_kernel)]
        {
            boot_options::BootOptions::get()
                .arm64_smmu_mode
                .to_str()
                .ok()
                .and_then(|mode| get_smmu_mode(mode, base_addr))
                .unwrap_or(ArmSmmuMode::Disabled)
        }
        #[cfg(not(is_kernel))]
        {
            let mut buf = [0u8; 256];
            // SAFETY: `buf` is a valid stack buffer of length `buf.len()`.
            let len = unsafe { host_env::get_boot_option_mode(buf.as_mut_ptr(), buf.len()) };
            get_smmu_mode_bytes(&buf[..len], base_addr).unwrap_or(ArmSmmuMode::Disabled)
        }
    }

    /// Adds `[base, base + size)` of resource `kind` to the root resource filter deny list.
    #[inline]
    pub fn root_resource_filter_add_deny_region(base: u64, size: usize, kind: u32) {
        #[cfg(is_kernel)]
        {
            crate::root_resource_filter::root_resource_filter_add_deny_region(
                base as usize,
                size,
                kind,
            );
        }
        #[cfg(not(is_kernel))]
        {
            host_env::root_resource_filter_add_deny_region(base, size, kind);
        }
    }

    /// Configures interrupt `vector` with `trigger_mode` and `polarity`.
    #[inline]
    pub fn configure_interrupt(
        vector: u32,
        trigger_mode: InterruptTriggerMode,
        polarity: InterruptPolarity,
    ) -> Result<(), Status> {
        #[cfg(is_kernel)]
        {
            // SAFETY: `vector` is validated by the interrupt controller and global interrupt ops
            // are initialized before SMMU driver init.
            unsafe {
                crate::pdev_interrupt::configure_interrupt(
                    crate::dev_interrupt::InterruptVector(vector),
                    trigger_mode,
                    polarity,
                )
            }
        }
        #[cfg(not(is_kernel))]
        {
            let status =
                host_env::configure_interrupt(vector, trigger_mode as u32, polarity as u32);
            Status::ok(status)
        }
    }

    /// Masks interrupt `vector`.
    #[inline]
    pub fn mask_interrupt(vector: u32) -> Result<(), Status> {
        #[cfg(is_kernel)]
        {
            // SAFETY: The interrupt controller driver registers the global interrupt ops during
            // early platform init, before any SMMU instance is created. `vector` needs no
            // validation here: the controller driver checks it and returns an error for a vector
            // it does not handle.
            unsafe {
                crate::pdev_interrupt::mask_interrupt(crate::dev_interrupt::InterruptVector(vector))
            }
        }
        #[cfg(not(is_kernel))]
        {
            let status = host_env::mask_interrupt(vector);
            Status::ok(status)
        }
    }

    /// Unmasks interrupt `vector`.
    #[inline]
    pub fn unmask_interrupt(vector: u32) -> Result<(), Status> {
        #[cfg(is_kernel)]
        {
            // SAFETY: The interrupt controller driver registers the global interrupt ops during
            // early platform init, before any SMMU instance is created. `vector` needs no
            // validation here: the controller driver checks it and returns an error for a vector
            // it does not handle.
            unsafe {
                crate::pdev_interrupt::unmask_interrupt(crate::dev_interrupt::InterruptVector(
                    vector,
                ))
            }
        }
        #[cfg(not(is_kernel))]
        {
            let status = host_env::unmask_interrupt(vector);
            Status::ok(status)
        }
    }

    /// Registers `handler(cookie)` for interrupt `vector`.
    ///
    /// # Safety
    /// - `cookie` must remain valid for as long as the interrupt handler remains registered (until
    ///   [`SmmuEnv::unregister_int_handler`] completes).
    /// - On the host, registration applies to the currently active `host_env` IRQ slot (selected
    ///   via [`SmmuEnv::host_interrupt_mock_select_slot`]), and
    ///   [`SmmuEnv::unregister_int_handler`] must be called while that same IRQ slot is active.
    #[inline]
    pub unsafe fn register_int_handler(
        vector: u32,
        cookie: *mut c_void,
        handler: extern "C" fn(*mut c_void),
    ) -> Result<(), Status> {
        #[cfg(is_kernel)]
        {
            // SAFETY: Caller guarantees `cookie` remains valid while registered.
            unsafe {
                crate::pdev_interrupt::register_int_handler(
                    crate::dev_interrupt::InterruptVector(vector),
                    crate::dev_interrupt::InterruptHandler { cookie, r#fn: Some(handler) },
                )
            }
        }
        #[cfg(not(is_kernel))]
        {
            // SAFETY: Caller guarantees `cookie` remains valid while registered.
            let status = unsafe { host_env::register_int_handler(vector, cookie, Some(handler)) };
            Status::ok(status)
        }
    }

    /// Unregisters the interrupt handler for `vector`.
    #[inline]
    pub fn unregister_int_handler(vector: u32) -> Result<(), Status> {
        #[cfg(is_kernel)]
        {
            // SAFETY: The interrupt controller driver registers the global interrupt ops during
            // early platform init, before any SMMU instance is created. `vector` needs no
            // validation here: the controller driver checks it and returns an error for a vector
            // it does not handle.
            unsafe {
                crate::pdev_interrupt::register_int_handler(
                    crate::dev_interrupt::InterruptVector(vector),
                    crate::dev_interrupt::InterruptHandler::DEFAULT,
                )
            }
        }
        #[cfg(not(is_kernel))]
        {
            let status = host_env::unregister_int_handler(vector);
            Status::ok(status)
        }
    }

    /// Emits a fully rendered `DRIVER OOPS` `report` with a single console write in kernel builds,
    /// and suppresses it in host test builds so CI `tefmocheck` does not flag expected negative
    /// tests.
    ///
    /// `report` must start with [`DRIVER_OOPS_BANNER`] (or [`DRIVER_TEST_OOPS_BANNER`] for
    /// unit-test SMMU instances under `cfg(ktest)`). Callers render the entire report into a
    /// buffer first instead of using `dprintf!` directly: `dprintf!` issues a separate console
    /// write for every literal fragment and argument of its format string, which would allow a
    /// multi-line report to be interleaved with output from other CPUs.
    #[inline]
    pub fn print_driver_oops_report(report: &str) {
        #[cfg(ktest)]
        debug_assert!(
            report.starts_with(DRIVER_OOPS_BANNER) || report.starts_with(DRIVER_TEST_OOPS_BANNER)
        );
        #[cfg(not(ktest))]
        debug_assert!(report.starts_with(DRIVER_OOPS_BANNER));
        #[cfg(is_kernel)]
        {
            use core::fmt::Write as _;
            let _ = debug::dprintf::KernelConsoleWriter.write_str(report);
        }
        #[cfg(not(is_kernel))]
        {
            let _ = report;
        }
    }

    /// Logs a BTI quarantine warning for `bti_id` and `bti_name`.
    #[inline]
    pub fn print_quarantine_warning(
        bti_id: u64,
        bti_name: &[u8],
        reason: BtiPageLeakReason,
        total_leaked_pages: u64,
        total_leaked_vmos: usize,
    ) {
        #[cfg(is_kernel)]
        {
            crate::iommu::print_quarantine_warning(
                bti_id,
                bti_name,
                reason,
                total_leaked_pages,
                total_leaked_vmos,
            );
        }
        #[cfg(not(is_kernel))]
        {
            let mut name = [0u8; super::constants::ZX_MAX_NAME_LEN];
            let nul_len = bti_name.iter().position(|&b| b == 0).unwrap_or(bti_name.len());
            let copy_len = nul_len.min(super::constants::ZX_MAX_NAME_LEN - 1);
            name[..copy_len].copy_from_slice(&bti_name[..copy_len]);
            host_env::record_quarantine_warning(host_env::QuarantineWarning {
                bti_id,
                bti_name: name,
                reason,
                pages: total_leaked_pages,
                pmts: total_leaked_vmos,
            });
        }
    }
}

/// Owned `PinnedVmObject` wrapper used by [`super::super::v2::SmmuV2Bti`] and
/// [`super::super::v2::SmmuV2Pmt`].
///
/// In kernel builds (`cfg(is_kernel)`), this wraps [`crate::vm::pinned_vm_object::PinnedVmObject`]
/// directly without any C++ FFI round-trip. In standalone host test builds (`cfg(not(is_kernel))`),
/// it owns an optional boxed [`host_env::HostPinnedVmo`].
#[cfg_attr(is_kernel, repr(C))]
pub struct SmmuPinnedVmo {
    #[cfg(is_kernel)]
    inner: crate::vm::pinned_vm_object::PinnedVmObject,
    #[cfg(not(is_kernel))]
    inner: Option<std::boxed::Box<host_env::HostPinnedVmo>>,
}

#[cfg(is_kernel)]
zr::static_assert!(core::mem::size_of::<SmmuPinnedVmo>() == 24);
#[cfg(is_kernel)]
zr::static_assert!(core::mem::align_of::<SmmuPinnedVmo>() == 8);

impl SmmuPinnedVmo {
    /// Creates an empty (unpinned) `SmmuPinnedVmo`.
    #[must_use]
    #[inline]
    pub const fn empty() -> Self {
        #[cfg(is_kernel)]
        {
            Self { inner: crate::vm::pinned_vm_object::PinnedVmObject::new() }
        }
        #[cfg(not(is_kernel))]
        {
            Self { inner: None }
        }
    }

    /// Wraps a kernel [`crate::vm::pinned_vm_object::PinnedVmObject`] directly.
    #[cfg(is_kernel)]
    #[must_use]
    #[inline]
    pub const fn from_kernel_pinned_vmo(
        pinned_vmo: crate::vm::pinned_vm_object::PinnedVmObject,
    ) -> Self {
        Self { inner: pinned_vmo }
    }

    /// Returns `true` if this `SmmuPinnedVmo` holds a non-null `VmObject`.
    #[must_use]
    #[inline]
    pub fn has_vmo(&self) -> bool {
        #[cfg(is_kernel)]
        {
            self.inner.vmo().is_some()
        }
        #[cfg(not(is_kernel))]
        {
            self.inner.is_some()
        }
    }

    /// Resets this `SmmuPinnedVmo`, unpinning its pages and dropping its `VmObject` reference.
    #[inline]
    pub fn reset(&mut self) {
        #[cfg(is_kernel)]
        {
            self.inner = crate::vm::pinned_vm_object::PinnedVmObject::new();
        }
        #[cfg(not(is_kernel))]
        {
            self.inner = None;
        }
    }

    /// Takes ownership of the underlying `PinnedVmObject`, leaving `self` empty.
    #[must_use]
    #[inline]
    pub fn take(&mut self) -> Self {
        core::mem::take(self)
    }

    /// Constructs a contiguous host test `SmmuPinnedVmo` backed by `total_pages` at `base_pa` and
    /// pinned over `[pin_offset, pin_offset + pin_size)`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub fn new_contiguous_with_offset(
        base_pa: u64,
        total_pages: usize,
        pin_offset: u64,
        pin_size: u64,
    ) -> Self {
        Self {
            inner: Some(std::boxed::Box::new(host_env::HostPinnedVmo::new_contiguous(
                base_pa,
                total_pages,
                pin_offset,
                pin_size,
            ))),
        }
    }

    /// Constructs a discontiguous host test `SmmuPinnedVmo` backed by `page_paddrs` and pinned
    /// over `[pin_offset, pin_offset + pin_size)`.
    #[cfg(not(is_kernel))]
    #[inline]
    pub fn new_discontiguous_with_offset(
        page_paddrs: &[u64],
        pin_offset: u64,
        pin_size: u64,
    ) -> Self {
        Self {
            inner: Some(std::boxed::Box::new(host_env::HostPinnedVmo::new_discontiguous(
                page_paddrs,
                pin_offset,
                pin_size,
            ))),
        }
    }
}

impl Default for SmmuPinnedVmo {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl PinnedVmoSource for SmmuPinnedVmo {
    #[inline]
    fn offset(&self) -> u64 {
        #[cfg(is_kernel)]
        {
            self.inner.offset()
        }
        #[cfg(not(is_kernel))]
        {
            self.inner.as_deref().map_or(0, host_env::HostPinnedVmo::offset)
        }
    }

    #[inline]
    fn size(&self) -> u64 {
        #[cfg(is_kernel)]
        {
            self.inner.size()
        }
        #[cfg(not(is_kernel))]
        {
            self.inner.as_deref().map_or(0, host_env::HostPinnedVmo::size)
        }
    }

    #[inline]
    fn lookup_contiguous(&self, offset: u64, size: u64) -> Result<u64, Status> {
        #[cfg(is_kernel)]
        {
            PinnedVmoSource::lookup_contiguous(&self.inner, offset, size)
        }
        #[cfg(not(is_kernel))]
        {
            let vmo = self.inner.as_deref().ok_or(Status::INVALID_ARGS)?;
            vmo.lookup_contiguous(offset, size)
        }
    }
}

/// Trait abstracting a pinned VMO range for [`super::device_aspace::DeviceAspace::map`].
pub trait PinnedVmoSource {
    /// Returns the starting byte offset within the underlying VMO.
    fn offset(&self) -> u64;

    /// Returns the size in bytes of the pinned VMO range.
    fn size(&self) -> u64;

    /// Looks up the contiguous physical address for `[offset, offset + size)` in the VMO.
    fn lookup_contiguous(&self, offset: u64, size: u64) -> Result<u64, Status>;
}

#[cfg(is_kernel)]
impl PinnedVmoSource for crate::vm::pinned_vm_object::PinnedVmObject {
    #[inline]
    fn offset(&self) -> u64 {
        self.offset()
    }

    #[inline]
    fn size(&self) -> u64 {
        self.size()
    }

    #[inline]
    fn lookup_contiguous(&self, offset: u64, size: u64) -> Result<u64, Status> {
        let vmo = self.vmo().ok_or(Status::INVALID_ARGS)?;
        let pa = vmo.lookup_contiguous(offset, size)?;
        Ok(u64::from(pa))
    }
}
