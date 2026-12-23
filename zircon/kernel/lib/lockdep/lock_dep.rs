// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel lock dependency tracking runtime, diagnostics, and console commands.

mod lock_dep_ffi;

use crate::backtrace::Backtrace;
#[cfg(ktest)]
use crate::kernel::event::AutounsignalEvent;
use crate::kernel::percpu::PerCpu;
#[cfg(ktest)]
use crate::kernel::thread::Interruptible;
use crate::kernel::thread::{self, LOW_PRIORITY, Thread};
#[cfg(ktest)]
use crate::ksync_kernel::TrackedMutex;
use crate::platform_rs::timer::DurationMono;
#[cfg(ktest)]
use crate::platform_rs::timer::InstantMono;
use core::ffi::{CStr, c_void};
#[cfg(ktest)]
use core::pin::Pin;
use core::ptr;
#[cfg(ktest)]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicBool, Ordering};
use debug::kernel_oops;
use fbl::NameArray;
#[cfg(ktest)]
use init::LK_INIT_LEVEL_EARLIEST;
use init::{LK_INIT_LEVEL_THREADING, LkInitLevel};
use kprint::{kprint, kprintln};
#[cfg(ktest)]
use ksync::KMutex;
#[cfg(ktest)]
use lazy_init::{LazyInit, NoCheck};
use lock_dep_ffi::cpp_lockdep_thread_lock_state_init;
use lockdep::{LOCK_FLAGS_IRQ_SAFE, LockFlags};
#[cfg(ktest)]
use pin_init::pin_init;
use zr::OpaqueFacade;
#[cfg(ktest)]
use zx_status::Status;

const MAX_LOCK_DEPENDENCIES: usize = 193;

/// Atomic flag used to indicate that a loop detection pass needs to be performed.
///
/// `Release` swaps in [`system_trigger_loop_detection`] form a release sequence that pairs with
/// `Acquire` swaps in [`lock_dep_thread`] so all newly recorded edges from every triggering CPU
/// are visible to the loop detection pass.
static LOOP_DETECTION_GRAPH_IS_DIRTY: AtomicBool = AtomicBool::new(false);

/// Generation counter incremented whenever a test requests a synchronized loop detection pass.
#[cfg(ktest)]
static DETECTION_REQUESTED_GEN: AtomicU64 = AtomicU64::new(0);

/// Latest requested generation whose loop detection pass has completed.
#[cfg(ktest)]
static DETECTION_COMPLETED_GEN: AtomicU64 = AtomicU64::new(0);

/// Auto-unsignaling event to wake a waiter on completion of a requested loop detection pass.
///
/// [`DETECTION_COMPLETE_LOCK`] ensures at most one thread waits on this event at a time, and
/// `AutounsignalEvent` consumes any stale signal under its internal wait-queue lock before
/// rechecking [`DETECTION_COMPLETED_GEN`].
#[cfg(ktest)]
static DETECTION_COMPLETE_EVENT: LazyInit<AutounsignalEvent, NoCheck> = LazyInit::uninit();

/// Serializes callers of [`trigger_and_wait_for_loop_detection`] so at most one waiter uses
/// [`DETECTION_COMPLETE_EVENT`] at a time.
#[cfg(ktest)]
#[ksync::guarded]
struct DetectionCompleteLock {
    #[mutex]
    lock: KMutex<TrackedMutex>,
}

#[cfg(ktest)]
static DETECTION_COMPLETE_LOCK: LazyInit<DetectionCompleteLock, NoCheck> = LazyInit::uninit();

/// Opaque representation of C++ `lockdep::ValidatorLockClassState`.
#[repr(C, align(8))]
pub struct ValidatorLockClassState {
    _facade: OpaqueFacade,
}

impl ValidatorLockClassState {
    /// Returns the `ValidatorLockClassState` instance for the given lock class ID
    /// (`ValidatorLockClassState::Get(id)`).
    #[inline]
    pub fn get(id: &Self) -> &Self {
        id
    }

    /// Returns the name of this lock class (`ValidatorLockClassState::name()`).
    pub fn name(&self) -> &CStr {
        // SAFETY: `self` is a valid `ValidatorLockClassState` whose name is a static C string.
        unsafe { CStr::from_ptr(lock_dep_ffi::cpp_lockdep_state_name(self)) }
    }

