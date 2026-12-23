// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::ksync_kernel::{TrackedCriticalMutex, TrackedSpinlock};
use affine::Round;
use core::cell::UnsafeCell;
use core::convert::Infallible;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{Canary, RefPtr};
use ksync::{KMutex, guarded, lock};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_INTERRUPT_RIGHTS, ZX_INTERRUPT_VIRTUAL, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED,
    zx_info_interrupt_t, zx_instant_boot_t, zx_koid_t, zx_rights_t, zx_time_t,
};

use super::dispatcher::{
    Dispatcher, DispatcherKind, DispatcherState, TypedDispatcher, free_exposed,
};
use super::interrupt_event_dispatcher::InterruptEventDispatcher;
use super::msi_interrupt_dispatcher::MsiInterruptDispatcher;
use super::port_dispatcher::{PortDispatcher, PortInterruptPacket};
use super::thread_dispatcher::{AutoBlocked, Blocked};
use super::virtual_interrupt_dispatcher::VirtualInterruptDispatcher;
use crate::counters::define_kcounter;
use crate::kernel::deadline::Deadline;
use crate::kernel::event::AutounsignalEvent;
use crate::kernel::thread::AutoPreemptDisabler;
use crate::platform_rs::timer::{
    CurrentTicksObservation, current_boot_time, timer_current_mono_and_boot_ticks,
    timer_get_ticks_to_time_ratio,
};
use crate::wake_vector::{AckBehavior, Diagnostics, WakeEvent};

define_kcounter!(DISPATCHER_INTERRUPT_CREATE_COUNT, "dispatcher.interrupt.create", Sum);
define_kcounter!(DISPATCHER_INTERRUPT_DESTROY_COUNT, "dispatcher.interrupt.destroy", Sum);

const DEFAULT_RIGHTS: zx_rights_t = ZX_DEFAULT_INTERRUPT_RIGHTS;

/// The interrupt is virtual.
pub const INTERRUPT_VIRTUAL: u32 = 1 << 0;
/// The interrupt should be unmasked before waiting on the event.
pub const INTERRUPT_UNMASK_PREWAIT: u32 = 1 << 1;
/// The interrupt should be masked following waiting.
pub const INTERRUPT_MASK_POSTWAIT: u32 = 1 << 4;
/// The interrupt may wake the system from suspend.
pub const INTERRUPT_WAKE_VECTOR: u32 = 1 << 5;
/// Allow kernel tests to call `ack()` without binding to a port.
pub const INTERRUPT_ALLOW_ACK_WITHOUT_PORT_FOR_TEST: u32 = 1 << 6;
/// The interrupt should use monotonic timestamps instead of the default,
/// which is boot timestamps.
pub const INTERRUPT_TIMESTAMP_MONO: u32 = 1 << 7;

/// Internal state of an [`InterruptDispatcher`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptState {
    /// A thread is blocked waiting for the interrupt.
    Waiting = 0,
    /// The interrupt dispatcher has been destroyed.
    Destroyed = 1,
    /// The interrupt has been triggered and is pending delivery.
    Triggered = 2,
    /// The interrupt has been delivered and is waiting for an acknowledgment.
    NeedAck = 3,
    /// The interrupt is idle.
    Idle = 4,
}

/// Post-acknowledgment state of an [`InterruptDispatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostAckState {
    /// The interrupt was acked, and there was no other interrupt pending afterwards.
    FullyAcked,
    /// The interrupt was acked, but immediately re-triggered due to a pending irq.
    Retriggered,
}

/// Zero-sized token guarded by `InterruptDispatcherState::spinlock` to prove at compile time that
/// `trigger` and `acknowledge` on the embedded [`WakeEvent`] are serialized without forming
/// `&mut WakeEvent` (since [`WakeEvent`] may be concurrently read from `GLOBAL_LIST` /
/// `PENDING_LIST`).
struct WakeEventToken;

impl WakeEventToken {
    /// # Safety
    ///
    /// `wake_event` must belong to the same [`InterruptDispatcherState`] as `self`, and that
    /// dispatcher must have `is_wake_vector() == true` (so `wake_event` was initialized in
    /// [`InterruptDispatcher::create_raw`] and remains initialized until
    /// [`InterruptDispatcher::teardown`] runs at `ref_count == 0`).
    #[inline]
    unsafe fn trigger(&mut self, wake_event: &WakeEvent, timestamp: zx_instant_boot_t) {
        // SAFETY: `&mut self` (guarded by `InterruptDispatcherState::spinlock`) serializes all
        // `trigger` and `acknowledge` calls on the owning dispatcher's `wake_event`, and the
        // caller guarantees `wake_event` belongs to that live wake-vector dispatcher (so
        // `wake_event` is initialized and `teardown` cannot run while a reference to the
        // dispatcher is live).
        let _ = unsafe { wake_event.trigger(timestamp) };
    }

    /// # Safety
    ///
    /// `wake_event` must belong to the same [`InterruptDispatcherState`] as `self`, and that
    /// dispatcher must have `is_wake_vector() == true` (so `wake_event` was initialized in
    /// [`InterruptDispatcher::create_raw`] and remains initialized until
    /// [`InterruptDispatcher::teardown`] runs at `ref_count == 0`).
    #[inline]
    unsafe fn acknowledge(&mut self, wake_event: &WakeEvent, behavior: AckBehavior) {
        // SAFETY: `&mut self` (guarded by `InterruptDispatcherState::spinlock`) serializes all
        // `trigger` and `acknowledge` calls on the owning dispatcher's `wake_event`, and the
        // caller guarantees `wake_event` belongs to that live wake-vector dispatcher (so
        // `wake_event` is initialized and `teardown` cannot run while a reference to the
        // dispatcher is live).
        unsafe { wake_event.acknowledge(behavior) };
    }
}

