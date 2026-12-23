// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::KernelHandle;
use super::dispatcher::{
    Dispatcher, DispatcherKind, DispatcherState, TypedDispatcher, allocate_exposed, free_exposed,
};
use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::platform_rs::timer::DurationMono;
use crate::stall::{EventReceiver, StallAggregator, StallObserver};
use core::marker::{PhantomData, PhantomPinned};
use core::mem::{ManuallyDrop, MaybeUninit};
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{Canary, HasRefCount, HasRefCountUpgradeable, Recyclable, RefPtr, UninitRecyclable};
use kalloc::AllocError;
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pin_init_from_closure, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_EVENT_RIGHTS, ZX_DEFAULT_SYSTEM_MEMORY_STALL_EVENT_RIGHTS, ZX_EVENT_SIGNALED,
    ZX_SYSTEM_MEMORY_STALL_FULL, ZX_SYSTEM_MEMORY_STALL_SOME, zx_duration_mono_t, zx_rights_t,
};

define_kcounter!(DISPATCHER_EVENT_CREATE_COUNT, "dispatcher.event.create", Sum);
define_kcounter!(DISPATCHER_EVENT_DESTROY_COUNT, "dispatcher.event.destroy", Sum);

#[guarded]
#[pin_data(PinnedDrop)]
pub struct EventDispatcherState {
    canary: Canary<{ fbl::magic(b"EVTD") }>,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl EventDispatcherState {
    #[inline]
    fn init() -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_EVENT_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            lock <- KMutex::init(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for EventDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_EVENT_DESTROY_COUNT.add(1);
    }
}

pub type EventDispatcher = TypedDispatcher<EventDispatcherState>;

// SAFETY: `EventDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_EVENT` (variant 0) in `define_dispatcher_kinds!` (`MemoryStallEventDispatcher`
// embeds `EventDispatcher` at offset 0), and `lock(&self)` consistently returns `&self.lock`, the
// single mutex exclusively guarding signal/observer state, without acquiring locks or blocking.
unsafe impl DispatcherState for EventDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Event;
    const IS_WAITABLE: bool = (ZX_DEFAULT_EVENT_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = EventDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn extra_user_signals(&self) -> zx_types::zx_signals_t {
        ZX_EVENT_SIGNALED
    }
}

impl EventDispatcher {
    /// Creates a new `EventDispatcher` and returns its kernel handle and rights.
    pub fn create() -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let disp = Self::alloc_with_state(0, |_, _| EventDispatcherState::init())?;
        Ok((KernelHandle::new(disp), ZX_DEFAULT_EVENT_RIGHTS))
    }

    /// Creates a memory stall watch event dispatcher.
    pub fn create_memory_stall(
        kind: u32,
        threshold: zx_duration_mono_t,
        window: zx_duration_mono_t,
    ) -> Result<(KernelHandle<EventDispatcher>, zx_rights_t), Status> {
        let stall = MemoryStallEventDispatcher::create(kind, threshold, window)?;
        // SAFETY: `MemoryStallEventDispatcher` is `#[repr(C, align(8))]` with `EventDispatcher`
        // at offset 0 (asserted below), shares the same `HasRefCount` and `Recyclable`
        // implementation (dispatching deletion on `DispatcherKind::MemoryStallEvent`), and is
        // `Send + Sync`.
        let event = unsafe { stall.cast::<EventDispatcher>() };
        Ok((KernelHandle::new(event), ZX_DEFAULT_SYSTEM_MEMORY_STALL_EVENT_RIGHTS))
    }
}

/// Concrete dispatcher for memory stall watch events, embedding [`EventDispatcher`] at offset 0.
#[pin_data(PinnedDrop)]
#[repr(C, align(8))]
pub(super) struct MemoryStallEventDispatcher {
    #[pin]
    event: EventDispatcher,
    #[pin]
    stall_state: ManuallyDrop<MemoryStallEventDispatcherState>,
}