    /// Returns the type name of the lock class for the given lock class ID
    /// (`ValidatorLockClassState::GetName(id)`).
    pub fn get_name(id: &Self) -> &CStr {
        Self::get(id).name()
    }

    /// Returns the root of the connected set containing `self`
    /// (`ValidatorLockClassState::connected_set()`).
    pub fn connected_set(&self) -> *const Self {
        // SAFETY: `self` is a valid `ValidatorLockClassState`; `OpaqueFacade` wraps `UnsafeCell`,
        // permitting interior mutation of the relaxed-atomic disjoint-set parent in `FindSet`.
        unsafe {
            lock_dep_ffi::cpp_lockdep_state_connected_set(ptr::from_ref(self).cast_mut())
                .cast_const()
        }
    }

    /// Returns an iterator over all registered `ValidatorLockClassState` instances
    /// (`ValidatorLockClassState::Iter()`).
    pub fn iter() -> impl Iterator<Item = &'static Self> {
        // SAFETY: `cpp_lockdep_iter_begin` returns the head of the static linked list of lock
        // classes (or null).
        let mut curr = unsafe { lock_dep_ffi::cpp_lockdep_iter_begin() };
        core::iter::from_fn(move || {
            let state = curr;
            if state.is_null() {
                None
            } else {
                // SAFETY: `state` is a valid node in the static linked list of lock classes.
                unsafe {
                    curr = lock_dep_ffi::cpp_lockdep_iter_next(state);
                    Some(&*state)
                }
            }
        })
    }

    /// Clears the dependency set of `self` and returns it to its own connected set
    /// (`ValidatorLockClassState::Reset()`).
    ///
    /// `Reset()` only performs relaxed atomic stores, and `LockDependencySet::Iterator` caches each
    /// slot on a single atomic load, so calling this concurrently with lock validation or loop
    /// detection is memory-safe. However, clearing `dependency_set_` concurrently with
    /// `AddLockClass()` can orphan wrap-around probe entries in the open-addressed table (causing
    /// missed lookups or duplicate entries until cleared again), and racing with loop detection can
    /// leave partial disjoint-set resets. Tests call this between test cases when no locks under
    /// test are held to discard the lock ordering they established.
    #[cfg(ktest)]
    pub fn reset(&self) {
        // SAFETY: `ValidatorLockClassState` is a zero-sized `!Freeze` opaque FFI handle via
        // `OpaqueFacade`, so `&Self` covers zero Rust-visible bytes and suppresses
        // `readonly`/`noalias` while C++ performs relaxed-atomic interior mutation on the live,
        // 8-byte-aligned `ValidatorLockClassState` backing object for this call.
        unsafe { lock_dep_ffi::cpp_lockdep_state_reset(ptr::from_ref(self).cast_mut()) };
    }

    /// Returns an iterator over the dependency set of `self`
    /// (`ValidatorLockClassState::dependency_set()`).
    pub fn dependency_set(&self) -> impl Iterator<Item = &'static Self> + '_ {
        // SAFETY: `self` is a valid `ValidatorLockClassState`.
        let set = unsafe { lock_dep_ffi::cpp_lockdep_state_dependency_set(self) };
        set.iter().filter_map(|entry| {
            let ptr = entry.load(Ordering::Relaxed);
            // SAFETY: Any non-null entry in `LockDependencySet` points to a valid `'static`
            // `ValidatorLockClassState`.
            unsafe { ptr.as_ref() }
        })
    }
}

/// Opaque representation of C++ `lockdep::AcquiredLockEntry`.
#[repr(C, align(8))]
pub struct AcquiredLockEntry {
    _facade: OpaqueFacade,
}

impl AcquiredLockEntry {
    /// Returns the lock class ID for this acquired lock entry (`AcquiredLockEntry::id()`).
    ///
    /// # Safety
    ///
    /// `self` must have a non-null lock class ID pointing to a valid [`ValidatorLockClassState`].
    pub unsafe fn id(&self) -> &ValidatorLockClassState {
        // SAFETY: `self` is a valid `AcquiredLockEntry`, and the caller guarantees its lock class
        // ID points to a valid `ValidatorLockClassState`.
        unsafe { lock_dep_ffi::cpp_lockdep_entry_id(self) }
    }