/// Concrete interrupt dispatcher variant stored inside [`InterruptDispatcherState`].
pub enum InterruptKind {
    /// Virtual interrupt dispatcher.
    Virtual(VirtualInterruptDispatcher),
    /// Hardware interrupt event dispatcher.
    Event(InterruptEventDispatcher),
    /// MSI / MSI-X interrupt dispatcher.
    Msi(MsiInterruptDispatcher),
}

zr::static_assert_size_and_align!(InterruptKind, 48, 8);

impl InterruptKind {
    #[inline]
    fn fill_diagnostics(&self, koid: zx_koid_t, diagnostics: &mut Diagnostics) {
        match self {
            Self::Virtual(v) => v.fill_diagnostics(koid, diagnostics),
            Self::Event(ev) => ev.fill_diagnostics(diagnostics),
            Self::Msi(msi) => msi.fill_diagnostics(diagnostics),
        }
    }

    #[inline]
    fn mask_interrupt(&self) {
        match self {
            Self::Virtual(_) => {}
            Self::Event(ev) => ev.mask_interrupt(),
            Self::Msi(msi) => msi.mask_interrupt(),
        }
    }

    #[inline]
    fn unmask_interrupt(&self) {
        match self {
            Self::Virtual(_) => {}
            Self::Event(ev) => ev.unmask_interrupt(),
            Self::Msi(msi) => msi.unmask_interrupt(),
        }
    }

    #[inline]
    fn deactivate_interrupt(&self) {
        match self {
            Self::Virtual(_) | Self::Msi(_) => {}
            Self::Event(ev) => ev.deactivate_interrupt(),
        }
    }

    #[inline]
    fn unregister_interrupt_handler(&self) {
        match self {
            Self::Virtual(_) => {}
            Self::Event(ev) => ev.unregister_interrupt_handler(),
            Self::Msi(msi) => msi.unregister_interrupt_handler(),
        }
    }
}

/// Internal state of [`InterruptDispatcher`].
#[guarded]
#[pin_data(PinnedDrop)]
pub struct InterruptDispatcherState {
    canary: Canary<{ fbl::magic(b"INTD") }>,
    flags: u32,
    options: u32,

    // Current state of the interrupt object
    #[guarded_by(spinlock)]
    state: InterruptState,

    #[guarded_by(spinlock)]
    wake_event_token: WakeEventToken,

    #[pin]
    event: AutounsignalEvent,

    kind: UnsafeCell<MaybeUninit<InterruptKind>>,

    #[pin]
    wake_event: WakeEvent,

    #[guarded_by(spinlock)]
    timestamp: zx_time_t,

    #[pin]
    port_packet: PortInterruptPacket,

    #[guarded_by(spinlock)]
    port_dispatcher: Option<RefPtr<PortDispatcher>>,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,

    // Controls the access to Interrupt properties
    #[mutex]
    spinlock: KMutex<TrackedSpinlock>,
}

#[pinned_drop]
impl PinnedDrop for InterruptDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        // By the time the state is dropped, `InterruptDispatcher::teardown` has already dropped
        // `kind` and unlinked `wake_event` from the global and pending wake-vector lists, so
        // nothing else can reach this state any more.
        DISPATCHER_INTERRUPT_DESTROY_COUNT.add(1);
    }
}

// SAFETY: `InterruptDispatcherState` synchronizes all mutable fields via `lock`, `spinlock`, and
// `WakeEvent`'s internal list locks.
unsafe impl Send for InterruptDispatcherState {}
// SAFETY: Shared references are synchronized via `lock`, `spinlock`, and `WakeEvent`'s internal
// list locks.
unsafe impl Sync for InterruptDispatcherState {}