zr::static_assert!(core::mem::offset_of!(MemoryStallEventDispatcher, event) == 0);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<MemoryStallEventDispatcher>;
};

#[pinned_drop]
impl PinnedDrop for MemoryStallEventDispatcher {
    fn drop(self: Pin<&mut Self>) {
        // Drop `stall_state` before `event` (`EventDispatcher` -> `Dispatcher`) so `stall_state`
        // is torn down before the base `EventDispatcher` and `Dispatcher` canary.
        // SAFETY: `stall_state` was initialized and is dropped exactly once here; `event` is
        // dropped automatically after `PinnedDrop::drop` returns.
        unsafe {
            ManuallyDrop::drop(self.project().stall_state.get_unchecked_mut());
        }
    }
}

impl core::ops::Deref for MemoryStallEventDispatcher {
    type Target = EventDispatcher;

    #[inline]
    fn deref(&self) -> &EventDispatcher {
        &self.event
    }
}

impl HasRefCount for MemoryStallEventDispatcher {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        self.event.ref_count()
    }
}

impl HasRefCountUpgradeable for MemoryStallEventDispatcher {}

// SAFETY: `MemoryStallEventDispatcher` embeds `Dispatcher` at offset 0; forwarding to
// `<Dispatcher as Recyclable>::recycle` defers destruction and dispatches to
// `MemoryStallEventDispatcher::destroy_deferred` via `DispatcherKind::MemoryStallEvent`.
unsafe impl Recyclable for MemoryStallEventDispatcher {
    /// # Safety
    ///
    /// Per [`Recyclable::recycle`], `ptr` must point to a uniquely owned (`refcount == 0`)
    /// `MemoryStallEventDispatcher` allocation whose reference count has reached zero.
    #[inline]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `ptr` points to a uniquely owned (`refcount == 0`) `MemoryStallEventDispatcher`
        // whose offset-0 `Dispatcher` carries `DispatcherKind::MemoryStallEvent`.
        unsafe {
            <Dispatcher as Recyclable>::recycle(ptr.cast::<Dispatcher>());
        }
    }
}

// SAFETY: `allocate_uninit` allocates via `allocate_exposed::<Self>()` and `recycle_uninit` frees
// the uninitialized `kalloc::Box<MaybeUninit<Self>>` if initialization fails before adoption.
unsafe impl UninitRecyclable for MemoryStallEventDispatcher {
    fn allocate_uninit() -> Result<NonNull<MaybeUninit<Self>>, AllocError> {
        allocate_exposed::<Self>()
    }

    /// # Safety
    ///
    /// Per [`UninitRecyclable::recycle_uninit`], `ptr` must have been returned by
    /// [`Self::allocate_uninit`] and never adopted.
    unsafe fn recycle_uninit(ptr: NonNull<MaybeUninit<Self>>) {
        // SAFETY: `ptr` came from `allocate_exposed::<Self>()` and was not adopted.
        drop(unsafe { kalloc::Box::from_non_null(ptr) });
    }
}

impl MemoryStallEventDispatcher {
    /// Returns a reference to this dispatcher's [`MemoryStallEventDispatcherState`].
    #[inline]
    fn stall_state(&self) -> &MemoryStallEventDispatcherState {
        &self.stall_state
    }