    /// Returns the external/address order recorded for this acquired lock entry
    /// (`AcquiredLockEntry::order()`).
    pub fn order(&self) -> usize {
        // SAFETY: `self` is a valid `AcquiredLockEntry`.
        unsafe { lock_dep_ffi::cpp_lockdep_entry_order(self) }
    }
}

/// Representation of C++ `lockdep::LockResult` (`enum class LockResult : uint8_t`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockResult(u8);

// LINT.IfChange(lock_result)
impl LockResult {
    /// The acquisition passed validation.
    pub const SUCCESS: Self = Self(0);
    /// Another lock of the same non-nestable class is already held.
    pub const ALREADY_ACQUIRED: Self = Self(1);
    /// The acquisition inverts a previously observed lock order.
    pub const OUT_OF_ORDER: Self = Self(2);
    /// A nestable lock was not acquired with a strictly greater order.
    pub const INVALID_NESTING: Self = Self(3);
    /// An irq-unsafe lock was acquired while holding an irq-safe lock.
    pub const INVALID_IRQ_SAFETY: Self = Self(4);
    /// The same lock instance is already held.
    pub const REENTRANCE: Self = Self(5);
    /// A lock is held where no locks may be held.
    pub const SHOULD_NOT_HOLD: Self = Self(6);
    /// A lock was acquired while holding a leaf lock.
    pub const ACQUIRE_AFTER_LEAF: Self = Self(7);
    /// The dependency set of a lock class is full.
    pub const MAX_LOCK_DEPENDENCIES: Self = Self(8);
    /// Internal result for a dependency set update that adds no new edge.
    pub const DEPENDENCY_EXISTS: Self = Self(9);
}
// LINT.ThenChange(//zircon/kernel/lib/lockdep/lock_dep_ffi.cc:lock_result)

impl LockResult {
    /// Returns a string representation of the given `LockResult` (`lockdep::ToString(result)`).
    pub fn to_cstr(self) -> &'static CStr {
        // SAFETY: `cpp_lockdep_result_to_string` returns a static NUL-terminated string literal
        // for every `u8` value.
        unsafe { CStr::from_ptr(lock_dep_ffi::cpp_lockdep_result_to_string(self)) }
    }
}

/// An opaque type representing the C++ `lockdep::ThreadLockState` class.
#[repr(transparent)]
pub struct ThreadLockState(zr::Opaque<[usize; 2]>);

impl ThreadLockState {
    /// Constructs a default `ThreadLockState` in place.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        // SAFETY: `cpp_lockdep_thread_lock_state_init` placement-constructs a valid
        // `lockdep::ThreadLockState` in place in the provided uninitialized slot.
        zr::pin_init_ffi!(cpp_lockdep_thread_lock_state_init)
    }

    /// Returns a raw mutable pointer to the underlying `ThreadLockState` storage.
    #[inline]
    const fn as_mut_ptr(&self) -> *mut Self {
        self.0.get().cast()
    }

    /// Returns the result of the most recent validated acquisition recorded in the
    /// `ThreadLockState` that `lock_flags` selects (`ThreadLockState::Get(lock_flags)` and
    /// `ThreadLockState::last_result()`).
    ///
    /// The current thread's state is selected unless `lock_flags` contains
    /// [`LOCK_FLAGS_IRQ_SAFE`], which selects the current CPU's state.
    ///
    /// # Safety
    ///
    /// - When `(lock_flags & LOCK_FLAGS_IRQ_SAFE) != 0`, the caller must run with the current
    ///   CPU's `PerCpu` pointer initialized and interrupts disabled, so that the per-CPU state is
    ///   initialized and is not concurrently modified by an interrupt handler or read after
    ///   migrating to another CPU.
    /// - Otherwise, the caller must run on a CPU with a valid, initialized current `Thread`.
    #[cfg(ktest)]
    pub unsafe fn current_last_result(lock_flags: LockFlags) -> LockResult {
        debug_assert!((lock_flags & LOCK_FLAGS_IRQ_SAFE) == 0 || crate::arch_rs::ints_disabled());
        // SAFETY: The caller upholds the exact conditional `PerCpu` / current-`Thread`
        // preconditions required by `system_get_thread_lock_state`.
        let state = unsafe { system_get_thread_lock_state(lock_flags) };
        // SAFETY: By `system_get_thread_lock_state`'s postcondition, `state` is a non-null,
        // `align_of::<ThreadLockState>()`-aligned pointer to the live, initialized
        // `ThreadLockState` of the current thread or CPU. For non-irq-safe flags,
        // `Thread::lock_state` is only modified by the current thread; for irq-safe flags,
        // interrupts are disabled so no local IRQ handler or CPU migration can concurrently
        // modify `PerCpu::lock_state`.
        unsafe { lock_dep_ffi::cpp_lockdep_thread_lock_state_last_result(state.cast_const()) }
    }
}