impl InterruptDispatcherState {
    /// Creates a pin-initializer for `InterruptDispatcherState`.
    #[inline]
    fn init(flags: u32, options: u32) -> impl PinInit<Self, Infallible> {
        DISPATCHER_INTERRUPT_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            flags,
            options,
            state: InterruptState::Idle.into(),
            wake_event_token: WakeEventToken.into(),
            event <- AutounsignalEvent::init(false),
            kind: UnsafeCell::new(MaybeUninit::uninit()),
            wake_event <- WakeEvent::init(),
            timestamp: 0.into(),
            port_packet <- PortInterruptPacket::init(),
            port_dispatcher: None.into(),
            lock <- KMutex::init(),
            spinlock <- KMutex::init(),
        })
    }

    /// Returns `true` if this interrupt is a virtual interrupt.
    #[inline]
    pub fn is_virtual(&self) -> bool {
        (self.flags & INTERRUPT_VIRTUAL) != 0
    }

    #[inline]
    fn is_wake_vector(&self) -> bool {
        (self.flags & INTERRUPT_WAKE_VECTOR) != 0
    }

    #[inline]
    fn has_wake_event(&self) -> bool {
        !self.is_virtual() || self.is_wake_vector()
    }

    #[inline]
    fn as_virtual(&self) -> Option<&VirtualInterruptDispatcher> {
        match self.kind() {
            InterruptKind::Virtual(v) => Some(v),
            _ => None,
        }
    }

    /// Returns a reference to the initialized [`InterruptKind`] variant.
    #[inline]
    pub fn kind(&self) -> &InterruptKind {
        // SAFETY: Every `InterruptDispatcherState` is constructed only inside
        // `InterruptDispatcher::create_raw`, which writes `self.kind` before returning any
        // reference to the `InterruptDispatcher` (and before registering any interrupt handler),
        // and `self.kind` remains initialized without mutation until
        // `InterruptDispatcher::teardown` drops it in `destroy_deferred` at `ref_count == 0`
        // when no `&Self` exists outside `teardown`.
        unsafe { (*self.kind.get()).assume_init_ref() }
    }

    fn wait_for_interrupt(&self, disp: &InterruptDispatcher) -> Result<zx_time_t, Status> {
        loop {
            if let Some(opt_status) = disp.begin_wait_for_interrupt() {
                return opt_status;
            }

            disp.do_wait_for_interrupt_block()?;
        }
    }

    /// Triggers a virtual interrupt at `timestamp`.
    pub(super) fn trigger(
        &self,
        disp: &InterruptDispatcher,
        timestamp: zx_time_t,
    ) -> Result<(), Status> {
        if (self.flags & INTERRUPT_VIRTUAL) == 0 {
            return Err(Status::BAD_STATE);
        }

        // Use preempt disable for correctness to prevent rescheduling when waking a
        // thread while holding the spinlock.
        let _preempt_disable = AutoPreemptDisabler::new();
        lock!(let mut guard = self.lock_spinlock());
        let mut fields = guard.as_mut().fields_mut();

        // Nothing to do if this interrupt has been destroyed and is waiting to be
        // cleaned up.
        if *fields.state == InterruptState::Destroyed {
            return Err(Status::CANCELED);
        }

        // only record timestamp if this is the first signal since we started waiting
        if *fields.timestamp == 0 {
            *fields.timestamp = timestamp;
        }

        if self.is_wake_vector() {
            // If this interrupt is configured to use Monotonic timestamps, then we need
            // to capture a new boot timestamp to use as the trigger time for the wake
            // vector. There is no way (nor will there ever be a way) to convert (after
            // initial capture) from monotonic time to boot time, or vice versa.
            let boot_time_trigger = if (self.options & INTERRUPT_TIMESTAMP_MONO) == 0 {
                timestamp
            } else {
                current_boot_time().0
            };
            // SAFETY: `fields.wake_event_token` and `self.wake_event` belong to `self`, and
            // `self.is_wake_vector()` is `true`.
            unsafe {
                fields.wake_event_token.trigger(&self.wake_event, boot_time_trigger);
            }
        }

        if *fields.state == InterruptState::NeedAck && fields.port_dispatcher.is_some() {
            // Cannot trigger a interrupt without ACK
            // only record timestamp if this is the first signal since we started waiting
            return Ok(());
        }

        if fields.port_dispatcher.is_some() {
            // Only send a packet if we are not already in the NeedAck state. If we are
            // already in NeedAck, the packet will be sent as soon as the user
            // explicitly acks the interrupt.
            if *fields.state != InterruptState::NeedAck {
                InterruptDispatcher::send_packet_locked(self, &mut fields, timestamp);
                *fields.state = InterruptState::NeedAck;
            }
        } else {
            disp.signal();

            // Do not change state to Triggered if we are in the NeedAck state. We
            // recorded a timestamp (above) which is the signal to a calling thread that
            // we are in the signaled state, and as soon as a thread blocks on the
            // object again, we will deliver the interrupt to them.
            if *fields.state != InterruptState::NeedAck {
                *fields.state = InterruptState::Triggered;
            }
        }
        Ok(())
    }

    /// Destroys the interrupt state, masking and unregistering any underlying IRQ.
    pub(super) fn destroy(&self, disp: &InterruptDispatcher) -> Result<(), Status> {
        let old_state = {
            lock!(let mut guard = self.lock_spinlock());
            let fields = guard.as_mut().fields_mut();
            core::mem::replace(fields.state, InterruptState::Destroyed)
        };

        if old_state == InterruptState::Destroyed {
            return Ok(());
        }

        // The interrupt may presently have been fired and we could already be about to acquire the
        // spinlock in interrupt_handler. If we were to call unregister_interrupt_handler whilst
        // holding the spinlock then we risk a deadlock scenario where the platform interrupt code
        // may have taken a lock to call interrupt_handler, and it might take the same lock when we
        // call unregister_interrupt_handler.

        self.kind().mask_interrupt();
        self.kind().deactivate_interrupt();
        self.kind().unregister_interrupt_handler();

        // Use preempt disable for correctness to prevent rescheduling when waking a
        // thread while holding the spinlock.
        let _preempt_disable = AutoPreemptDisabler::new();
        lock!(let mut guard = self.lock_spinlock());
        let fields = guard.as_mut().fields_mut();

        if let Some(port_dispatcher) = fields.port_dispatcher.as_ref() {
            // SAFETY: `self.lock_spinlock()` is held and `port_packet` is only ever queued on
            // `fields.port_dispatcher` (by `send_packet_locked` under this same spinlock), so it
            // is either unqueued or queued on exactly this port.
            let packet_was_in_queue =
                unsafe { port_dispatcher.remove_interrupt_packet(&self.port_packet) };
            if old_state == InterruptState::NeedAck && !packet_was_in_queue {
                return Err(Status::NOT_FOUND);
            }
            if old_state == InterruptState::Idle
                || (old_state == InterruptState::NeedAck && packet_was_in_queue)
            {
                return Ok(());
            }
        } else {
            disp.signal();
        }
        Ok(())
    }

    fn ack(&self, disp: &InterruptDispatcher) -> Result<(), Status> {
        let res = disp.ack_internal();
        res.map(|_| ())
    }
}