    /// Allocates, initializes, and registers a [`MemoryStallEventDispatcher`].
    fn create(
        kind: u32,
        threshold: zx_duration_mono_t,
        window: zx_duration_mono_t,
    ) -> Result<RefPtr<Self>, Status> {
        // Validate `kind` before allocating anything, so that there is nothing to clean up if it
        // is unrecognized.
        let kind = MemoryStallKind::from_raw(kind).ok_or(Status::INVALID_ARGS)?;

        // SAFETY: `RefPtr::pin_init` allocates via `allocate_exposed::<Self>()`, `event` is at
        // offset 0 of `MemoryStallEventDispatcher` (matching `DispatcherKind::MemoryStallEvent`),
        // and `stall_state` is initialized at `offset_of!(MemoryStallEventDispatcher, stall_state)`
        // inside that allocation.
        let init = unsafe {
            pin_init!(Self {
                event <- EventDispatcher::init_in_place(
                    DispatcherKind::MemoryStallEvent,
                    0,
                    |_, _| EventDispatcherState::init(),
                ),
                stall_state <- pin_init_from_closure(
                    move |slot: *mut ManuallyDrop<MemoryStallEventDispatcherState>| {
                        MemoryStallEventDispatcherState::init(kind).__pinned_init(slot.cast())
                    },
                ),
            })
        };
        let disp = RefPtr::pin_init(init).map_err(|_| Status::NO_MEMORY)?;

        let state = NonNull::from(disp.stall_state());
        // SAFETY: `state` is non-null, aligned, and points to `disp`'s pinned
        // `MemoryStallEventDispatcherState`. The observer is registered in the `StallAggregator`
        // list matching `kind` below, and `MemoryStallEventDispatcher::destroy_deferred`
        // unregisters and destroys the observer under `observers_lock` via `&Self` before
        // `free_exposed` drops `stall_state` or `event`.
        let observer = unsafe {
            StallObserver::create(
                DurationMono::from_nanos(threshold),
                DurationMono::from_nanos(window),
                state,
            )
        }?;

        let aggregator = StallAggregator::get();
        match kind {
            MemoryStallKind::Some => aggregator.add_observer_some(observer),
            MemoryStallKind::Full => aggregator.add_observer_full(observer),
        }

        Ok(disp)
    }

    /// Creates a concrete `RefPtr<MemoryStallEventDispatcher>` for kernel unit tests.
    #[cfg(ktest)]
    pub(super) fn alloc_for_test(
        kind: u32,
        threshold: zx_duration_mono_t,
        window: zx_duration_mono_t,
    ) -> Result<RefPtr<Self>, Status> {
        Self::create(kind, threshold, window)
    }

    /// Destroys and frees a [`MemoryStallEventDispatcher`] from [`Dispatcher::destroy_deferred`].
    ///
    /// Unregisters the [`StallObserver`] through a shared `&Self` before dropping and freeing
    /// storage so concurrent `StallAggregator` sampling callbacks cannot observe an active
    /// `&mut Self`.
    ///
    /// # Safety
    ///
    /// - `ptr` must be the offset-0 `Dispatcher` pointer of a uniquely owned (`refcount == 0`),
    ///   unqueued `MemoryStallEventDispatcher` allocated via `allocate_exposed`, and is consumed
    ///   by this call.
    /// - The calling CPU's current `Thread` pointer must be initialized (after
    ///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
    ///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
    ///   calling CPU, and holding no spinlocks, `ChainLockTransaction`, or locks conflicting with
    ///   `MemoryStallEventDispatcher` teardown (including `StallAggregator`'s observers lock).
    /// - Any `DeferredDeleteScope` installed on the calling thread must have no aliasing Rust
    ///   references (`&` or `&mut`).
    #[inline(never)]
    pub(super) unsafe fn destroy_deferred(ptr: NonNull<Dispatcher>) {
        let raw = NonNull::<Self>::with_exposed_provenance(ptr.addr());
        {
            // SAFETY: `raw` is a live, uniquely owned `MemoryStallEventDispatcher` at
            // `ref_count == 0` whose destruction has not yet formed `&mut Self`.
            let this = unsafe { raw.as_ref() };
            this.stall_state().unregister_observer();
        }
        // SAFETY: `unregister_observer()` removed the observer under `StallAggregator`'s lock so
        // no sampling thread can be in or start a callback on `raw`; `raw` was allocated via
        // `allocate_exposed::<Self>()`, and per `# Safety` the caller satisfies the
        // execution-context, lock, and unaliased-`DeferredDeleteScope` preconditions required by
        // `free_exposed`.
        unsafe { free_exposed(raw) };
    }
}

/// Which of the two aggregated stall times a `MemoryStallEventDispatcher` watches.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryStallKind {
    Some = ZX_SYSTEM_MEMORY_STALL_SOME,
    Full = ZX_SYSTEM_MEMORY_STALL_FULL,
}