impl Drop for ThreadLockState {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self` holds an initialized C++ `lockdep::ThreadLockState` being destroyed
        // exactly once with exclusive access.
        unsafe { lock_dep_ffi::cpp_lockdep_thread_lock_state_destroy(self.as_mut_ptr()) };
    }
}

/// Loop detection thread. Traverses the lock dependency graph to find circular
/// lock dependencies.
extern "C" fn lock_dep_thread(_arg: *mut c_void) -> i32 {
    loop {
        // Check to see if our graph has been flagged as dirty once every 2 seconds.
        let _ = thread::sleep_relative(DurationMono::from_seconds(2));

        #[cfg(ktest)]
        let (requested_gen, completed_gen) = (
            // Ordering: `Acquire` pairs with `Release` in `trigger_and_wait_for_loop_detection` so
            // all lockdep edges added before the request happen-before this pass.
            DETECTION_REQUESTED_GEN.load(Ordering::Acquire),
            // Ordering: `Relaxed`, as only `lock_dep_thread` writes `DETECTION_COMPLETED_GEN`.
            DETECTION_COMPLETED_GEN.load(Ordering::Relaxed),
        );
        #[cfg(ktest)]
        let wait_requested = requested_gen > completed_gen;
        #[cfg(not(ktest))]
        let wait_requested = false;

        // Ordering: `Acquire` pairs with the `Release` swap release sequence in
        // `system_trigger_loop_detection`.
        if LOOP_DETECTION_GRAPH_IS_DIRTY.swap(false, Ordering::Acquire) || wait_requested {
            // SAFETY: Called solely from the single dedicated `lockdep` loop-detection thread
            // (spawned at `LK_INIT_LEVEL_THREADING`), satisfying `lockdep::LoopDetectionPass`'s
            // non-reentrancy requirement.
            unsafe {
                lock_dep_ffi::cpp_lockdep_loop_detection_pass();
            }
            #[cfg(ktest)]
            if wait_requested {
                // Ordering: `Release` publishes pass completion before signaling the event.
                DETECTION_COMPLETED_GEN.store(requested_gen, Ordering::Release);
                // SAFETY: `DETECTION_COMPLETE_EVENT` was initialized at `LK_INIT_LEVEL_EARLIEST`,
                // before `lock_dep_thread` was spawned at `LK_INIT_LEVEL_THREADING`.
                unsafe {
                    DETECTION_COMPLETE_EVENT.get_unchecked().signal();
                }
            }
        }
    }
}

#[cfg(ktest)]
fn lock_dep_event_init(_level: LkInitLevel) {
    // SAFETY: `LK_INIT_LEVEL_EARLIEST` runs once on CPU 0 in `lk_main` with interrupts disabled
    // before `bootstrap2`, kernel threads, or secondary CPUs exist.
    unsafe {
        let Ok(()) = Pin::static_ref(&DETECTION_COMPLETE_EVENT)
            .init_pin(AutounsignalEvent::init_unsignaled());
        let Ok(()) = Pin::static_ref(&DETECTION_COMPLETE_LOCK)
            .init_pin(pin_init!(DetectionCompleteLock { lock <- KMutex::init() }));
    }
}

#[cfg(ktest)]
init::lk_init_hook!(lockdep_event, lock_dep_event_init, LK_INIT_LEVEL_EARLIEST);

fn lock_dep_init(_level: LkInitLevel) {
    // SAFETY: `c"lockdep"` is a valid NUL-terminated C string, `lock_dep_thread` is safe to run on
    // a new kernel thread with a null argument, and `LK_INIT_LEVEL_THREADING` runs in blockable
    // thread context with no active `ChainLockTransaction` and before `t` can be started elsewhere.
    unsafe {
        let t = thread::create_with_priority(
            c"lockdep".as_ptr(),
            lock_dep_thread,
            ptr::null_mut(),
            LOW_PRIORITY,
        )
        .expect("failed to create lockdep thread");
        t.detach_and_resume().expect("failed to resume lockdep thread");
    }
}

init::lk_init_hook!(lockdep, lock_dep_init, LK_INIT_LEVEL_THREADING);

/// Triggers a loop detection pass and waits for it to complete, or times out.
///
/// This is exposed for tests. `LK_INIT_LEVEL_THREADING` (`lock_dep_init`) must have completed for
/// the loop-detection worker thread to exist and signal completion.
///
/// # Errors
///
/// Returns an error if waiting for the loop-detection pass times out or is interrupted:
///
/// - [`Status::TIMED_OUT`] if `deadline` expires before the pass completes.
/// - [`thread::ZX_ERR_INTERNAL_INTR_KILLED`] if the calling thread is signaled for kill while
///   waiting.
/// - [`thread::ZX_ERR_INTERNAL_INTR_RETRY`] (`Status::INTERRUPTED_RETRY`) if the calling thread
///   is suspended while waiting.
///
/// # Safety
///
/// The caller must run in a blockable thread context with no spinlocks held
/// (`num_spinlocks_held() == 0`) after `LK_INIT_LEVEL_EARLIEST` (`lock_dep_event_init`) and
/// threading initialization have completed.
///
/// # Panics
///
/// Panics if a `ChainLockTransaction` is active on the current CPU.
#[cfg(ktest)]
pub unsafe fn trigger_and_wait_for_loop_detection(deadline: InstantMono) -> Result<(), Status> {
    crate::kconcurrent::assert_no_transaction_active();
    // SAFETY: Caller guarantees `LK_INIT_LEVEL_EARLIEST` (`lock_dep_event_init`) and threading
    // initialization have completed, blocking is permitted, and no spinlocks are held.
    // `assert_no_transaction_active()` above verified no `ChainLockTransaction` is active on this
    // CPU, and `DETECTION_COMPLETE_LOCK` is private to this function and never re-entered while
    // held.
    ksync::lock!(let _guard = unsafe { DETECTION_COMPLETE_LOCK.get_unchecked() }.lock_lock());
    // Ordering: `Release` pairs with `Acquire` in `lock_dep_thread` so all lockdep edges added
    // before this call are visible to the pass that fulfills `target_gen`.
    let target_gen = DETECTION_REQUESTED_GEN.fetch_add(1, Ordering::Release) + 1;
    // SAFETY: Caller guarantees `LK_INIT_LEVEL_EARLIEST` (`lock_dep_event_init`) has completed.
    let event = unsafe { DETECTION_COMPLETE_EVENT.get_unchecked() };
    // Ordering: `Acquire` pairs with `Release` in `lock_dep_thread` when publishing completion.
    // `AutounsignalEvent` clears any stale signal under its wait-queue lock, so looping back to
    // recheck `DETECTION_COMPLETED_GEN` neither wakes prematurely from an in-flight pass nor loses
    // a wakeup.
    while DETECTION_COMPLETED_GEN.load(Ordering::Acquire) < target_gen {
        event.wait_deadline(deadline, Interruptible::Yes)?;
    }
    Ok(())
}

/// Prints a kernel oops when a normal lock order violation is detected
/// (`lockdep::SystemLockValidationError`).
///
/// # Safety
///
/// - `lock_entry` and `conflicting_entry` must have non-null lock class IDs pointing to valid
///   [`ValidatorLockClassState`] instances.
/// - The calling CPU must have a valid, initialized current `Thread`.
/// - `caller_frame` must either lie outside the calling thread's stack bounds (such as null) or be
///   a valid, aligned, initialized frame pointer on the calling thread's stack.
#[cold]
unsafe fn system_lock_validation_error(
    lock_entry: &AcquiredLockEntry,
    conflicting_entry: &AcquiredLockEntry,
    _state: &ThreadLockState,
    caller_address: *const c_void,
    caller_frame: *const c_void,
    result: LockResult,
) {
    // SAFETY: Caller guarantees the calling CPU has a valid, initialized current `Thread`.
    let current_thread = unsafe { &*thread::current_get() };

    let owner_name = NameArray::from_fill(|owner_name| current_thread.owner_name(owner_name));

    let pid = current_thread.pid();
    let tid = current_thread.tid();

    let thread_name = current_thread.name();
    kernel_oops!(
        "Lock validation failed for thread {:p} pid {:u} tid {:u} ({:s}:{:s}):\n",
        ptr::from_ref(current_thread),
        pid,
        tid,
        owner_name,
        thread_name,
    );
    kprintln!("Reason: {:s}", result.to_cstr());
    // SAFETY: Caller guarantees `lock_entry` and `conflicting_entry` have valid lock class IDs.
    let (bad_id, conflicting_id) = unsafe { (lock_entry.id(), conflicting_entry.id()) };
    kprintln!(
        "Bad lock: name={:s} order={:u}",
        ValidatorLockClassState::get_name(bad_id),
        lock_entry.order(),
    );
    kprintln!(
        "Conflict: name={:s} order={:u}",
        ValidatorLockClassState::get_name(conflicting_id),
        conflicting_entry.order(),
    );
    kprintln!("caller={:p} frame={:p}", caller_address, caller_frame);

    let mut bt = Backtrace::new();
    // SAFETY: Caller guarantees `caller_frame` is either outside stack bounds or a valid, aligned,
    // initialized frame pointer on the calling thread's stack.
    unsafe { thread::current_get_backtrace_with_fp(caller_frame.expose_provenance(), &mut bt) };
    bt.print();
    kprint!("\n");
}

/// Issues a kernel panic when a fatal lock order violation is detected
/// (`lockdep::SystemLockValidationFatal`).
///
/// # Safety
///
/// `lock_entry` must have a non-null lock class ID pointing to a valid
/// [`ValidatorLockClassState`].
#[cold]
unsafe fn system_lock_validation_fatal(
    lock_entry: &AcquiredLockEntry,
    _state: &ThreadLockState,
    caller_address: *const c_void,
    caller_frame: *const c_void,
    result: LockResult,
) -> ! {
    // SAFETY: Caller guarantees `lock_entry` has a valid lock class ID.
    let lock_id = unsafe { lock_entry.id() };
    panic!(
        "Fatal lock violation detected! name={}, reason={}, pc={:p}, stack frame={:p}",
        zr::from_utf8_lossy(ValidatorLockClassState::get_name(lock_id).to_bytes()),
        zr::from_utf8_lossy(result.to_cstr().to_bytes()),
        caller_address,
        caller_frame,
    );
}

/// Prints a kernel oops when a circular lock dependency is detected
/// (`lockdep::SystemCircularLockDependencyDetected`).
#[cold]
fn system_circular_lock_dependency_detected(connected_set_root: &ValidatorLockClassState) {
    kernel_oops!("Circular lock dependency detected:\n");

    for node in ValidatorLockClassState::iter() {
        if ptr::eq(node.connected_set(), connected_set_root) {
            for dependency_id in node.dependency_set() {
                let dependency = ValidatorLockClassState::get(dependency_id);
                if ptr::eq(dependency.connected_set(), connected_set_root) {
                    kprintln!("  {:s} -> {:s}", dependency.name(), node.name());
                }
            }
        }
    }

    kprint!("\n");
}

/// Returns a pointer to the [`ThreadLockState`] instance for the current thread when in thread
/// context or for the current CPU when in irq context (`lockdep::SystemGetThreadLockState`).
///
/// # Safety
///
/// - When `(lock_flags & LOCK_FLAGS_IRQ_SAFE) != 0`, the current CPU's `PerCpu` pointer must be
///   initialized.
/// - Otherwise, the calling CPU must have a valid, initialized current `Thread`.
///
/// When these preconditions are met, the returned pointer is non-null,
/// `align_of::<ThreadLockState>()`-aligned, and points to the live, initialized `ThreadLockState`
/// of the current CPU or thread (which is never accessed via `&mut ThreadLockState` while live).
#[inline]
unsafe fn system_get_thread_lock_state(lock_flags: LockFlags) -> *mut ThreadLockState {
    if (lock_flags & LOCK_FLAGS_IRQ_SAFE) != 0 {
        PerCpu::get_current().lock_state.as_mut_ptr()
    } else {
        // SAFETY: Caller guarantees the calling CPU has a valid, initialized current `Thread`.
        unsafe { Thread::lock_state_ptr(thread::current_get()) }
    }
}

/// Initializes an instance of [`ThreadLockState`] (`lockdep::SystemInitThreadLockState`).
#[inline]
pub fn system_init_thread_lock_state(_state: &ThreadLockState) {}

/// There is no explicit event based triggering mechanism for lockdep when used
/// in the kernel. The loop detection thread will simply poll the "dirty" flag
/// once every 2 seconds, clearing the flag and performing a check if the flag
/// is set.
#[inline]
fn system_trigger_loop_detection() {
    // Ordering: `Release` RMW preserves the release sequence across concurrent writers so the
    // `Acquire` swap in `lock_dep_thread` synchronizes with every prior edge insertion.
    let _ = LOOP_DETECTION_GRAPH_IS_DIRTY.swap(true, Ordering::Release);
}

#[cfg(console_enabled)]
mod console {
    use super::{ValidatorLockClassState, system_trigger_loop_detection};
    use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
    use core::ffi::c_int;
    use core::ptr;
    use kprint::kprintln;

    /// Dumps the state of the lock dependency graph.
    fn dump_lock_class_state() {
        kprintln!("Lock class states:");
        for state in ValidatorLockClassState::iter() {
            kprintln!("  {:s} {{", state.name());
            for id in state.dependency_set() {
                kprintln!("    {:s}", ValidatorLockClassState::get_name(id));
            }
            kprintln!("  }}");
        }
        kprintln!("\nConnected sets:");
        for state in ValidatorLockClassState::iter() {
            // Only handle root nodes in the outer loop. The nested loop will pick
            // up all of the child nodes under each parent node.
            if ptr::eq(state.connected_set(), state) {
                kprintln!("{{");
                for other_state in ValidatorLockClassState::iter() {
                    if ptr::eq(other_state.connected_set(), state) {
                        kprintln!("  {:s}", other_state.name());
                    }
                }
                kprintln!("}}");
            }
        }
    }

    /// Top-level lockdep command.
    ///
    /// # Safety
    ///
    /// `argv` must point to a valid array of at least `argc` [`CmdArgs`] elements, where
    /// `argc >= 1` and each element's `arg_str` is a valid null-terminated C string.
    unsafe extern "C" fn command_lock_dep(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
        if argc <= 0 || argv.is_null() {
            return -1;
        }
        // SAFETY: `argc > 0` and `argv` is non-null; caller guarantees `argv` is valid for `argc`
        // elements.
        let argv = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
        let usage = || -> c_int {
            kprintln!("{:s} dump              : dump lock classes", argv[0].as_str());
            kprintln!("{:s} loop              : trigger loop detection pass", argv[0].as_str());
            -1
        };
        if argc < 2 {
            kprintln!("Not enough arguments:");
            return usage();
        }

        if argv[1].as_str() == "dump" {
            dump_lock_class_state();
        } else if argv[1].as_str() == "loop" {
            kprintln!("Triggering loop detection pass:");
            system_trigger_loop_detection();
        } else {
            kprintln!("Unrecognized subcommand: '{:s}'", argv[1].as_str());
            return usage();
        }

        0
    }

    static_command!(
        CMD_LOCKDEP,
        c"lockdep".as_ptr(),
        c"kernel lock diagnostics".as_ptr(),
        command_lock_dep,
        CMD_AVAIL_NORMAL
    );
}

/// Unit tests for `lockdep` ktest hooks and loop-detection synchronization.
#[cfg(ktest)]
#[unittest::suite(name = "lockdep")]
mod tests {
    #[cfg(lock_dep_enabled_feature_level = "2")]
    use super::ValidatorLockClassState;
    use super::{LockResult, NameArray, ThreadLockState, trigger_and_wait_for_loop_detection};
    use crate::arch_rs::InterruptDisableGuard;
    use crate::ksync_kernel::{TrackedMutex, TrackedSpinlock};
    use crate::platform_rs::timer::InstantMono;
    #[cfg(lock_dep_enabled_feature_level = "2")]
    use core::ptr;
    use ksync::KMutex;
    use lockdep::{LOCK_FLAGS_IRQ_SAFE, LOCK_FLAGS_NONE};
    use pin_init::{pin_init, stack_pin_init};
    #[cfg(lock_dep_enabled_feature_level = "2")]
    use unittest::unwrap_some;
    use unittest::{assert_ok, expect_true};
    use zx_status::Status;

    #[ksync::guarded]
    struct TestLocks {
        #[mutex]
        outer: KMutex<TrackedMutex>,
        #[mutex]
        inner: KMutex<TrackedMutex>,
        #[mutex]
        irq_lock: KMutex<TrackedSpinlock>,
    }

    /// Verifies `LockResult` named constants, `Eq`, `Debug`, and `to_cstr`.
    #[test]
    fn lock_result_constants() {
        const ALL: [LockResult; 10] = [
            LockResult::SUCCESS,
            LockResult::ALREADY_ACQUIRED,
            LockResult::OUT_OF_ORDER,
            LockResult::INVALID_NESTING,
            LockResult::INVALID_IRQ_SAFETY,
            LockResult::REENTRANCE,
            LockResult::SHOULD_NOT_HOLD,
            LockResult::ACQUIRE_AFTER_LEAF,
            LockResult::MAX_LOCK_DEPENDENCIES,
            LockResult::DEPENDENCY_EXISTS,
        ];

        for (i, &res) in ALL.iter().enumerate() {
            expect_true!(ALL[i] == res);
            expect_true!(res.to_cstr() != c"Unknown");
            for &other in &ALL[i + 1..] {
                expect_true!(res != other);
            }
        }

        let formatted = NameArray::<32>::from_fmt(format_args!("{:?}", LockResult::SUCCESS));
        expect_true!(formatted.as_str() == Ok("LockResult(0)"));
    }

    /// Exercises ktest lockdep hooks and loop-detection waits.
    #[test]
    fn ktest_hooks_smoke() {
        stack_pin_init!(let locks = pin_init!(TestLocks {
            outer <- KMutex::init(),
            inner <- KMutex::init(),
            irq_lock <- KMutex::init(),
        }));
        let locks = locks.into_ref().get_ref();

        {
            ksync::lock!(let _outer = locks.lock_outer());
            ksync::lock!(let _inner = locks.lock_inner());
        }
        // SAFETY: Kernel unit tests run on a valid, initialized kernel thread.
        let thread_res = unsafe { ThreadLockState::current_last_result(LOCK_FLAGS_NONE) };
        expect_true!(thread_res == LockResult::SUCCESS);

        let cpu_res = {
            let _irqd = InterruptDisableGuard::new();
            {
                ksync::lock!(let _irq = locks.lock_irq_lock());
            }
            // SAFETY: `PerCpu` is initialized and `_irqd` disables interrupts for this call.
            unsafe { ThreadLockState::current_last_result(LOCK_FLAGS_IRQ_SAFE) }
        };
        expect_true!(cpu_res == LockResult::SUCCESS);

        #[cfg(lock_dep_enabled_feature_level = "2")]
        {
            let outer_id =
                unwrap_some!(locks.outer.raw_mutex().class_id(), "outer lock class_id missing")
                    .cast::<ValidatorLockClassState>();
            let inner_id =
                unwrap_some!(locks.inner.raw_mutex().class_id(), "inner lock class_id missing")
                    .cast::<ValidatorLockClassState>();

            let outer_state = unwrap_some!(
                ValidatorLockClassState::iter().find(|&s| ptr::eq(s, outer_id)),
                "outer lock class not registered"
            );
            let inner_state = unwrap_some!(
                ValidatorLockClassState::iter().find(|&s| ptr::eq(s, inner_id)),
                "inner lock class not registered"
            );

            // Acquiring `outer` then `inner` above recorded `outer` in `inner`'s dependency set.
            expect_true!(inner_state.dependency_set().any(|dep| ptr::eq(dep, outer_state)));

            inner_state.reset();
            outer_state.reset();
            expect_true!(inner_state.dependency_set().next().is_none());
            expect_true!(outer_state.dependency_set().next().is_none());
        }

        // Verify an already-expired deadline does not wedge subsequent loop-detection waits.
        // SAFETY: Kernel unit tests run in blockable thread context with no spinlocks held, after
        // `LK_INIT_LEVEL_EARLIEST` and threading initialization.
        let expired = unsafe { trigger_and_wait_for_loop_detection(InstantMono(0)) };
        expect_true!(expired == Ok(()) || expired == Err(Status::TIMED_OUT));

        // SAFETY: As above.
        assert_ok!(
            unsafe { trigger_and_wait_for_loop_detection(InstantMono::INFINITE) },
            "loop detection pass failed"
        );
    }
}