/// Dispatcher for hardware, MSI, and virtual interrupts.
pub type InterruptDispatcher = TypedDispatcher<InterruptDispatcherState>;

// SAFETY: `InterruptDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_INTERRUPT` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)`
// consistently returns `&self.lock`, the single mutex exclusively guarding signal/observer state,
// without acquiring locks or blocking.
unsafe impl DispatcherState for InterruptDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Interrupt;
    const IS_WAITABLE: bool = true;
    type LockClass = InterruptDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn extra_user_signals(&self) -> zx_types::zx_signals_t {
        if self.is_virtual() { ZX_VIRTUAL_INTERRUPT_UNTRIGGERED } else { 0 }
    }

    #[inline]
    fn on_zero_handles(disp: &InterruptDispatcher) {
        InterruptDispatcher::on_zero_handles(disp);
    }
}

impl InterruptDispatcher {
    /// Returns the default handle rights for an `InterruptDispatcher`.
    pub const fn default_rights() -> zx_rights_t {
        DEFAULT_RIGHTS
    }

    /// Allocates and initializes a new `InterruptDispatcher` using `init_kind` to populate its
    /// [`InterruptKind`].
    pub(super) fn create_raw<F>(flags: u32, options: u32, init_kind: F) -> Option<RefPtr<Self>>
    where
        F: FnOnce() -> InterruptKind,
    {
        // Immediately after construction, virtual interrupt objects assert
        // `ZX_VIRTUAL_INTERRUPT_UNTRIGGERED`.
        let initial_signals = if (options & ZX_INTERRUPT_VIRTUAL) != 0 {
            ZX_VIRTUAL_INTERRUPT_UNTRIGGERED
        } else {
            0
        };
        let disp = Self::alloc_with_state(initial_signals, |_, _| {
            InterruptDispatcherState::init(flags, options)
        })
        .ok()?;
        let kind = init_kind();
        // SAFETY: `disp` is uniquely owned here (`init_kind` has no access to `disp`, and kernel
        // builds use `panic = "abort"` so `disp` cannot be dropped before initialization finishes),
        // so no concurrent reader of `kind` exists yet.
        unsafe {
            (*disp.state().kind.get()).write(kind);
        }
        if disp.state().has_wake_event() {
            // SAFETY: `init_global_list_lock()` runs at `LK_INIT_LEVEL_EARLIEST` before any
            // `InterruptDispatcher` can be created, `wake_event` has not yet been initialized, and
            // `disp.state().has_wake_event()` is `true` so `InterruptDispatcher::teardown` will
            // call `wake_event.destroy()` before `wake_event` is dropped.
            unsafe {
                disp.initialize_wake_event();
            }
        }
        Some(disp)
    }

    /// Marks this newly-constructed dispatcher as destroyed without invoking IRQ teardown.
    ///
    /// Used on error paths in `InterruptEventDispatcher::create` and
    /// `MsiInterruptDispatcher::create` before `register_interrupt_handler` succeeds so dropping
    /// the failed dispatcher does not mask, deactivate, or unregister another dispatcher's handler
    /// on the same vector.
    pub(super) fn mark_destroyed_unregistered(&self) {
        lock!(let mut guard = self.state().lock_spinlock());
        *guard.as_mut().fields_mut().state = InterruptState::Destroyed;
    }

    /// Destroys and frees an [`InterruptDispatcher`] from [`Dispatcher::destroy_deferred`].
    ///
    /// Runs [`Self::teardown`] through a shared `&Self` before dropping and freeing storage so
    /// concurrent `WakeEvent` list walkers cannot observe an active `&mut Self`.
    ///
    /// # Safety
    ///
    /// - `ptr` must be the offset-0 `Dispatcher` pointer of a uniquely owned (`refcount == 0`),
    ///   unqueued `InterruptDispatcher` allocated via `allocate_exposed` and initialized by
    ///   [`Self::create_raw`], and is consumed by this call.
    /// - The calling CPU's current `Thread` pointer must be initialized (after
    ///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
    ///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
    ///   calling CPU, and holding no spinlocks, `ChainLockTransaction`, or locks conflicting with
    ///   `InterruptDispatcher` teardown (including `self.state().lock`, `self.state().spinlock`,
    ///   `PortDispatcher`'s spinlock, and platform interrupt or MSI allocation locks).
    /// - Any `DeferredDeleteScope` installed on the calling thread must have no aliasing Rust
    ///   references (`&` or `&mut`), since [`Self::teardown`] and dropping
    ///   `InterruptDispatcherState` may transitively drop deferred-deletion `RefPtr`s (such as
    ///   `PortDispatcher`, `VmMapping` / `VmObject`) and enqueue them via
    ///   [`fbl::Recyclable::recycle`].
    #[inline(never)]
    pub(super) unsafe fn destroy_deferred(ptr: NonNull<Dispatcher>) {
        let raw = NonNull::<Self>::with_exposed_provenance(ptr.addr());
        // SAFETY: `raw` is a live, uniquely owned `InterruptDispatcher` at `ref_count == 0` whose
        // `kind` (and `wake_event`, if present) was initialized in `create_raw`; `teardown` is
        // called once here before `free_exposed` drops the state, and per `# Safety` the caller
        // satisfies the deferred-deletion execution-context, lock, and
        // unaliased-`DeferredDeleteScope` preconditions.
        unsafe { raw.as_ref().teardown() };
        // SAFETY: `teardown()` has run `self.destroy()`, dropped `kind`, and unlinked
        // `wake_event`, so no IRQ handlers, bound port packets, or concurrent list walkers remain;
        // `raw` was allocated via `allocate_exposed::<Self>()` and per `# Safety` the caller
        // satisfies the deferred-deletion execution-context, lock, and
        // unaliased-`DeferredDeleteScope` preconditions required by `free_exposed`.
        unsafe { free_exposed(raw) };
    }