impl MemoryStallKind {
    /// Returns the kind `raw` names, or `None` if it names neither.
    pub(crate) fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            ZX_SYSTEM_MEMORY_STALL_SOME => Some(Self::Some),
            ZX_SYSTEM_MEMORY_STALL_FULL => Some(Self::Full),
            _ => None,
        }
    }
}

/// The state of a [`MemoryStallEventDispatcher`].
///
/// There is a 1:1 correspondence between it and the `StallObserver` that decides whether we are
/// currently above or below the threshold; this is the receiver that observer notifies. The
/// observer itself is owned by the `StallAggregator` it is registered with.
///
/// # Invariants
///
/// Every initialized `MemoryStallEventDispatcherState` is embedded as the `stall_state` field
/// inside a live [`MemoryStallEventDispatcher`] allocation created via `allocate_exposed`.
#[pin_data]
pub struct MemoryStallEventDispatcherState {
    canary: Canary<{ fbl::magic(b"MSED") }>,

    /// The kind of memory stall that our observer has been registered to (used by
    /// `destroy_deferred` to unregister it).
    // Safety invariant: If an observer for `self` is registered with `StallAggregator`, it is
    // registered at most once and in the list (`some` or `full`) matching `kind`.
    kind: MemoryStallKind,

    #[pin]
    _pin: PhantomData<PhantomPinned>,
}

impl MemoryStallEventDispatcherState {
    /// Creates the state for a dispatcher watching `kind`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the returned initializer is used to initialize the `stall_state`
    /// field of a live [`MemoryStallEventDispatcher`] allocated via `allocate_exposed` whose base
    /// `EventDispatcher` outlives this state.
    unsafe fn init(kind: MemoryStallKind) -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self { canary: Canary::new(), kind, _pin: PhantomData })
    }

    /// Returns the dispatcher this state is embedded in.
    fn dispatcher(&self) -> &EventDispatcher {
        self.canary.assert();
        // `self` only grants provenance over `MemoryStallEventDispatcherState`; recover provenance
        // over the enclosing `MemoryStallEventDispatcher` allocation exposed by `allocate_exposed`.
        let ptr = core::ptr::with_exposed_provenance::<EventDispatcher>(
            core::ptr::from_ref(self)
                .addr()
                .wrapping_sub(core::mem::offset_of!(MemoryStallEventDispatcher, stall_state)),
        );
        // SAFETY: By the type invariant established in `MemoryStallEventDispatcherState::init`,
        // `self` only ever exists at `offset_of!(MemoryStallEventDispatcher, stall_state)` inside
        // a live `MemoryStallEventDispatcher` allocation whose provenance was exposed by
        // `allocate_exposed` and whose offset-0 `EventDispatcher` outlives `self`.
        unsafe { &*ptr }
    }

    /// Unregisters this state's [`StallObserver`] from [`StallAggregator`].
    fn unregister_observer(&self) {
        // Unregistering destroys the observer, and it happens with the aggregator's observer lock
        // held, which is what guarantees the sampling thread is not part way through one of our
        // callbacks.
        //
        // The result is discarded because not finding an observer is expected: creating one can
        // fail after the dispatcher has been allocated. Since a receiver identifies its observer
        // rather than holding a pointer to it, that case cannot be told apart from a bookkeeping
        // bug here.
        let aggregator = StallAggregator::get();
        match self.kind {
            MemoryStallKind::Some => {
                aggregator.remove_observer_some(self);
            }
            MemoryStallKind::Full => {
                aggregator.remove_observer_full(self);
            }
        }
    }
}

impl EventReceiver for MemoryStallEventDispatcherState {
    fn on_above_threshold(&self) {
        self.dispatcher().update_state(0, ZX_EVENT_SIGNALED);
    }

    fn on_below_threshold(&self) {
        self.dispatcher().update_state(ZX_EVENT_SIGNALED, 0);
    }
}