    /// Tears down the variant payload and unlinks the embedded [`WakeEvent`] from the global and
    /// pending wake-vector lists before [`InterruptDispatcherState`] is dropped in place.
    ///
    /// Called from [`Self::destroy_deferred`] while `self` is still accessed through a shared
    /// reference, before `free_exposed` forms an exclusive `&mut InterruptDispatcher` (which would
    /// otherwise alias concurrent shared `&WakeEvent` accesses on `GLOBAL_LIST` / `PENDING_LIST`).
    ///
    /// # Safety
    ///
    /// - Must only be called once, from [`Self::destroy_deferred`] (`ref_count == 0`) prior to
    ///   `free_exposed`, after [`Self::create_raw`] has initialized `kind` (and `wake_event`, when
    ///   `has_wake_event()` is `true`).
    /// - The calling CPU's current `Thread` pointer must be initialized (after
    ///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
    ///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
    ///   calling CPU, and holding no spinlocks, `ChainLockTransaction`, or locks conflicting with
    ///   `InterruptDispatcher` / `InterruptKind` / `WakeEvent` teardown (including
    ///   `self.state().lock`, `self.state().spinlock`, `PortDispatcher`'s spinlock, and platform
    ///   interrupt or MSI allocation locks).
    /// - Any `DeferredDeleteScope` installed on the calling thread must have no aliasing Rust
    ///   references (`&` or `&mut`), since dropping `InterruptKind::Msi` may transitively drop
    ///   deferred-deletion `VmObject` `RefPtr`s (via `VmMapping`).
    unsafe fn teardown(&self) {
        // Ensure any registered hardware/MSI IRQ handler is masked, deactivated, and unregistered
        // and any bound `PortInterruptPacket` is removed from its port before dropping `kind` and
        // freeing `self` (even if a caller bypassed `on_zero_handles` via `KernelHandle::release`).
        // Idempotent when `on_zero_handles`, `destroy`, or `mark_destroyed_unregistered` already
        // set `InterruptState::Destroyed`.
        let _ = self.destroy();
        let state = self.state();
        // SAFETY: `create_raw` initialized `state.kind`, `self.destroy()` above guarantees any
        // hardware/MSI IRQ handler is unregistered and any bound `PortInterruptPacket` is removed
        // from its port (while `mark_destroyed_unregistered` handles failed `create` paths where no
        // handler was ever registered), `ref_count == 0` guarantees no concurrent reader of
        // `state.kind` remains, and `teardown` is called once before `InterruptDispatcherState` is
        // dropped (`MaybeUninit` has no drop glue).
        unsafe {
            (*state.kind.get()).assume_init_drop();
        }
        if state.has_wake_event() {
            // SAFETY: `create_raw` called `WakeEvent::initialize` because `state.has_wake_event()`
            // is `true`, `self.destroy()` above unregistered any IRQ handler and `ref_count == 0`
            // guarantees no concurrent `trigger` or `acknowledge` on `state.wake_event` can run,
            // and `teardown` is called once.
            unsafe {
                state.wake_event.destroy();
            }
        }
    }

    /// Returns `true` if this interrupt is configured as a wake vector.
    #[inline]
    pub fn is_wake_vector(&self) -> bool {
        self.state().is_wake_vector()
    }

    #[inline]
    fn signal(&self) {
        self.state().event.signal();
    }

    /// Initializes the embedded `WakeEvent` and registers it in the global wake-vector list.
    ///
    /// # Safety
    ///
    /// [`crate::wake_vector::init_global_list_lock`] must have completed, and this method must be
    /// called at most once during construction in `create_raw` when `self.state().has_wake_event()`
    /// is `true`.
    unsafe fn initialize_wake_event(&self) {
        let koid = self.get_koid();
        let mut diagnostics = Diagnostics::new(koid);
        self.state().kind().fill_diagnostics(koid, &mut diagnostics);
        // SAFETY: `self.state().wake_event` is pinned inside `InterruptDispatcherState` for the
        // lifetime of `self`, `init_global_list_lock()` has completed, `wake_event` is not yet
        // initialized, and `has_wake_event()` is `true` so `Self::teardown` will call
        // `wake_event.destroy()` before `wake_event` is dropped.
        unsafe {
            Pin::new_unchecked(&self.state().wake_event).initialize(&diagnostics);
        }
    }

    /// Returns information about this interrupt in a `zx_object_get_info` call.
    pub fn get_info(&self) -> zx_info_interrupt_t {
        zx_info_interrupt_t { options: self.state().options }
    }

    /// Blocks the calling thread until this interrupt triggers or is destroyed.
    pub fn wait_for_interrupt(&self) -> Result<zx_time_t, Status> {
        self.state()
            .as_virtual()
            .map_or_else(|| self.state().wait_for_interrupt(self), |v| v.wait_for_interrupt(self))
    }

    // The zx_interrupt_wait operation is broken down into two phases. First, we
    // begin_wait_for_interrupt, which will handle internal bookkeeping and either return a status
    // code if the wait operation is finished (success or failure), or it will return nothing if we
    // need to block and try again later.
    //
    // Afterwards, if we need to block, we will call do_wait_for_interrupt_block and try again if
    // the block operation succeeds.
    /// Performs the first phase of waiting for an interrupt.
    pub fn begin_wait_for_interrupt(&self) -> Option<Result<zx_time_t, Status>> {
        let state = self.state();

        {
            // Disable preemption to ensure we don't trigger a reschedule while holding this
            // spinlock.
            let _preempt_disable = AutoPreemptDisabler::new();
            lock!(let mut guard = state.lock_spinlock());
            let fields = guard.as_mut().fields_mut();
            if fields.port_dispatcher.is_some() {
                return Some(Err(Status::BAD_STATE));
            }
            match *fields.state {
                InterruptState::Destroyed => {
                    return Some(Err(Status::CANCELED));
                }
                InterruptState::Triggered => {
                    *fields.state = InterruptState::NeedAck;
                    let out_timestamp = *fields.timestamp;
                    *fields.timestamp = 0;
                    return Some(state.event.unsignal().map(|()| out_timestamp));
                }
                InterruptState::NeedAck => {
                    // We are in the NeedAck state and have been waiting for a thread to
                    // block on this object to serve as our Ack signal. _If_ we are an
                    // edge triggered interrupt, it is possible that we were signaled (by
                    // hardware) once again after unblocking the time before. If that has
                    // happened, we will have a non-zero value stored in timestamp, meaning
                    // that there is another IRQ pending.
                    //
                    // So, if there is a pending IRQ, consume the timestamp, clear the
                    // signal, and do not block our thread (as if we were in the Triggered
                    // state). Otherwise, unmask our interrupt at the proper point in the
                    // sequence, change to the waiting state, and block our thread.
                    if *fields.timestamp != 0 {
                        // if we are a wake vector and our consuming a pending interrupt, then
                        // make sure that our wake event remains signaled as we record the
                        // acknowledgement event.
                        if state.is_wake_vector() {
                            // SAFETY: `fields.wake_event_token` and `state.wake_event` belong to
                            // `state`, and `state.is_wake_vector()` is `true`.
                            unsafe {
                                fields
                                    .wake_event_token
                                    .acknowledge(&state.wake_event, AckBehavior::RemainSignaled);
                            }
                        }

                        let out_timestamp = *fields.timestamp;
                        *fields.timestamp = 0;
                        return Some(state.event.unsignal().map(|()| out_timestamp));
                    } else {
                        // There is no pending interrupt. If we are a wake vector, ack our wake
                        // event and clear its signaled state.
                        if state.is_wake_vector() {
                            // SAFETY: `fields.wake_event_token` and `state.wake_event` belong to
                            // `state`, and `state.is_wake_vector()` is `true`.
                            unsafe {
                                fields
                                    .wake_event_token
                                    .acknowledge(&state.wake_event, AckBehavior::ClearSignaled);
                            }
                        }
                    }

                    if (state.flags & INTERRUPT_UNMASK_PREWAIT) != 0 {
                        state.kind().unmask_interrupt();
                    }
                }
                InterruptState::Idle => {}
                InterruptState::Waiting => {
                    return Some(Err(Status::BAD_STATE));
                }
            }
            *fields.state = InterruptState::Waiting;
        }

        None
    }

    /// Blocks on the internal event during `wait_for_interrupt`.
    pub fn do_wait_for_interrupt_block(&self) -> Result<(), Status> {
        let state = self.state();
        let _by = AutoBlocked::new(Blocked::INTERRUPT);
        let status = state.event.wait(&Deadline::infinite());
        if status.is_err() {
            // The Event::Wait call was interrupted and we need to retry
            // but before we retry we will set the interrupt state
            // back to Idle if we are still in the Waiting state.
            lock!(let mut guard = state.lock_spinlock());
            let fields = guard.as_mut().fields_mut();
            if *fields.state == InterruptState::Waiting {
                *fields.state = InterruptState::Idle;
            }
        }
        status
    }

    fn send_packet_locked(
        state: &InterruptDispatcherState,
        fields: &mut InterruptDispatcherStateSpinlockFieldsMut<'_>,
        timestamp: zx_time_t,
    ) -> bool {
        let port_dispatcher =
            fields.port_dispatcher.as_ref().expect("port_dispatcher must be Some");
        // SAFETY: `state.lock_spinlock()` is held (`fields` is its projection) and `port_packet`
        // is embedded in the `InterruptDispatcher`, which outlives any queueing: it is only ever
        // queued on `fields.port_dispatcher` under this same spinlock and is removed from that
        // port (`remove_interrupt_packet`) before the binding is dropped or the dispatcher is
        // destroyed, so it is either unqueued or queued on exactly this port.
        let status =
            unsafe { port_dispatcher.queue_interrupt_packet(&state.port_packet, timestamp) };
        if (state.flags & INTERRUPT_MASK_POSTWAIT) != 0 {
            state.kind().mask_interrupt();
        }
        *fields.timestamp = 0;
        status
    }

    /// Triggers a virtual interrupt at `timestamp`.
    pub fn trigger(&self, timestamp: zx_time_t) -> Result<(), Status> {
        self.state()
            .as_virtual()
            .map_or_else(|| self.state().trigger(self, timestamp), |v| v.trigger(self, timestamp))
    }

    /// Handles a hardware or MSI interrupt in interrupt context.
    pub fn interrupt_handler(&self) {
        let state = self.state();
        // Using preempt disable is not necessary for correctness, since we should
        // be in an interrupt context with preemption disabled, but we re-disable anyway
        // for clarity and robustness.
        let _preempt_disable = AutoPreemptDisabler::new();
        lock!(let mut guard = state.lock_spinlock());
        let mut fields = guard.as_mut().fields_mut();

        if *fields.state == InterruptState::Destroyed {
            return;
        }

        let trigger_time: CurrentTicksObservation = timer_current_mono_and_boot_ticks();
        let mut boot_trigger_time: Option<zx_instant_boot_t> = None;

        // only record timestamp if this is the first IRQ since we started waiting
        if *fields.timestamp == 0 {
            if (state.flags & INTERRUPT_TIMESTAMP_MONO) != 0 {
                *fields.timestamp =
                    timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(trigger_time.mono_now);
            } else {
                let scaled =
                    timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(trigger_time.boot_now);
                *fields.timestamp = scaled;
                boot_trigger_time = Some(scaled);
            }
        }

        // If we are a wake vector, trigger the wake event which will wake the system
        // if suspended and prevent entering suspend until acknowledged.
        if state.is_wake_vector() {
            // SAFETY: `fields.wake_event_token` and `state.wake_event` belong to `state`, and
            // `state.is_wake_vector()` is `true`.
            unsafe {
                fields.wake_event_token.trigger(
                    &state.wake_event,
                    boot_trigger_time.unwrap_or_else(|| {
                        timer_get_ticks_to_time_ratio()
                            .scale::<{ Round::DOWN }>(trigger_time.boot_now)
                    }),
                );
            }
        }

        if fields.port_dispatcher.is_some() {
            // Only send a packet if we are not already in the NeedAck state. If we are
            // already in NeedAck, the packet will be sent as soon as the user
            // explicitly acks the interrupt.
            if *fields.state != InterruptState::NeedAck {
                let ts = *fields.timestamp;
                Self::send_packet_locked(state, &mut fields, ts);
                *fields.state = InterruptState::NeedAck;
            }
        } else {
            if (state.flags & INTERRUPT_MASK_POSTWAIT) != 0 {
                state.kind().mask_interrupt();
            }
            self.signal();

            // Do not change state to Triggered if we are in the NeedAck state. We
            // recorded a timestamp (above) which is the signal to a calling thread that
            // we are in the signaled state, and as soon as a thread blocks on the
            // object again, we will deliver the interrupt to them.
            if *fields.state != InterruptState::NeedAck {
                *fields.state = InterruptState::Triggered;
            }
        }
    }

    /// Destroys this interrupt dispatcher, masking and unregistering any underlying IRQ.
    pub fn destroy(&self) -> Result<(), Status> {
        self.state().as_virtual().map_or_else(|| self.state().destroy(self), |v| v.destroy(self))
    }

    /// Binds this interrupt to `port_dispatcher` with `key`.
    pub fn bind(&self, port_dispatcher: RefPtr<PortDispatcher>, key: u64) -> Result<(), Status> {
        let state = self.state();
        let _preempt_disable = AutoPreemptDisabler::new();
        lock!(let mut guard = state.lock_spinlock());
        let mut fields = guard.as_mut().fields_mut();
        if *fields.state == InterruptState::Destroyed {
            return Err(Status::CANCELED);
        }
        if *fields.state == InterruptState::Waiting {
            return Err(Status::BAD_STATE);
        }
        if fields.port_dispatcher.is_some() {
            return Err(Status::ALREADY_BOUND);
        }

        *fields.port_dispatcher = Some(port_dispatcher);
        // SAFETY: `state.lock_spinlock()` is held and `port_packet` is not queued in any port
        // because `fields.port_dispatcher` was `None`.
        unsafe {
            state.port_packet.set_key(key);
        }

        if *fields.state == InterruptState::Triggered {
            let ts = *fields.timestamp;
            Self::send_packet_locked(state, &mut fields, ts);
            *fields.state = InterruptState::NeedAck;
        }

        Ok(())
    }

    /// Unbinds this interrupt from `port_dispatcher`.
    pub fn unbind(&self, port_dispatcher: &RefPtr<PortDispatcher>) -> Result<(), Status> {
        let state = self.state();
        // Moving port_dispatcher to the local variable ensures it will not be destroyed while
        // holding this spinlock.
        let _dispatcher: Option<RefPtr<PortDispatcher>>;
        {
            lock!(let mut guard = state.lock_spinlock());
            let fields = guard.as_mut().fields_mut();

            if !fields
                .port_dispatcher
                .as_ref()
                .is_some_and(|bound| RefPtr::ptr_eq(bound, port_dispatcher))
            {
                // This case also covers the HasVcpu() case.
                return Err(Status::NOT_FOUND);
            }
            if *fields.state == InterruptState::Destroyed {
                return Err(Status::CANCELED);
            }
            // Remove the packet for this interrupt from this port on an unbind before actually
            // doing the unbind. This protects against the case where the interrupt dispatcher
            // goes away between an unbind and a port_wait.
            // SAFETY: `state.lock_spinlock()` is held and `port_packet` is only ever queued on
            // `fields.port_dispatcher` (by `send_packet_locked` under this same spinlock), so it
            // is either unqueued or queued on exactly this port.
            let removed_packet = unsafe {
                fields.port_dispatcher.as_ref().unwrap().remove_interrupt_packet(&state.port_packet)
            };
            // SAFETY: `state.lock_spinlock()` is held and `remove_interrupt_packet` has guaranteed
            // `port_packet` is no longer queued in `port_dispatcher`.
            unsafe {
                state.port_packet.set_key(0);
            }
            _dispatcher = fields.port_dispatcher.take();

            // If we were in the NeedAck state, and we successfully removed the packet
            // from the port, then revert back to the Triggered state. No one has
            // managed to process this interrupt yet, and we don't want to lose it.
            // Someone can either wait on this interrupt, or re-bind it to a new port,
            // and they should still be able to process the interrupt which has not
            // _technically_ been delivered yet.
            //
            // If the packet has already been read, then just stay in the NeedAck state.
            // Someone has already processed the packet.
            if *fields.state == InterruptState::NeedAck && removed_packet {
                *fields.state = InterruptState::Triggered;
                // SAFETY: `state.lock_spinlock()` is held and `port_packet` was just removed from
                // `port_dispatcher`.
                unsafe {
                    *fields.timestamp = state.port_packet.timestamp();
                    state.port_packet.set_key(0);
                    state.port_packet.set_timestamp(0);
                }
            }
        }
        Ok(())
    }

    /// Acknowledges this interrupt and unmasks or retriggers as appropriate.
    pub fn ack(&self) -> Result<(), Status> {
        self.state().as_virtual().map_or_else(|| self.state().ack(self), |v| v.ack(self))
    }

    /// Performs the lower-level acknowledgment bookkeeping and returns [`PostAckState`].
    pub fn ack_internal(&self) -> Result<PostAckState, Status> {
        let state = self.state();
        let mut post_ack_state = PostAckState::FullyAcked;
        // Use preempt disable to reduce the likelihood of the woken thread running
        // while the spinlock is still held.
        let _preempt_disable = AutoPreemptDisabler::new();
        {
            lock!(let mut guard = state.lock_spinlock());
            let mut fields = guard.as_mut().fields_mut();
            if fields.port_dispatcher.is_none()
                && (state.flags & INTERRUPT_ALLOW_ACK_WITHOUT_PORT_FOR_TEST) == 0
            {
                return Err(Status::BAD_STATE);
            }

            if *fields.state == InterruptState::Destroyed {
                return Err(Status::CANCELED);
            }

            if *fields.state == InterruptState::NeedAck {
                if (state.flags & INTERRUPT_UNMASK_PREWAIT) != 0 {
                    state.kind().unmask_interrupt();
                }

                if *fields.timestamp != 0 {
                    let ts = *fields.timestamp;
                    if !Self::send_packet_locked(state, &mut fields, ts) {
                        // We cannot queue another packet here.
                        // If we reach here it means that the
                        // interrupt packet has not been processed,
                        // another interrupt has occurred & then the
                        // interrupt was ACK'd
                        return Err(Status::BAD_STATE);
                    }

                    // If we are a wake vector, record our last_ack timestamp, but do not
                    // clear the signaled state. We just sent a new port packet, so there
                    // is another interrupt signal on its way to user mode.
                    if state.is_wake_vector() {
                        // SAFETY: `fields.wake_event_token` and `state.wake_event` belong to
                        // `state`, and `state.is_wake_vector()` is `true`.
                        unsafe {
                            fields
                                .wake_event_token
                                .acknowledge(&state.wake_event, AckBehavior::RemainSignaled);
                        }
                    }

                    post_ack_state = PostAckState::Retriggered;
                } else {
                    // There are no other interrupt pending right now. If we are a wake
                    // vector, ack our wake event clearing the signaled state in the
                    // process, then return to the Idle state.
                    if state.is_wake_vector() {
                        // SAFETY: `fields.wake_event_token` and `state.wake_event` belong to
                        // `state`, and `state.is_wake_vector()` is `true`.
                        unsafe {
                            fields
                                .wake_event_token
                                .acknowledge(&state.wake_event, AckBehavior::ClearSignaled);
                        }
                    }
                    *fields.state = InterruptState::Idle;
                }
            }
        }

        Ok(post_ack_state)
    }

    /// Invoked when the last user handle to this interrupt dispatcher is closed.
    pub fn on_zero_handles(&self) {
        let _ = self.destroy();
    }
}
