// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::event_dispatcher::MemoryStallEventDispatcher;
use super::handle::HandleRef;
use super::signal_observer::SignalObserver;
use super::{
    BusTransactionInitiatorDispatcher, ChannelDispatcher, ClockDispatcher, CounterDispatcher,
    EventDispatcher, EventPairDispatcher, ExceptionDispatcher, FifoDispatcher, GuestDispatcher,
    InterruptDispatcher, IoBufferDispatcher, IoBufferSharedRegionDispatcher, IommuDispatcher,
    JobDispatcher, LogDispatcher, MsiDispatcher, PagerDispatcher, PinnedMemoryTokenDispatcher,
    PortDispatcher, ProcessDispatcher, ProfileDispatcher, ResourceDispatcher, SamplerDispatcher,
    SocketDispatcher, StreamDispatcher, SuspendTokenDispatcher, ThreadDispatcher, TimerDispatcher,
    VcpuDispatcher, VmAddressRegionDispatcher, VmObjectDispatcher,
};
use crate::counters::define_kcounter;
use crate::kernel::deferred_deleter::{self, DeferredDeleteNode};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::ksync_kernel::TrackedCriticalMutex;
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::convert::Infallible;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};
use fbl::{
    DoublyLinkedList, HasRefCount, HasRefCountUpgradeable, Recyclable, RefCounted, RefPtr,
    pin_make_ref_counted, ref_counted,
};
use kalloc::{AllocError, Allocator, DefaultAllocator};
use ksync::{KMutex, LockToken, guarded};
use pin_init::{PinInit, Wrapper, pin_data, pin_init, pinned_drop};
use relaxed_atomic::RelaxedAtomicU64;
use zx_status::Status;
use zx_types::{
    ZX_KOID_INVALID, ZX_MAX_NAME_LEN, ZX_OBJ_TYPE_BTI, ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_CLOCK,
    ZX_OBJ_TYPE_COUNTER, ZX_OBJ_TYPE_DEBUGLOG, ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_EVENTPAIR,
    ZX_OBJ_TYPE_EXCEPTION, ZX_OBJ_TYPE_FIFO, ZX_OBJ_TYPE_GUEST, ZX_OBJ_TYPE_INTERRUPT,
    ZX_OBJ_TYPE_IOB, ZX_OBJ_TYPE_IOB_SHARED_REGION, ZX_OBJ_TYPE_IOMMU, ZX_OBJ_TYPE_JOB,
    ZX_OBJ_TYPE_MSI, ZX_OBJ_TYPE_PAGER, ZX_OBJ_TYPE_PMT, ZX_OBJ_TYPE_PORT, ZX_OBJ_TYPE_PROCESS,
    ZX_OBJ_TYPE_PROFILE, ZX_OBJ_TYPE_RESOURCE, ZX_OBJ_TYPE_SAMPLER, ZX_OBJ_TYPE_SOCKET,
    ZX_OBJ_TYPE_STREAM, ZX_OBJ_TYPE_SUSPEND_TOKEN, ZX_OBJ_TYPE_THREAD, ZX_OBJ_TYPE_TIMER,
    ZX_OBJ_TYPE_UPPER_BOUND, ZX_OBJ_TYPE_VCPU, ZX_OBJ_TYPE_VMAR, ZX_OBJ_TYPE_VMO,
    ZX_USER_SIGNAL_ALL, ZX_WAIT_ASYNC_EDGE, zx_koid_t, zx_obj_type_t, zx_rights_t, zx_signals_t,
};

/// `fbl::magic(b"DIS\0")`: the canary reads `"DIS"` followed by the [`DispatcherKind`] byte.
const DISPATCHER_KIND_CANARY_MAGIC: u32 = fbl::magic(b"DIS\0");
const DISPATCHER_KIND_CANARY_MAGIC_MASK: u32 = 0xffff_ff00;

/// Bit shift of the variant tag inside a [`DispatcherKind`].
///
/// The low bits are the `zx_obj_type_t` (every object type is below `ZX_OBJ_TYPE_UPPER_BOUND`, 64),
/// and the upper bits distinguish concrete classes sharing an object type.
const DISPATCHER_KIND_VARIANT_SHIFT: u32 = 6;
const DISPATCHER_KIND_OBJ_TYPE_MASK: u8 = (1u8 << DISPATCHER_KIND_VARIANT_SHIFT) - 1;
/// Variant tag of [`MemoryStallEventDispatcher`], which shares `ZX_OBJ_TYPE_EVENT` with
/// [`EventDispatcher`].
const DISPATCHER_KIND_VARIANT_MEMORY_STALL_EVENT: u8 = 1;

/// Allocates uninitialized kernel heap storage for `T` and exposes its full-allocation provenance
/// so [`Dispatcher`] downcasts and deferred deletion can recover full provenance from an offset-0
/// `Dispatcher` pointer or reference.
pub(super) fn allocate_exposed<T>() -> Result<NonNull<MaybeUninit<T>>, AllocError> {
    let ptr = kalloc::Box::into_non_null(kalloc::Box::try_new_uninit()?);
    ptr.as_ptr().expose_provenance();
    Ok(ptr)
}

/// Drops and frees `T` at `ptr` through the full-allocation provenance exposed by
/// [`allocate_exposed`].
///
/// # Safety
///
/// - `ptr` must point to an initialized `T` in storage returned by `allocate_exposed::<T>()`.
/// - No reference to `T` may remain (in particular, any concurrent list walkers or callbacks must
///   already be unlinked), and no pointer to it may be used afterwards.
/// - If dropping `T` can transitively drop deferred-deletion `RefPtr`s (such as `Dispatcher` or
///   `VmObject`) or acquire locks, the calling CPU's current `Thread` pointer must be initialized
///   (after `construct_first_thread` / `create_idle_thread`) in blockable thread context
///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
///   calling CPU, no spinlocks, `ChainLockTransaction`, or locks conflicting with `T`'s
///   destructor held, and no aliasing Rust references (`&` or `&mut`) to any
///   `DeferredDeleteScope` installed on the calling thread.
#[inline]
pub(super) unsafe fn free_exposed<T>(ptr: NonNull<T>) {
    let ptr = NonNull::<T>::with_exposed_provenance(ptr.addr());
    // SAFETY: `ptr` has the address and exposed full-allocation provenance of storage returned by
    // `allocate_exposed::<T>()`, holds an initialized `T` with no remaining references, and is
    // dropped once in place before deallocation; per `# Safety`, the caller satisfies the
    // execution-context, lock, and unaliased-`DeferredDeleteScope` preconditions if dropping `T`
    // drops deferred-deletion `RefPtr`s or acquires locks.
    unsafe { ptr.drop_in_place() };
    // SAFETY: `allocate_exposed::<T>()` allocated `MaybeUninit<T>` with `DefaultAllocator` and
    // `Layout::new::<T>()`, `ptr` carries that allocation's exposed provenance, the `T` was
    // dropped above, and the storage is not accessed afterwards.
    unsafe { DefaultAllocator.deallocate(ptr.cast(), Layout::new::<T>()) };
}

/// Destroys and frees a concrete dispatcher `T` whose offset-0 [`Dispatcher`] is at `ptr`.
///
/// Outlined so [`Dispatcher::destroy_deferred`] tail-calls each arm cleanly without inlining
/// concrete drop glue or leaking SafeStack frames across arms.
///
/// # Safety
///
/// - `ptr` must be the offset-0 [`Dispatcher`] pointer of a uniquely owned (`refcount == 0`),
///   unqueued, heap-allocated `T` created via `allocate_exposed::<T>()` with no remaining
///   references or concurrent walkers/callbacks, and is consumed by this call.
/// - The calling CPU's current `Thread` pointer must be initialized (after
///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
///   calling CPU, and holding no spinlocks, `ChainLockTransaction`, or locks conflicting with
///   `T`'s destructor.
/// - Any `DeferredDeleteScope` installed on the calling thread must have no aliasing Rust
///   references (`&` or `&mut`), since dropping `T` may transitively drop deferred-deletion
///   `RefPtr`s (such as `Dispatcher` or `VmObject`) and enqueue them via [`Recyclable::recycle`].
#[inline(never)]
unsafe fn destroy_concrete_default<T: DispatcherOps>(ptr: NonNull<Dispatcher>) {
    // SAFETY: Caller guarantees `ptr` is the offset-0 `Dispatcher` of a uniquely owned `T`
    // allocated via `allocate_exposed::<T>()` with no remaining references, and satisfies the
    // deferred-deletion execution-context, lock, and unaliased-`DeferredDeleteScope`
    // preconditions required when dropping `T`.
    unsafe { free_exposed(ptr.cast::<T>()) };
}

/// Seals [`DispatcherOps`] to `crate::object`: only [`Dispatcher`] and the dispatcher definition
/// macros of this module implement it.
pub(in crate::object) mod sealed {
    pub trait Sealed {}
}

/// Common trait defining ops for kernel [`Dispatcher`] types.
///
/// Safe casts between [`Dispatcher`] and a concrete dispatcher `T` (in [`Dispatcher::downcast`],
/// [`HandleTable`](super::HandleTable) lookups, and [`KernelHandle`](super::KernelHandle)) and the
/// default methods below rely on this trait's layout, type-tag, and lock invariants. It is both
/// `unsafe` to implement and sealed to `crate::object`: only [`Dispatcher`] and the dispatcher
/// definition macros of this module implement it.
///
/// # Safety
///
/// Implementors must uphold all of the following invariants:
///
/// - `Self` must be a `#[repr(C, align(8))]` struct with `align_of::<Self>() >=
///   align_of::<Dispatcher>()` and an embedded [`Dispatcher`] base subobject at offset 0 (either
///   [`Dispatcher`] itself or a concrete dispatcher struct embedding `base: Dispatcher` at offset
///   0), allocated via [`allocate_exposed`] so pointer and [`RefPtr`] casts between `Self` and
///   [`Dispatcher`] are layout- and provenance-compatible.
/// - `Self::TYPE` may be `None` only when `Self` is [`Dispatcher`].
/// - When `Self::TYPE` is `Some(obj_type)`, `obj_type` must equal the `zx_obj_type_t` reported by
///   [`Dispatcher::get_type`] for the concrete dispatcher struct(s) fronted by `Self`, and every
///   live `Dispatcher` with that object type must be the offset-0 base of a valid `Self` prefix.
/// - `Self::LockClass` must be the `ksync` lock class of the mutex returned by
///   [`DispatcherImpl::get_lock`] on `Self` (or `()` when `Self` exposes no lock of that class).
/// - `self.dispatcher()` must return a valid, non-null `*const Dispatcher` pointing to `self`'s
///   initialized `Dispatcher` base subobject at the same address
///   (`core::ptr::from_ref(self).cast()`), and default trait methods must not be overridden in
///   ways that violate their contracts.
pub unsafe trait DispatcherOps: sealed::Sealed + Send + Sync {
    type LockClass;
    /// The object type of this concrete dispatcher, or `None` for the base [`Dispatcher`] (which
    /// matches every dispatcher).
    const TYPE: Option<zx_types::zx_obj_type_t>;

    fn dispatcher(&self) -> *const Dispatcher;

    #[inline]
    fn current_handle_count(&self) -> u32 {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        unsafe { &*self.dispatcher() }.current_handle_count()
    }

    /// Called when the last handle to this dispatcher goes away. Runs the
    /// [`DispatcherImpl::on_zero_handles`] of the dispatcher's concrete class.
    #[inline]
    fn on_zero_handles(&self) {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        let dispatcher = unsafe { &*self.dispatcher() };
        dispatcher.visit(visitors::OnZeroHandles);
    }

    #[inline]
    fn clear_signals(&self, signals: zx_types::zx_signals_t) {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        unsafe { &*self.dispatcher() }.clear_signals_inner(signals);
    }

    #[inline]
    fn update_state(&self, clear_mask: u32, set_mask: u32) {
        self.update_state_with_strobe(clear_mask, set_mask, 0);
    }

    #[inline]
    fn update_state_with_strobe(&self, clear_mask: u32, set_mask: u32, strobe_mask: u32) {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        unsafe { &*self.dispatcher() }.update_state_with_strobe_dynamic(
            clear_mask,
            set_mask,
            strobe_mask,
        );
    }

    /// Updates signal state and notifies matching observers while holding `self`'s state lock.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained by locking `self`'s own state lock (or the shared
    /// `PeerHolder` mutex for a peered dispatcher), not another instance's lock of the same
    /// `Self::LockClass`.
    #[inline]
    unsafe fn update_state_locked(
        &self,
        token: &LockToken<'_, Self::LockClass>,
        clear_mask: u32,
        set_mask: u32,
    ) {
        // SAFETY: Caller guarantees `token` was obtained by locking `self`'s own state lock (or
        // the shared `PeerHolder` mutex for a peered dispatcher).
        unsafe {
            self.update_state_with_strobe_locked(token, clear_mask, set_mask, 0);
        }
    }

    /// Updates signal state (including strobed signals) and notifies matching observers while
    /// holding `self`'s state lock.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained by locking `self`'s own state lock (or the shared
    /// `PeerHolder` mutex for a peered dispatcher), not another instance's lock of the same
    /// `Self::LockClass`.
    #[inline]
    unsafe fn update_state_with_strobe_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        clear_mask: u32,
        set_mask: u32,
        strobe_mask: u32,
    ) {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`, and
        // the caller guarantees `self`'s own state lock (or shared `PeerHolder` mutex) is held.
        unsafe {
            (*self.dispatcher()).update_state_locked_raw(clear_mask, set_mask, strobe_mask);
        }
    }

    /// Raises `signals` without notifying observers.
    ///
    /// Callers should hold `self`'s state lock (or the shared `PeerHolder` mutex for a peered
    /// dispatcher) to serialize signal transitions with observer registration and notification.
    #[inline]
    fn raise_signals_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        signals: zx_types::zx_signals_t,
    ) -> zx_types::zx_signals_t {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        unsafe { &*self.dispatcher() }.raise_signals_locked_raw(signals)
    }

    /// Notifies all observers watching one or more signals in `signals`, optionally associating
    /// woken waiters with `queue_to_own`.
    ///
    /// # Safety
    ///
    /// `token` must have been obtained by locking `self`'s own state lock (or the shared
    /// `PeerHolder` mutex for a peered dispatcher), not another instance's lock of the same
    /// `Self::LockClass`.
    #[inline]
    unsafe fn notify_observers_locked_with_queue(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        signals: zx_types::zx_signals_t,
        queue_to_own: Option<&OwnedWaitQueue>,
    ) {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`, and
        // the caller guarantees `self`'s own state lock (or shared `PeerHolder` mutex) is held.
        unsafe {
            (*self.dispatcher()).notify_observers_locked_raw(signals, queue_to_own);
        }
    }

    /// Returns the currently stored signal state.
    ///
    /// Callers should hold `self`'s state lock (or the shared `PeerHolder` mutex for a peered
    /// dispatcher) when a signal snapshot must be synchronized with locked state transitions.
    #[inline]
    fn signals_state_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
    ) -> zx_types::zx_signals_t {
        // SAFETY: `self.dispatcher()` returns a valid pointer to an initialized `Dispatcher`.
        unsafe { &*self.dispatcher() }.signals_state_locked_raw()
    }
}

/// Helper macro to declare concrete [`Dispatcher`] structs embedding [`Dispatcher`] at offset 0
/// alongside their state, and implement common dispatcher traits (`Deref`, `HasRefCount`,
/// `HasRefCountUpgradeable`, `Recyclable`, `UninitRecyclable`, `DispatcherOps`,
/// `DispatcherSubtype`) plus allocation and state accessors.
///
/// `DispatcherSubtype::KIND` is derived from `$obj_type` via [`DispatcherKind::from_obj_type`]
/// (variant 0). Because [`Dispatcher::is`] matches concrete types by `zx_obj_type_t`, this macro
/// must only be used for the base struct of a given `$obj_type`, not for a narrower subclass that
/// shares an object type with a distinct sibling or base class.
macro_rules! define_dispatcher {
    (
        @base
        $(#[$meta:meta])* $vis:vis struct $type:ident,
        $state:ident,
        $obj_type:expr,
        $lock_class:ty,
        $($lock_field:tt)+
    ) => {
        $(#[$meta])*
        #[pin_init::pin_data(PinnedDrop)]
        #[repr(C, align(8))]
        $vis struct $type {
            /// Embedded `Dispatcher` base at offset 0.
            #[pin]
            base: $crate::object::Dispatcher,
            /// Concrete dispatcher state, dropped before `base` in `PinnedDrop` so `base`
            /// (`kind_canary`, `koid`, etc.) stays valid while `$state::drop` runs.
            #[pin]
            state: core::mem::ManuallyDrop<$state>,
        }

        ::zr::static_assert!(core::mem::offset_of!($type, base) == 0);
        ::zr::static_assert!(
            core::mem::align_of::<$type>() >= core::mem::align_of::<$crate::object::Dispatcher>()
        );

        #[pin_init::pinned_drop]
        impl pin_init::PinnedDrop for $type {
            fn drop(self: core::pin::Pin<&mut Self>) {
                let this = self.project();
                // Drop `state` before `base` (`Dispatcher`) so `kind_canary` and base fields
                // remain valid while `$state::drop` runs, matching reverse-member teardown order.
                // SAFETY: `state` was initialized in place and is never accessed again after this
                // drop.
                unsafe { core::mem::ManuallyDrop::drop(this.state.get_unchecked_mut()) };
            }
        }

        impl core::ops::Deref for $type {
            type Target = $crate::object::Dispatcher;
            #[inline]
            fn deref(&self) -> &Self::Target {
                &self.base
            }
        }

        impl fbl::HasRefCount for $type {
            #[inline]
            fn ref_count(&self) -> &fbl::RefCounted {
                self.base.ref_count()
            }
        }

        impl fbl::HasRefCountUpgradeable for $type {}

        // SAFETY: `base` is at offset 0 of `$type` and shares its `RefCounted` and deferred
        // deletion lifecycle, so forwarding `recycle` to `<Dispatcher as Recyclable>::recycle`
        // enqueues `$type` for deferred teardown via `Dispatcher::destroy_deferred`.
        unsafe impl fbl::Recyclable for $type {
            /// # Safety
            ///
            /// Per [`fbl::Recyclable::recycle`], `ptr` must point to a uniquely owned
            /// (`refcount == 0`) `Self` allocation with full-allocation provenance whose
            /// reference count has reached zero, and must not be used after this call.
            #[inline]
            unsafe fn recycle(ptr: core::ptr::NonNull<Self>) {
                // SAFETY: Caller guarantees `ptr` points to a uniquely owned (`refcount == 0`)
                // `$type`, whose offset-0 `base` is its `Dispatcher`.
                unsafe {
                    <$crate::object::Dispatcher as fbl::Recyclable>::recycle(ptr.cast());
                }
            }
        }

        // SAFETY: `allocate_uninit` allocates via `allocate_exposed::<Self>()` and
        // `recycle_uninit` frees the uninitialized `kalloc::Box<MaybeUninit<Self>>` if
        // initialization fails before adoption.
        unsafe impl fbl::UninitRecyclable for $type {
            fn allocate_uninit(
            ) -> Result<core::ptr::NonNull<core::mem::MaybeUninit<Self>>, kalloc::AllocError> {
                $crate::object::dispatcher::allocate_exposed::<Self>()
            }

            /// # Safety
            ///
            /// Per [`fbl::UninitRecyclable::recycle_uninit`], `ptr` must point to a uniquely
            /// owned uninitialized allocation returned by [`Self::allocate_uninit`] that was
            /// never adopted, and must not be used after this call.
            unsafe fn recycle_uninit(ptr: core::ptr::NonNull<core::mem::MaybeUninit<Self>>) {
                // SAFETY: `ptr` came from `allocate_exposed::<Self>()`
                // (`kalloc::Box::into_non_null`) and was not adopted.
                drop(unsafe { kalloc::Box::from_non_null(ptr) });
            }
        }

        impl $crate::object::dispatcher::sealed::Sealed for $type {}

        // SAFETY: `$type` is a `#[repr(C, align(8))]` struct embedding `Dispatcher` at offset 0
        // (verified by `static_assert!`), allocated via `allocate_exposed`, `TYPE` is
        // `Some($obj_type)`, `LockClass` is the `DispatcherImpl::get_lock()` lock class, and
        // `dispatcher(&self)` returns `core::ptr::from_ref(&self.base)`.
        unsafe impl $crate::object::DispatcherOps for $type {
            const TYPE: Option<zx_types::zx_obj_type_t> = Some($obj_type);
            type LockClass = $lock_class;

            #[inline]
            fn dispatcher(&self) -> *const $crate::object::Dispatcher {
                core::ptr::from_ref(&self.base)
            }

            // `$type` is the concrete type of every kind of dispatcher it can refer to, so there
            // is no need to dispatch on the kind.
            #[inline]
            fn on_zero_handles(&self) {
                <Self as $crate::object::DispatcherImpl>::on_zero_handles(self);
            }

            #[inline]
            fn update_state_with_strobe(&self, clear_mask: u32, set_mask: u32, strobe_mask: u32) {
                // SAFETY: `<Self as DispatcherImpl>::get_lock(self)` returns `self`'s own lock.
                unsafe {
                    self.base.update_state_with_lock(
                        || <Self as $crate::object::DispatcherImpl>::get_lock(self),
                        clear_mask,
                        set_mask,
                        strobe_mask,
                    );
                }
            }
        }

        impl $crate::object::DispatcherSubtype for $type {
            const KIND: $crate::object::DispatcherKind =
                $crate::object::DispatcherKind::from_obj_type($obj_type);
        }

        impl $type {
            /// Returns a reference to the underlying state object.
            #[inline]
            pub fn state(&self) -> &$state {
                &self.state
            }

            /// Returns the lock guarding this dispatcher's state.
            #[inline]
            pub(super) fn get_lock(&self) -> &$crate::ksync_kernel::TrackedCriticalMutex {
                let lock_ref: &ksync::KMutex<
                    $lock_class,
                    $crate::ksync_kernel::TrackedCriticalMutex,
                > = &self.state().$($lock_field)+;
                lock_ref.raw_mutex()
            }

            /// Allocates and pin-initializes a new `$type` on the kernel heap with initial
            /// `signals` and state initializer built by `state_init`.
            pub(super) fn alloc_with_state<I>(
                signals: zx_types::zx_signals_t,
                state_init: impl FnOnce(*const Self, &$crate::object::Dispatcher) -> I,
            ) -> Result<fbl::RefPtr<Self>, zx_status::Status>
            where
                I: pin_init::PinInit<$state, core::convert::Infallible>,
            {
                // SAFETY: `RefPtr::pin_init` allocates `slot` via `allocate_exposed::<Self>()`,
                // exposing full-allocation provenance. `init_in_place` initializes `base` with
                // `<Self as DispatcherSubtype>::KIND` and then pin-initializes `state` in place;
                // both initializers are infallible.
                let init = unsafe {
                    Self::init_in_place(
                        <Self as $crate::object::DispatcherSubtype>::KIND,
                        signals,
                        state_init,
                    )
                };
                fbl::RefPtr::pin_init(init).map_err(|_| zx_status::Status::NO_MEMORY)
            }

            /// Returns a `PinInit` that initializes `base` (with `kind` and `signals`) and then
            /// pin-initializes `state` in place using `state_init`.
            ///
            /// # Safety
            ///
            /// `kind` must match the enclosing concrete dispatcher allocation (`Self`, or a
            /// `#[repr(C)]` subtype embedding `Self` at offset 0 such as
            /// `MemoryStallEventDispatcher`) allocated via `allocate_exposed`.
            pub(super) unsafe fn init_in_place<I>(
                kind: $crate::object::DispatcherKind,
                signals: zx_types::zx_signals_t,
                state_init: impl FnOnce(*const Self, &$crate::object::Dispatcher) -> I,
            ) -> impl pin_init::PinInit<Self, core::convert::Infallible>
            where
                I: pin_init::PinInit<$state, core::convert::Infallible>,
            {
                // SAFETY: Caller guarantees `kind` matches the enclosing allocation whose
                // provenance was exposed by `allocate_exposed`. We initialize `base` first, then
                // pass `(slot, &*base_ptr)` to `state_init` and pin-initialize `state`; both
                // initializers are infallible so every field is initialized on `Ok(())`.
                unsafe {
                    pin_init::pin_init_from_closure(move |slot: *mut Self| {
                        let base_ptr = &raw mut (*slot).base;
                        let Ok(()) = $crate::object::Dispatcher::init(kind, signals)
                            .__pinned_init(base_ptr);
                        let state_ptr = (&raw mut (*slot).state).cast::<$state>();
                        let Ok(()) =
                            state_init(slot.cast_const(), &*base_ptr).__pinned_init(state_ptr);
                        Ok::<(), core::convert::Infallible>(())
                    })
                }
            }
        }
    };
    ($(#[$meta:meta])* $vis:vis struct $type:ident, $state:ident, $obj_type:expr $(,)?) => {
        paste::paste! {
            $crate::object::dispatcher::define_dispatcher!(
                @base
                $(#[$meta])* $vis struct $type,
                $state,
                $obj_type,
                [<$state LockClass>],
                lock
            );
        }
    };
}
pub(crate) use define_dispatcher;

/// Helper macro to declare concrete peered [`Dispatcher`] structs and implement common dispatcher
/// traits, state access methods, and peered operations (`init_peer`, `get_related_koid`,
/// `user_signal_self`, `user_signal_peer`, `on_zero_handles`).
///
/// It also implements `DispatcherImpl` with those operations, and with the methods given in
/// `dispatcher_impl`, if any. If `on_zero_handles_unlocked` is given, it is invoked at the end of
/// `on_zero_handles` after the peer mutex has been released. Peered dispatchers are waitable.
macro_rules! define_peered_dispatcher {
    (
        $(#[$meta:meta])* $vis:vis struct $type:ident,
        $state:ident,
        $obj_type:expr,
        allowed_signals: $allowed_signals:expr
        $(, on_zero_handles_unlocked: $on_zero_handles_unlocked:expr)?
        $(, dispatcher_impl: { $($dispatcher_impl:tt)* })? $(,)?
    ) => {
        $crate::object::dispatcher::define_dispatcher!(
            @base
            $(#[$meta])* $vis struct $type,
            $state,
            $obj_type,
            $crate::object::dispatcher::PeerHolderMuClass<$type>,
            peered.holder.mu
        );

        impl $crate::object::DispatcherImpl for $type {
            #[inline]
            fn get_lock(&self) -> &$crate::ksync_kernel::TrackedCriticalMutex {
                $type::get_lock(self)
            }

            #[inline]
            fn get_related_koid(&self) -> zx_types::zx_koid_t {
                $type::get_related_koid(self)
            }

            #[inline]
            fn is_waitable(&self) -> bool {
                Self::IS_WAITABLE
            }

            #[inline]
            fn user_signal_self(
                &self,
                clear_mask: u32,
                set_mask: u32,
            ) -> Result<(), zx_status::Status> {
                $type::user_signal_self(self, clear_mask, set_mask)
            }

            #[inline]
            fn user_signal_peer(
                &self,
                clear_mask: u32,
                set_mask: u32,
            ) -> Result<(), zx_status::Status> {
                $type::user_signal_peer(self, clear_mask, set_mask)
            }

            #[inline]
            fn on_zero_handles(&self) {
                $type::on_zero_handles(self);
            }

            $($($dispatcher_impl)*)?
        }

        impl $type {
            /// Peered dispatchers support waiting on signals.
            pub(crate) const IS_WAITABLE: bool = true;

            /// Initializes the peer reference and peer KOID.
            pub(crate) fn init_peer(&self, peer: fbl::RefPtr<Self>) {
                let peer_koid = peer.get_koid();
                ksync::lock!(let mut guard = self.state().peered.lock());
                *guard.as_mut().peer_mut() = Some(peer);
                self.state().peered.set_peer_koid(peer_koid);
            }

            /// Returns the related KOID of the peer dispatcher.
            #[inline]
            pub fn get_related_koid(&self) -> zx_types::zx_koid_t {
                self.state().peered.peer_koid()
            }

            /// Signals this dispatcher endpoint.
            // Not inlined: acquiring the peer mutex would otherwise inline into
            // `Dispatcher::visit<UserSignalSelf>`, adding a stack frame and callee-saved spills
            // to every `zx_object_signal` call regardless of object type.
            #[inline(never)]
            pub fn user_signal_self(
                &self,
                clear_mask: u32,
                set_mask: u32,
            ) -> Result<(), zx_status::Status> {
                if (set_mask & !$allowed_signals) != 0 || (clear_mask & !$allowed_signals) != 0 {
                    return Err(zx_status::Status::INVALID_ARGS);
                }
                ksync::lock!(let guard = self.state().peered.lock());
                // SAFETY: `guard` holds `self`'s shared `PeerHolder` mutex.
                unsafe {
                    self.update_state_locked(guard.token(), clear_mask, set_mask);
                }
                Ok(())
            }

            /// Signals the peer dispatcher endpoint.
            // Not inlined: acquiring the peer mutex would otherwise inline into
            // `Dispatcher::visit<UserSignalPeer>`, adding a stack frame and callee-saved spills
            // to every `zx_object_signal_peer` call regardless of object type.
            #[inline(never)]
            pub fn user_signal_peer(
                &self,
                clear_mask: u32,
                set_mask: u32,
            ) -> Result<(), zx_status::Status> {
                if (set_mask & !$allowed_signals) != 0 || (clear_mask & !$allowed_signals) != 0 {
                    return Err(zx_status::Status::INVALID_ARGS);
                }
                ksync::lock!(let guard = self.state().peered.lock());
                let peer = guard.peer().as_ref().ok_or(zx_status::Status::PEER_CLOSED)?;
                // SAFETY: `peer` is the paired endpoint sharing the `PeerHolder` mutex held by
                // `guard`.
                unsafe {
                    peer.update_state_locked(guard.token(), clear_mask, set_mask);
                }
                Ok(())
            }

            /// Handles zero handles condition by clearing the peer reference and calling
            /// `on_zero_handles_locked` on self and `on_peer_zero_handles_locked` on peer.
            // Not inlined: acquiring the peer mutex would otherwise inline into
            // `Dispatcher::visit<OnZeroHandles>`, adding a stack frame to every last-handle close.
            #[inline(never)]
            pub fn on_zero_handles(&self) {
                let peer = {
                    ksync::lock!(let mut guard = self.state().peered.lock());
                    let peer = guard.as_mut().peer_mut().take();
                    self.on_zero_handles_locked(guard.as_mut().token_mut());

                    if let Some(ref peer) = peer {
                        // SAFETY: `peer` is the paired endpoint sharing the same `PeerHolder` mutex
                        // held by `guard`.
                        unsafe {
                            *peer
                                .state()
                                .peered
                                .guard_mu_mut(guard.as_mut().token_mut())
                                .peer_mut() = None;
                        }
                        peer.on_peer_zero_handles_locked(guard.as_mut().token_mut());
                    }
                    peer
                };
                drop(peer);
                $(($on_zero_handles_unlocked)(self);)?
            }
        }
    };
}
pub(crate) use define_peered_dispatcher;

/// Type-erased lock class used by [`Dispatcher`] when locking through
/// [`DispatcherImpl::get_lock`].
///
/// The concrete subclass's runtime lockdep `LockClassId` is stored inside its
/// [`TrackedCriticalMutex`] when initialized by `KMutex::init`, so locking through this
/// transparent wrapper preserves per-subclass lockdep validation.
struct DispatcherLockClass;

impl lockdep::LockClass for DispatcherLockClass {
    const ID: *mut core::ffi::c_void = core::ptr::null_mut();
    const FLAGS: lockdep::LockFlags = TrackedCriticalMutex::LOCK_FLAGS;
}

// Counts the number of times a dispatcher has been created and destroyed.
define_kcounter!(DISPATCHER_CREATE_COUNT, "dispatcher.create", Sum);
define_kcounter!(DISPATCHER_DESTROY_COUNT, "dispatcher.destroy", Sum);

/// Base struct for all kernel objects that can be exposed to user-mode via the syscall API and
/// referenced by handles.
///
/// It implements intrusive reference counting (`HasRefCount`, `HasRefCountUpgradeable`) because
/// handles are abstractions to multiple references from user mode or kernel mode that control the
/// lifetime of the object.
///
/// It implements `Recyclable` because upon final release on `RefPtr` it enqueues itself onto the
/// current thread's [`deferred_deleter`](crate::kernel::deferred_deleter) queue to unwind
/// recursive destruction iteratively without overflowing the kernel stack.
///
/// Every concrete dispatcher struct embeds this struct at offset 0 via [`define_dispatcher!`] or
/// [`define_peered_dispatcher!`].
#[pin_data(PinnedDrop)]
#[repr(C, align(8))]
pub struct Dispatcher {
    /// Intrusive reference count shared across `RefPtr<Dispatcher>` and concrete `RefPtr<T>`.
    ref_count: RefCounted,
    /// Holds the kind of this dispatcher in the low byte and `DISPATCHER_KIND_CANARY_MAGIC` in the
    /// upper three bytes, guarding against using a corrupt or destroyed dispatcher. Wrapped in
    /// [`UnsafeCell`] alongside every other field so [`Dispatcher`] carries zero `Freeze` bytes;
    /// initialized by `Dispatcher::init` and zeroed in `PinnedDrop`.
    kind_canary: UnsafeCell<u32>,
    /// Immutable kernel object ID. Wrapped in [`UnsafeCell`] alongside every other field so
    /// [`Dispatcher`] carries zero `Freeze` bytes (required when `JobDispatcher` traverses raw
    /// child lists whose elements may concurrently be entering deferred teardown).
    koid: UnsafeCell<zx_koid_t>,
    /// Number of live handles referring to this dispatcher.
    handle_count: AtomicU32,
    /// Set of currently active signals.
    ///
    /// All accesses use acquire/release memory ordering (`Acquire` for loads, `AcqRel` for RMWs).
    /// Clearing signals may run lock-free; raising signals, notifying observers, and adding,
    /// removing, or canceling observers require holding `self.get_lock()` so that when the lock is
    /// not held there are no observers in `observers` matching any active signal.
    signals: AtomicU32,
    /// List of observers watching for changes in signals on this dispatcher, guarded by
    /// `self.get_lock()`.
    // Safety invariant: Initialized in place by `Dispatcher::init`, destroyed while empty under
    // exclusive ownership in `PinnedDrop`, and otherwise accessed only while holding
    // `self.get_lock()`. Every linked entry is a non-null, pinned `*mut SignalObserver` with
    // whole-allocation provenance for its concrete observer subtype.
    #[pin]
    observers: UnsafeCell<DoublyLinkedList<*mut SignalObserver>>,
    /// Singly-linked node used by unified deferred object destruction.
    // Safety invariant: Initialized to `UNQUEUED` in `Dispatcher::init`, stays `UNQUEUED` while
    // `ref_count > 0`, is enqueued at most once on the `1 -> 0` transition under unique ownership
    // in `<Dispatcher as Recyclable>::recycle`, and is unlinked back to `UNQUEUED` before
    // `Dispatcher::destroy_deferred` runs concrete teardown.
    #[pin]
    delete_node: DeferredDeleteNode,
}

zr::static_assert_size_and_align!(Dispatcher, 40, 8);
zr::static_assert!(core::mem::offset_of!(Dispatcher, ref_count) == 0);
zr::static_assert!(core::mem::offset_of!(Dispatcher, kind_canary) == 4);
// SAFETY: Every mutable field of `Dispatcher` is either atomic (`ref_count`, `handle_count`,
// `signals`), synchronized by `self.get_lock()` (`observers`), or mutated only under exclusive
// construction/destruction (`kind_canary`, `delete_node`), while `koid` is immutable after
// construction.
unsafe impl Send for Dispatcher {}
// SAFETY: Concurrent shared access through `&Dispatcher` synchronizes all reads and writes via
// atomics (`ref_count`, `handle_count`, `signals`) or `self.get_lock()` (`observers`).
unsafe impl Sync for Dispatcher {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<Dispatcher>;
};

impl HasRefCount for Dispatcher {
    #[inline]
    fn ref_count(&self) -> &RefCounted {
        &self.ref_count
    }
}

impl HasRefCountUpgradeable for Dispatcher {}

// The refcount of this object has reached zero: enqueue self onto the current thread's deferred
// deletion queue to avoid deep destructor recursion on the small kernel stack.
// SAFETY: `Dispatcher::recycle` enqueues `ptr` (an offset-0 `Dispatcher` pointer of a concrete
// dispatcher allocation created via `allocate_exposed`) onto the current thread's
// `DeferredDeleteScope` via `deferred_deleter::enqueue_dispatcher`, which later dispatches
// concrete teardown via `Dispatcher::destroy_deferred` after recovering whole-allocation
// provenance.
unsafe impl Recyclable for Dispatcher {
    /// Enqueues the `Dispatcher` whose final reference has been released onto the current thread's
    /// `DeferredDeleteScope` (or drains iteratively if no scope is active). Kept out of line so
    /// that the (cold) last-reference path does not bloat every `RefPtr<Dispatcher>` release site.
    ///
    /// # Safety
    ///
    /// See [`Recyclable::recycle`]: `ptr` must be non-null, properly aligned for `Dispatcher`,
    /// point to a live, initialized `Dispatcher` allocated for `Self::recycle` whose final strong
    /// reference has been released, and have no active aliasing `&mut` references to `*ptr`.
    ///
    /// # Panics
    ///
    /// Panics if the dispatcher's kind canary is corrupt, or in all build configurations if called
    /// when `blocking_disallowed()` (for example, from interrupt context). When no
    /// `DeferredDeleteScope` is installed on the calling thread, the synchronous fallback drains
    /// immediately and requires interrupts enabled (once the scheduler is active on the calling
    /// CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with concrete
    /// dispatcher destructors held; violating these requirements panics in debug builds or may
    /// deadlock.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: By `Recyclable::recycle`, `ptr` points to a live, initialized `Dispatcher` at
        // offset 0 of its concrete dispatcher allocation whose final strong reference was just
        // released, and `kind_canary` is immutable while live (so any concurrent zero-refcount
        // raw-list walker only forms shared references). The short-lived shared borrow ends before
        // enqueuing.
        unsafe { ptr.as_ref().assert_kind_canary() };
        // SAFETY: `ptr` points to a valid, live `Dispatcher`.
        let node = unsafe { Self::delete_node_raw(ptr) };
        // SAFETY: By `Recyclable::recycle` and `Dispatcher`'s type invariants, `ptr` is a valid,
        // 8-byte-aligned, uniquely owned (`refcount == 0`) offset-0 `Dispatcher` pointer of a
        // live, initialized heap-allocated concrete dispatcher (whose whole-allocation provenance
        // was exposed by `allocate_exposed`), with any concurrent zero-refcount walkers (such as
        // `JobDispatcher` raw child list traversals) restricted to shared references and
        // synchronized interior-mutable fields (`Dispatcher` has zero `Freeze` bytes) without
        // mutating immutable fields or calling `AddRef`, and `node` is its embedded `UNQUEUED`
        // `DeferredDeleteNode` whose ownership transfers to the deferred deletion queue. Live
        // `RefPtr<Dispatcher>` drops run on an initialized `Thread` (after
        // `construct_first_thread` / `create_idle_thread`), `enqueue_dispatcher` panics in all
        // build configurations if `blocking_disallowed()`, any active `DeferredDeleteScope` has no
        // aliasing Rust references (upheld by scope-entry contracts), and no-scope drops run in
        // drain-safe thread context (interrupts enabled once the scheduler is active and no
        // spinlocks, `ChainLockTransaction`, or conflicting locks held).
        unsafe { deferred_deleter::enqueue_dispatcher(ptr, node) };
    }
}

#[pinned_drop]
impl PinnedDrop for Dispatcher {
    fn drop(self: Pin<&mut Self>) {
        self.assert_kind_canary();
        let this = self.project();
        // SAFETY: `drop` holds exclusive access to `self`, so no concurrent observer registration
        // or notification can access `observers`.
        let observers_empty = unsafe { (*this.observers.as_ref().get_ref().get()).is_empty() };
        debug_assert!(observers_empty, "Dispatcher destroyed with active observers");
        // Zero the canary with a volatile write, matching `fbl::Canary` so the compiler cannot
        // elide the dead store before deallocation and use-after-free reads observe an invalid
        // canary.
        // SAFETY: `drop` holds exclusive access to `self.kind_canary`.
        unsafe {
            this.kind_canary.get().write_volatile(0);
        }
        DISPATCHER_DESTROY_COUNT.add(1);
    }
}

/// A concrete dispatcher class, which unlike the base [`Dispatcher`] has a kind of its own.
/// Implemented by the dispatcher definition macros.
pub trait DispatcherSubtype: DispatcherOps {
    /// The kind of this concrete dispatcher class.
    const KIND: DispatcherKind;
}

/// Gives access to the [`Dispatcher`] base of a concrete dispatcher, including through a
/// `&dyn DispatcherImpl`.
pub trait DispatcherBase {
    /// Returns the `Dispatcher` base of `self`.
    fn base(&self) -> &Dispatcher;
}

impl<T: core::ops::Deref<Target = Dispatcher>> DispatcherBase for T {
    #[inline]
    fn base(&self) -> &Dispatcher {
        self
    }
}

/// The behavior of a concrete dispatcher class. Every concrete dispatcher implements it.
///
/// Within `crate::object`, `Dispatcher::as_dyn` returns a `&dyn DispatcherImpl` for any
/// dispatcher, and `Dispatcher::visit` calls into it with static dispatch. The `Dispatcher`
/// methods of the same names (except `Dispatcher::is_waitable`, which checks a compile-time
/// bitmask derived from each concrete dispatcher's `IS_WAITABLE` constant) and
/// `DispatcherOps::on_zero_handles` dispatch to this trait through `Dispatcher::visit`.
///
/// An implementation that forwards to an inherent method of its concrete dispatcher must name that
/// method by path (`Self::get_name(self, out_name)`), never call it as `self.get_name(out_name)`.
/// If the concrete dispatcher has no inherent method of that name, the method call finds the
/// `Dispatcher` one through `Deref`, which dispatches back to the implementation and recurses
/// without end.
pub trait DispatcherImpl: DispatcherBase {
    /// Returns the lock protecting this dispatcher's signal/observer state and subtype state.
    fn get_lock(&self) -> &TrackedCriticalMutex;

    /// Returns the koid of the object this one is related to, such as the peer of a peered
    /// dispatcher or the process of a thread, or `ZX_KOID_INVALID`.
    #[inline]
    fn get_related_koid(&self) -> zx_koid_t {
        ZX_KOID_INVALID
    }

    /// Returns whether this dispatcher supports waiting on signals.
    ///
    /// Callers invoke this both before acquiring the dispatcher's `CriticalMutex` (for example, in
    /// `waitable_lock()`) and while holding it (for example, in `update_state_locked_raw`) or the
    /// handle table read lock (for example, in `make_port_observer`), so implementations must not
    /// acquire locks, block, or access lock-guarded state.
    fn is_waitable(&self) -> bool;

    /// Signals this dispatcher directly from user space (`zx_object_signal`).
    #[inline]
    fn user_signal_self(&self, clear_mask: u32, set_mask: u32) -> Result<(), Status> {
        user_signal_self_solo(self, clear_mask, set_mask, 0)
    }

    /// Signals this dispatcher's peer from user space (`zx_object_signal_peer`).
    ///
    /// Fails with `Status::NOT_SUPPORTED` for dispatchers that have no peer.
    #[inline]
    fn user_signal_peer(&self, _clear_mask: u32, _set_mask: u32) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Called when the last handle to this dispatcher goes away.
    #[inline]
    fn on_zero_handles(&self) {}

    /// Writes a null-terminated name of `ZX_MAX_NAME_LEN - 1` or fewer characters to `out_name`.
    ///
    /// Fails with `Status::WRONG_TYPE` for object types that don't have `ZX_PROP_NAME`.
    #[inline]
    fn get_name(&self, _out_name: &mut [u8; ZX_MAX_NAME_LEN]) -> Result<(), Status> {
        Err(Status::WRONG_TYPE)
    }

    /// Sets the name, truncated to `ZX_MAX_NAME_LEN - 1` characters and null-terminated.
    ///
    /// Fails with `Status::WRONG_TYPE` for object types that don't have `ZX_PROP_NAME`.
    #[inline]
    fn set_name(&self, _name: &[u8]) -> Result<(), Status> {
        Err(Status::WRONG_TYPE)
    }
}

/// Signals `disp` on behalf of [`DispatcherImpl::user_signal_self`], for dispatchers that have no
/// peer. User space may clear and set the signals in `ZX_USER_SIGNAL_ALL` and `extra_signals`.
///
/// Fails with `Status::NOT_SUPPORTED` if `disp` is not waitable, and with `Status::INVALID_ARGS`
/// if either mask holds any other signal.
#[inline]
pub(super) fn user_signal_self_solo<T: DispatcherImpl + ?Sized>(
    disp: &T,
    clear_mask: u32,
    set_mask: u32,
    extra_signals: zx_signals_t,
) -> Result<(), Status> {
    if !disp.is_waitable() {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    // Generic objects can set all USER_SIGNALs. Particular object types (events and
    // eventpairs) may be able to set more.
    let allowed_signals = ZX_USER_SIGNAL_ALL | extra_signals;
    if (set_mask & !allowed_signals) != 0 || (clear_mask & !allowed_signals) != 0 {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `disp.get_lock()` returns `disp`'s own lock for `disp`'s concrete class.
    unsafe {
        disp.base().update_state_with_lock(|| disp.get_lock(), clear_mask, set_mask, 0);
    }
    Ok(())
}

/// An operation that [`Dispatcher::visit`] applies to a dispatcher's concrete class.
pub(super) trait DispatcherVisitor<'a> {
    /// The result of the operation.
    type Output;

    /// Applies the operation to `disp`, a dispatcher of concrete class `T`.
    fn visit<T: DispatcherImpl + 'a>(self, disp: &'a T) -> Self::Output;
}

/// The visitors that dispatch the methods of [`Dispatcher`] and
/// [`DispatcherOps::on_zero_handles`] to the [`DispatcherImpl`] of a dispatcher's concrete class.
mod visitors {
    use super::{DispatcherImpl, DispatcherVisitor};
    use crate::ksync_kernel::TrackedCriticalMutex;
    use zx_status::Status;
    use zx_types::{ZX_MAX_NAME_LEN, zx_koid_t};

    /// Calls [`DispatcherImpl::get_lock`].
    pub(super) struct GetLock;

    impl<'a> DispatcherVisitor<'a> for GetLock {
        type Output = &'a TrackedCriticalMutex;

        #[inline]
        fn visit<T: DispatcherImpl + 'a>(self, disp: &'a T) -> &'a TrackedCriticalMutex {
            disp.get_lock()
        }
    }

    /// Calls [`DispatcherImpl::get_lock`] if [`DispatcherImpl::is_waitable`] is true.
    pub(super) struct GetWaitableLock;

    impl<'a> DispatcherVisitor<'a> for GetWaitableLock {
        type Output = Option<&'a TrackedCriticalMutex>;

        #[inline]
        fn visit<T: DispatcherImpl + 'a>(self, disp: &'a T) -> Option<&'a TrackedCriticalMutex> {
            disp.is_waitable().then(|| disp.get_lock())
        }
    }

    /// Calls [`DispatcherImpl::get_related_koid`].
    pub(super) struct GetRelatedKoid;

    impl DispatcherVisitor<'_> for GetRelatedKoid {
        type Output = zx_koid_t;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> zx_koid_t {
            disp.get_related_koid()
        }
    }

    /// Calls [`DispatcherImpl::user_signal_self`].
    pub(super) struct UserSignalSelf {
        pub(super) clear_mask: u32,
        pub(super) set_mask: u32,
    }

    impl DispatcherVisitor<'_> for UserSignalSelf {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.user_signal_self(self.clear_mask, self.set_mask)
        }
    }

    /// Calls [`DispatcherImpl::user_signal_peer`].
    pub(super) struct UserSignalPeer {
        pub(super) clear_mask: u32,
        pub(super) set_mask: u32,
    }

    impl DispatcherVisitor<'_> for UserSignalPeer {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.user_signal_peer(self.clear_mask, self.set_mask)
        }
    }

    /// Calls [`DispatcherImpl::on_zero_handles`].
    pub(super) struct OnZeroHandles;

    impl DispatcherVisitor<'_> for OnZeroHandles {
        type Output = ();

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) {
            disp.on_zero_handles();
        }
    }

    /// Calls [`DispatcherImpl::get_name`].
    pub(super) struct GetName<'a>(pub(super) &'a mut [u8; ZX_MAX_NAME_LEN]);

    impl DispatcherVisitor<'_> for GetName<'_> {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.get_name(self.0)
        }
    }

    /// Calls [`DispatcherImpl::set_name`].
    pub(super) struct SetName<'a>(pub(super) &'a [u8]);

    impl DispatcherVisitor<'_> for SetName<'_> {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.set_name(self.0)
        }
    }
}

/// Returns the value of the `DispatcherKind` with object type `obj_type` and variant `variant`.
const fn kind_value(obj_type: zx_obj_type_t, variant: u8) -> u8 {
    assert!(obj_type & !(DISPATCHER_KIND_OBJ_TYPE_MASK as zx_obj_type_t) == 0);
    assert!(variant <= u8::MAX >> DISPATCHER_KIND_VARIANT_SHIFT);
    (obj_type as u8) | (variant << DISPATCHER_KIND_VARIANT_SHIFT)
}

/// Expands to the variant of a `define_dispatcher_kinds!` entry, which defaults to 0.
macro_rules! kind_variant {
    () => {
        0
    };
    ($variant:expr) => {
        $variant
    };
}

/// Expands to the deferred destructor call for a `define_dispatcher_kinds!` entry.
macro_rules! kind_destroy_call {
    ($concrete:ident, $ptr:expr,) => {
        destroy_concrete_default::<$concrete>($ptr)
    };
    ($concrete:ident, $ptr:expr, $destroy:path) => {
        $destroy($ptr)
    };
}

/// Defines `DispatcherKind`, and everything else that depends on the set of kinds, from one list.
///
/// Each entry names a concrete dispatcher class without its `Dispatcher` suffix, its object type,
/// its variant if another class has the same object type, the concrete type that implements its
/// behavior, and an optional custom `[destroy: path]` function run before freeing.
macro_rules! define_dispatcher_kinds {
    (
        $(
            $kind:ident($obj_type:expr $(, $variant:expr)?) => $concrete:ident
                $([destroy: $destroy:path])?,
        )+
    ) => {
        /// Names the concrete class of a [`Dispatcher`].
        ///
        /// The low bits of a kind are the object type of its class, and the bits from
        /// `DISPATCHER_KIND_VARIANT_SHIFT` up tell apart classes that share an object type. Every
        /// `Dispatcher` stores its kind in a canary, where [`Dispatcher::kind`] reads it.
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum DispatcherKind {
            $(
                #[doc = concat!("A concrete `", stringify!($kind), "Dispatcher`.")]
                $kind = kind_value($obj_type, kind_variant!($($variant)?)),
            )+
        }

        impl DispatcherKind {
            /// Lookup table mapping each raw byte to its [`DispatcherKind`], if any, so
            /// [`Self::from_raw`] compiles to a single indexed byte load that inlines cleanly.
            const FROM_RAW: [Option<Self>; u8::MAX as usize + 1] = {
                let mut table = [None; u8::MAX as usize + 1];
                $(
                    table[Self::$kind as usize] = Some(Self::$kind);
                )+
                table
            };

            /// Number of kind values covered by each 64-bit word of the kind bitmasks.
            ///
            /// Because `DISPATCHER_KIND_VARIANT_SHIFT == 6`, all variant-0 kinds (the 31 base
            /// object types) have values in `0..64` and occupy the low word, while variant-1 kinds
            /// (currently only `MemoryStallEvent = 0x45`) have values in `64..128` and occupy the
            /// high word.
            const MASK_WORD_BITS: u8 = u64::BITS as u8;

            /// Exclusive upper bound on kind values covered by the two-word (`u128`) kind
            /// bitmasks.
            const MASK_MAX_KIND: u8 = u128::BITS as u8;

            /// Bitmask of all defined [`DispatcherKind`] values (`0..128`).
            const VALID_MASK: u128 = {
                let mut mask = 0u128;
                $(
                    assert!(
                        (Self::$kind as u32) < Self::MASK_MAX_KIND as u32,
                        "DispatcherKind value exceeds 128-bit mask capacity",
                    );
                    mask |= 1u128 << (Self::$kind as u8);
                )+
                mask
            };

            /// Low 64 bits of [`Self::VALID_MASK`], covering variant-0 kinds (`0..64`).
            const VALID_MASK_LO: u64 = Self::VALID_MASK as u64;

            /// High 64 bits of [`Self::VALID_MASK`], covering variant-1 kinds (`64..128`).
            const VALID_MASK_HI: u64 = (Self::VALID_MASK >> Self::MASK_WORD_BITS) as u64;

            /// Bitmask of waitable [`DispatcherKind`] values (`0..128`), derived from each
            /// concrete dispatcher's `IS_WAITABLE` constant.
            const WAITABLE_MASK: u128 = {
                let mut mask = 0u128;
                $(
                    assert!(
                        (Self::$kind as u32) < Self::MASK_MAX_KIND as u32,
                        "DispatcherKind value exceeds 128-bit mask capacity",
                    );
                    if $concrete::IS_WAITABLE {
                        mask |= 1u128 << (Self::$kind as u8);
                    }
                )+
                mask
            };

            /// Low 64 bits of [`Self::WAITABLE_MASK`], covering variant-0 kinds (`0..64`).
            const WAITABLE_MASK_LO: u64 = Self::WAITABLE_MASK as u64;

            /// High 64 bits of [`Self::WAITABLE_MASK`], covering variant-1 kinds (`64..128`).
            const WAITABLE_MASK_HI: u64 = (Self::WAITABLE_MASK >> Self::MASK_WORD_BITS) as u64;

            /// Returns whether dispatchers of this kind support waiting on signals.
            const fn is_waitable(self) -> bool {
                match self {
                    $(
                        Self::$kind => $concrete::IS_WAITABLE,
                    )+
                }
            }

            /// Returns the kind whose value is `raw`, or `None` if there is none.
            #[inline]
            pub const fn from_raw(raw: u8) -> Option<Self> {
                Self::FROM_RAW[raw as usize]
            }
        }

        /// A reference to a dispatcher as its concrete class, for code that handles each kind.
        /// Returned by [`Dispatcher::classify`].
        // Giving each variant its `DispatcherKind` discriminant lets `Dispatcher::classify` return
        // `(kind, self)` directly without a tag-remapping branch tree.
        #[repr(u8)]
        #[derive(Clone, Copy)]
        pub enum DispatcherRef<'a> {
            $(
                #[doc = concat!("A concrete `", stringify!($kind), "Dispatcher`.")]
                $kind(&'a $concrete) = DispatcherKind::$kind as u8,
            )+
        }

        impl Dispatcher {
            /// Returns this dispatcher as a trait object for its concrete class.
            ///
            /// The result is a two-word reference, for short-lived uses such as on the stack.
            /// References that other objects hold, like the one in `Handle`, stay thin
            /// `RefPtr<Dispatcher>`s.
            // TODO(https://fxbug.dev/591874786): Under x64 `-Zretpoline` (jump tables disabled),
            // LLVM cannot lower a 32-arm `match` returning PIC `.data.rel.ro` vtable pointers into
            // a lookup table, producing a binary-search branch tree on x64 and an indirect jump
            // table on arm64. Revisit with a kind-indexed table once `ptr_metadata` is stabilized
            // or if `as_dyn()` becomes hot.
            pub(super) fn as_dyn(&self) -> &dyn DispatcherImpl {
                match self.kind() {
                    $(
                        DispatcherKind::$kind => {
                            // SAFETY: `$concrete` is the concrete class (or offset-0 base class)
                            // of objects of this kind.
                            let concrete: &$concrete = unsafe { self.as_concrete_unchecked() };
                            concrete as &dyn DispatcherImpl
                        }
                    )+
                }
            }

            /// Applies `visitor` to this dispatcher's concrete class.
            ///
            /// The call to `visitor.visit()` is statically dispatched: each kind calls its own
            /// monomorphization.
            pub(super) fn visit<'a, V: DispatcherVisitor<'a>>(&'a self, visitor: V) -> V::Output {
                mod kind_raw {
                    use super::DispatcherKind;
                    paste::paste! {
                        $(
                            pub(super) const [<$kind:snake:upper>]: u8 =
                                DispatcherKind::$kind as u8;
                        )+
                    }
                }
                let value = self.read_kind_canary();
                let Some(raw) = DispatcherKind::raw_from_canary(value) else {
                    kind_canary_failed(value);
                };
                paste::paste! {
                    match raw {
                        $(
                            kind_raw::[<$kind:snake:upper>] => {
                                // SAFETY: `$concrete` is the concrete class (or offset-0 base
                                // class) of objects of this kind.
                                let concrete: &'a $concrete =
                                    unsafe { self.as_concrete_unchecked() };
                                visitor.visit(concrete)
                            }
                        )+
                        _ => kind_canary_failed(value),
                    }
                }
            }

            /// Returns this dispatcher as its concrete class.
            #[inline]
            pub fn classify(&self) -> DispatcherRef<'_> {
                match self.kind() {
                    $(
                        DispatcherKind::$kind => {
                            // SAFETY: `$concrete` is the concrete class (or offset-0 base class)
                            // of objects of this kind.
                            DispatcherRef::$kind(unsafe { self.as_concrete_unchecked() })
                        }
                    )+
                }
            }

            /// Destroys and frees `disp` (dispatching concrete destruction by `DispatcherKind`)
            /// after it has been unlinked from the deferred deletion queue.
            ///
            /// # Safety
            ///
            /// The caller must ensure:
            ///
            /// * `disp` is the offset-0 `Dispatcher` pointer of a concrete dispatcher allocation
            ///   created via [`allocate_exposed`].
            /// * The object's reference count has reached zero, the caller owns it exclusively,
            ///   and its embedded [`DeferredDeleteNode`] is unqueued.
            /// * Ownership is consumed: neither `disp` nor any pointer or reference derived from
            ///   it is used after this call.
            /// * The calling CPU's current `Thread` pointer is initialized (after
            ///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
            ///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active
            ///   on the calling CPU, and holds no spinlocks, `ChainLockTransaction`, or locks
            ///   conflicting with `disp`'s destructor.
            /// * Any `DeferredDeleteScope` installed on the calling thread has no aliasing Rust
            ///   references (`&` or `&mut`), since concrete destructors may transitively drop
            ///   other `Dispatcher`s (or `VmObject`s) and enqueue them via [`Recyclable::recycle`].
            pub(crate) unsafe fn destroy_deferred(disp: NonNull<Self>) {
                // Read `kind` while `*disp` is still alive, and drop the temporary `&Dispatcher`
                // before invoking the concrete destructor.
                // SAFETY: `disp` points to a live, uniquely owned `Dispatcher`.
                let kind = unsafe { disp.as_ref().kind() };
                // Recover whole-allocation provenance exposed by `allocate_exposed` so the
                // concrete destructor has provenance over the enclosing concrete allocation.
                let raw = NonNull::<Self>::with_exposed_provenance(disp.addr());
                match kind {
                    $(
                        DispatcherKind::$kind => {
                            // SAFETY: `kind` matches the concrete dispatcher class of `raw`, which
                            // was allocated via `allocate_exposed`, is uniquely owned at refcount
                            // 0, is unqueued, and will not be accessed again. Per `# Safety`, the
                            // caller guarantees an initialized current `Thread` in blockable
                            // thread context with interrupts enabled (once the scheduler is active
                            // on the calling CPU), no spinlocks, `ChainLockTransaction`, or
                            // conflicting locks held, and no aliasing Rust references (`&` or
                            // `&mut`) to any installed `DeferredDeleteScope`.
                            unsafe {
                                kind_destroy_call!($concrete, raw, $($destroy)?);
                            }
                        }
                    )+
                }
            }
        }

        // Each concrete dispatcher describes objects of its kind's object type.
        $(
            zr::static_assert!(matches!(
                <$concrete as DispatcherOps>::TYPE,
                Some(obj_type) if obj_type == DispatcherKind::$kind.obj_type()
            ));
            zr::static_assert!(matches!(
                <$concrete as DispatcherOps>::TYPE,
                Some(obj_type) if obj_type == <$concrete as DispatcherSubtype>::KIND.obj_type()
            ));
        )+
    };
}

define_dispatcher_kinds! {
    Process(ZX_OBJ_TYPE_PROCESS) => ProcessDispatcher
        [destroy: ProcessDispatcher::destroy_deferred],
    Thread(ZX_OBJ_TYPE_THREAD) => ThreadDispatcher,
    VmObject(ZX_OBJ_TYPE_VMO) => VmObjectDispatcher
        [destroy: VmObjectDispatcher::destroy_deferred],
    Channel(ZX_OBJ_TYPE_CHANNEL) => ChannelDispatcher,
    Event(ZX_OBJ_TYPE_EVENT) => EventDispatcher,
    Port(ZX_OBJ_TYPE_PORT) => PortDispatcher,
    Interrupt(ZX_OBJ_TYPE_INTERRUPT) => InterruptDispatcher
        [destroy: InterruptDispatcher::destroy_deferred],
    Log(ZX_OBJ_TYPE_DEBUGLOG) => LogDispatcher [destroy: LogDispatcher::destroy_deferred],
    Socket(ZX_OBJ_TYPE_SOCKET) => SocketDispatcher,
    Resource(ZX_OBJ_TYPE_RESOURCE) => ResourceDispatcher
        [destroy: ResourceDispatcher::destroy_deferred],
    EventPair(ZX_OBJ_TYPE_EVENTPAIR) => EventPairDispatcher,
    Job(ZX_OBJ_TYPE_JOB) => JobDispatcher [destroy: JobDispatcher::destroy_deferred],
    VmAddressRegion(ZX_OBJ_TYPE_VMAR) => VmAddressRegionDispatcher,
    Fifo(ZX_OBJ_TYPE_FIFO) => FifoDispatcher,
    Guest(ZX_OBJ_TYPE_GUEST) => GuestDispatcher,
    Vcpu(ZX_OBJ_TYPE_VCPU) => VcpuDispatcher,
    Timer(ZX_OBJ_TYPE_TIMER) => TimerDispatcher,
    Iommu(ZX_OBJ_TYPE_IOMMU) => IommuDispatcher,
    BusTransactionInitiator(ZX_OBJ_TYPE_BTI) => BusTransactionInitiatorDispatcher,
    Profile(ZX_OBJ_TYPE_PROFILE) => ProfileDispatcher,
    PinnedMemoryToken(ZX_OBJ_TYPE_PMT) => PinnedMemoryTokenDispatcher,
    SuspendToken(ZX_OBJ_TYPE_SUSPEND_TOKEN) => SuspendTokenDispatcher,
    Pager(ZX_OBJ_TYPE_PAGER) => PagerDispatcher,
    Exception(ZX_OBJ_TYPE_EXCEPTION) => ExceptionDispatcher,
    Clock(ZX_OBJ_TYPE_CLOCK) => ClockDispatcher,
    Stream(ZX_OBJ_TYPE_STREAM) => StreamDispatcher,
    Msi(ZX_OBJ_TYPE_MSI) => MsiDispatcher,
    IoBuffer(ZX_OBJ_TYPE_IOB) => IoBufferDispatcher
        [destroy: IoBufferDispatcher::destroy_deferred],
    Counter(ZX_OBJ_TYPE_COUNTER) => CounterDispatcher,
    IoBufferSharedRegion(ZX_OBJ_TYPE_IOB_SHARED_REGION) => IoBufferSharedRegionDispatcher,
    Sampler(ZX_OBJ_TYPE_SAMPLER) => SamplerDispatcher,
    // A `MemoryStallEventDispatcher` embeds `EventDispatcher` at offset 0.
    MemoryStallEvent(ZX_OBJ_TYPE_EVENT, DISPATCHER_KIND_VARIANT_MEMORY_STALL_EVENT) =>
        EventDispatcher [destroy: MemoryStallEventDispatcher::destroy_deferred],
}

impl DispatcherKind {
    /// Returns the object type of dispatchers of this kind.
    #[inline]
    pub const fn obj_type(self) -> zx_obj_type_t {
        (self as u8 & DISPATCHER_KIND_OBJ_TYPE_MASK) as zx_obj_type_t
    }

    /// Returns the kind of the class that is the only one with object type `obj_type`, that is,
    /// the kind with that object type and variant 0.
    ///
    /// # Panics
    ///
    /// Panics if there is no such kind. The dispatcher macros call this in constant context, where
    /// that is a compile error.
    pub(super) const fn from_obj_type(obj_type: zx_obj_type_t) -> Self {
        match Self::from_raw(kind_value(obj_type, 0)) {
            Some(kind) => kind,
            None => panic!("no dispatcher kind has this object type"),
        }
    }

    /// Validates the magic prefix of a kind canary `value` and returns its low kind byte, or
    /// `None` if the magic prefix does not match.
    #[inline]
    const fn raw_from_canary(value: u32) -> Option<u8> {
        if value & DISPATCHER_KIND_CANARY_MAGIC_MASK != DISPATCHER_KIND_CANARY_MAGIC {
            return None;
        }
        Some((value & !DISPATCHER_KIND_CANARY_MAGIC_MASK) as u8)
    }

    /// Returns the kind held in `value`, the value of a kind canary, or `None` if the magic part
    /// of `value` is wrong or its low byte is not a kind.
    #[inline]
    const fn from_canary(value: u32) -> Option<Self> {
        match Self::raw_from_canary(value) {
            Some(raw) => Self::from_raw(raw),
            None => None,
        }
    }

    /// Tests `bit_offset` against one 64-bit half of the validity and waitability bitmasks,
    /// returning `None` if `bit_offset` does not correspond to a defined [`DispatcherKind`].
    #[inline]
    const fn is_waitable_in_word(
        valid_word: u64,
        waitable_word: u64,
        bit_offset: u8,
    ) -> Option<bool> {
        debug_assert!(bit_offset < Self::MASK_WORD_BITS);
        let kind_bit = 1u64 << bit_offset;
        // Reject undefined kind bytes inside `0..128` (such as `ZX_OBJ_TYPE_NONE == 0` or gaps in
        // object-type numbering) so corrupted canaries panic just like `Dispatcher::kind()`.
        if valid_word & kind_bit == 0 {
            return None;
        }
        Some(waitable_word & kind_bit != 0)
    }

    /// Validates `raw_kind` and returns whether that [`DispatcherKind`] supports waiting on
    /// signals, or `None` if `raw_kind` is not a defined kind.
    ///
    /// Uses two 64-bit compile-time bitmasks (`VALID_MASK_{LO,HI}` and `WAITABLE_MASK_{LO,HI}`)
    /// rather than dispatching through [`Dispatcher::visit`] or matching on `DispatcherKind`.
    /// Because `MemoryStallEvent` has raw kind `0x45` (`>= 64`), a 32-arm switch misses LLVM's
    /// 64-bit switch bitmask optimization and lowers to a `.rodata` jump table on arm64 or a
    /// branch tree under x64 `-Zretpoline`. Splitting the 128-bit masks at `MASK_WORD_BITS` (64)
    /// keeps the common variant-0 path (`0..64`) to direct 64-bit bit tests with no table load
    /// or indirect branch.
    #[inline]
    const fn is_waitable_raw(raw_kind: u8) -> Option<bool> {
        if raw_kind < Self::MASK_WORD_BITS {
            // Variant 0 (0..64): all 31 base object types.
            Self::is_waitable_in_word(Self::VALID_MASK_LO, Self::WAITABLE_MASK_LO, raw_kind)
        } else if raw_kind < Self::MASK_MAX_KIND {
            // Variant 1 (64..128): currently only `MemoryStallEvent` (`0x45`).
            Self::is_waitable_in_word(
                Self::VALID_MASK_HI,
                Self::WAITABLE_MASK_HI,
                raw_kind - Self::MASK_WORD_BITS,
            )
        } else {
            // Variants 2 and 3 (128..256): no kinds are defined (asserted in `VALID_MASK`).
            None
        }
    }
}

zr::static_assert!(core::mem::size_of::<DispatcherKind>() == 1);
zr::static_assert!(core::mem::size_of::<Option<DispatcherKind>>() == 1);
zr::static_assert!(DISPATCHER_KIND_VARIANT_SHIFT < u8::BITS);
zr::static_assert!(ZX_OBJ_TYPE_UPPER_BOUND <= 1 << DISPATCHER_KIND_VARIANT_SHIFT);
zr::static_assert!(
    DISPATCHER_KIND_VARIANT_MEMORY_STALL_EVENT <= u8::MAX >> DISPATCHER_KIND_VARIANT_SHIFT
);
zr::static_assert!(
    DISPATCHER_KIND_CANARY_MAGIC == fbl::magic(b"DISP") & DISPATCHER_KIND_CANARY_MAGIC_MASK
);
zr::static_assert!(!DISPATCHER_KIND_CANARY_MAGIC_MASK == u8::MAX as u32);
// The 64-bit bitmask word boundary matches the variant bit, so all variant-0 kinds fit in the
// low 64-bit word and variant-1 kinds fit in the high 64-bit word.
zr::static_assert!(1u32 << DISPATCHER_KIND_VARIANT_SHIFT == DispatcherKind::MASK_WORD_BITS as u32);
// Every waitable kind must also be a valid kind.
zr::static_assert!(DispatcherKind::WAITABLE_MASK & !DispatcherKind::VALID_MASK == 0);
// Exhaustively verify that `is_waitable_raw` agrees with `from_raw` and `is_waitable` for every
// possible raw kind byte (`0..=255`).
zr::static_assert!({
    let mut raw: u16 = 0;
    let mut all_match = true;
    while raw <= u8::MAX as u16 {
        let actual = DispatcherKind::is_waitable_raw(raw as u8);
        let expected = match DispatcherKind::from_raw(raw as u8) {
            Some(kind) => Some(kind.is_waitable()),
            None => None,
        };
        let matches = match (actual, expected) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        if !matches {
            all_match = false;
        }
        raw += 1;
    }
    all_match
});
// References that other objects hold, like the one in `Handle`, stay one word; references to the
// concrete class (`&dyn DispatcherImpl` and `DispatcherRef`) take two.
zr::static_assert!(core::mem::size_of::<RefPtr<Dispatcher>>() == core::mem::size_of::<usize>());
zr::static_assert!(
    core::mem::size_of::<&dyn DispatcherImpl>() == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<DispatcherRef<'static>>() == 2 * core::mem::size_of::<usize>()
);

/// Panics with the message of a failed `fbl::Canary` check.
#[cold]
#[inline(never)]
fn kind_canary_failed(observed: u32) -> ! {
    panic!(
        "Invalid canary (expt: {:06x}xx, got: {:08x})",
        DISPATCHER_KIND_CANARY_MAGIC >> 8,
        observed
    );
}

impl Dispatcher {
    /// Initializes a [`Dispatcher`] in place with concrete `kind` and initial `signals`.
    ///
    /// # Safety
    ///
    /// Safe [`Dispatcher`] methods (such as `classify`, `downcast`, `get_lock`,
    /// `get_related_koid`, `user_signal_self`, and `get_name`) and [`Recyclable::recycle`]
    /// dispatch on `kind` to cast `&Dispatcher` to the concrete subclass or destructor. The caller
    /// must ensure either:
    ///
    /// - The returned [`PinInit`] initializes offset-0 storage of a pinned, live concrete
    ///   dispatcher allocation matching `kind` created via [`allocate_exposed`]; or
    /// - When used in tests on standalone `Dispatcher` storage without an enclosing concrete
    ///   subclass allocation, no concrete state-accessing methods or [`Recyclable::recycle`] are
    ///   ever invoked on the initialized [`Dispatcher`].
    #[inline]
    pub(super) unsafe fn init(
        kind: DispatcherKind,
        signals: zx_signals_t,
    ) -> impl PinInit<Self, Infallible> {
        let canary = DISPATCHER_KIND_CANARY_MAGIC | kind as u32;
        pin_init!(Self {
            ref_count: RefCounted::new(),
            kind_canary: UnsafeCell::new(canary),
            koid: UnsafeCell::new(crate::kernel::koid::generate()),
            handle_count: AtomicU32::new(0),
            signals: AtomicU32::new(signals),
            observers <- UnsafeCell::pin_init(DoublyLinkedList::new()),
            delete_node: DeferredDeleteNode::new(),
            _: {
                // The creation counter is bumped only when the initializer is applied: a `PinInit`
                // dropped without being applied would otherwise count a create with no matching
                // destroy.
                DISPATCHER_CREATE_COUNT.add(1);
            },
        })
    }

    /// Reads the raw 32-bit kind canary of this `Dispatcher`.
    #[inline]
    fn read_kind_canary(&self) -> u32 {
        // SAFETY: `self.kind_canary` is initialized in `Dispatcher::init()` and is only mutated in
        // `Dispatcher::drop()` during exclusive destruction, so reading it from a live `&self`
        // never races with a write.
        unsafe { *self.kind_canary.get() }
    }

    /// Asserts that this dispatcher's kind canary magic is intact.
    #[inline]
    fn assert_kind_canary(&self) {
        // SAFETY: `self.kind_canary` is initialized in `Dispatcher::init()` and is only mutated in
        // `Dispatcher::drop()` during exclusive destruction. A volatile load matches
        // `fbl::Canary::assert` so the check is never elided on teardown or corruption checks.
        let value = unsafe { self.kind_canary.get().read_volatile() };
        if DispatcherKind::raw_from_canary(value).is_none() {
            kind_canary_failed(value);
        }
    }

    /// Views `lock` as a type-erased [`KMutex`] so `Dispatcher` methods can acquire it via
    /// `ksync::lock!` while preserving the concrete subclass's runtime lockdep `LockClassId`.
    #[inline]
    fn as_kmutex(
        lock: &TrackedCriticalMutex,
    ) -> &KMutex<DispatcherLockClass, TrackedCriticalMutex> {
        // SAFETY: `KMutex<DispatcherLockClass, TrackedCriticalMutex>` is `#[repr(transparent)]`
        // over `TrackedCriticalMutex`, and `KMutex::lock` reads the concrete subclass's runtime
        // `LockClassId` from inside `TrackedCriticalMutex`.
        unsafe {
            &*core::ptr::from_ref(lock).cast::<KMutex<DispatcherLockClass, TrackedCriticalMutex>>()
        }
    }

    /// Returns the lock guarding this dispatcher's signal/observer state and subtype state.
    pub(super) fn get_lock(&self) -> &TrackedCriticalMutex {
        self.visit(visitors::GetLock)
    }

    /// Returns this dispatcher's lock if it is waitable, or `None` otherwise, in a single kind
    /// dispatch.
    fn waitable_lock(&self) -> Option<&TrackedCriticalMutex> {
        self.visit(visitors::GetWaitableLock)
    }

    /// Returns the kind of this Dispatcher, which names its concrete class.
    ///
    /// # Panics
    ///
    /// Panics like a failed `fbl::Canary` check if the kind canary does not hold the magic and a
    /// valid kind, that is, if this Dispatcher is corrupt or has been destroyed.
    #[inline]
    pub fn kind(&self) -> DispatcherKind {
        let value = self.read_kind_canary();
        match DispatcherKind::from_canary(value) {
            Some(kind) => kind,
            None => kind_canary_failed(value),
        }
    }

    /// Returns `self` as a reference to the concrete dispatcher type `T`.
    ///
    /// # Safety
    ///
    /// `T` must describe the concrete object `self` is the offset-0 base of: either `Dispatcher`
    /// itself, the concrete class of `self.kind()`, or an offset-0 base class (such as
    /// `EventDispatcher` for `MemoryStallEventDispatcher`) allocated via [`allocate_exposed`].
    #[inline]
    unsafe fn as_concrete_unchecked<T: DispatcherOps>(&self) -> &T {
        // Recover whole-allocation provenance exposed by `allocate_exposed` because `&Dispatcher`
        // only carries provenance over `size_of::<Dispatcher>()` bytes, whereas `T` includes its
        // concrete state after `Dispatcher`.
        let ptr = core::ptr::with_exposed_provenance::<T>(core::ptr::from_ref(self).addr());
        // SAFETY: By `DispatcherOps`'s contract and the caller's precondition, `T` is a
        // `#[repr(C, align(8))]` struct embedding `Dispatcher` at offset 0 that describes this
        // live concrete dispatcher allocation, and `ptr` carries its exposed provenance.
        unsafe { &*ptr }
    }

    /// Downcasts an owned `RefPtr<Dispatcher>` to `RefPtr<T>`, recovering exposed full-allocation
    /// provenance over `T`.
    ///
    /// # Safety
    ///
    /// `disp.is::<T>()` must hold: `T` must be `Dispatcher` or the concrete dispatcher type (or
    /// offset-0 base class such as `EventDispatcher` for `MemoryStallEventDispatcher`) matching
    /// `disp.get_type()`, allocated via [`allocate_exposed`].
    #[inline]
    pub(super) unsafe fn downcast_ref_ptr_unchecked<T>(disp: RefPtr<Self>) -> RefPtr<T>
    where
        T: DispatcherOps + HasRefCount + Recyclable,
    {
        let raw = RefPtr::into_raw(disp);
        // Recover whole-allocation provenance exposed by `allocate_exposed` so the returned
        // `RefPtr<T>` has provenance over all of `T` even if `disp` was cloned from `&Dispatcher`.
        let typed = core::ptr::with_exposed_provenance::<T>(raw.addr());
        // SAFETY: Caller guarantees `disp.is::<T>()`, so `typed` points to a live, refcounted `T`
        // embedding `Dispatcher` at offset 0 with the same `HasRefCount` and `Recyclable`
        // semantics and exposed full-allocation provenance. Ownership of `disp`'s reference is
        // transferred to the returned `RefPtr<T>`.
        unsafe { RefPtr::from_raw(typed) }
    }

    /// Decrements the intrusive reference count of `disp` through a raw pointer, returning `true`
    /// if the count reached zero and the caller now holds unique ownership to recycle `disp`.
    ///
    /// Takes a raw pointer rather than `&self` so no `&Dispatcher` function-entry protector
    /// survives past the atomic decrement if another thread concurrently drops the final reference
    /// and frees the enclosing dispatcher before this function returns.
    ///
    /// # Safety
    ///
    /// - `disp` must be non-null, properly aligned, and point to a live, initialized
    ///   [`Dispatcher`] that remains live until the atomic decrement completes.
    /// - The caller must own one logical reference to `disp` (transferring it into this call) and
    ///   must not access `disp` through that reference afterwards unless this call returns `true`,
    ///   in which case the caller now holds unique ownership and is responsible for recycling
    ///   `disp`.
    #[cfg(ktest)]
    #[must_use = "Release must be checked to determine if the object should be recycled"]
    #[inline]
    unsafe fn release_raw(disp: *const Self) -> bool {
        // SAFETY: Caller guarantees `disp` is non-null, properly aligned, and points to a live,
        // initialized `Dispatcher` until the atomic decrement completes, and transfers ownership
        // of one logical reference into this call.
        unsafe { RefCounted::release_raw(&raw const (*disp).ref_count) }
    }

    /// Returns a pointer to `disp`'s embedded [`DeferredDeleteNode`].
    ///
    /// # Safety
    ///
    /// `disp` must point to a valid, live `Dispatcher`.
    #[inline]
    pub(crate) unsafe fn delete_node_raw(disp: NonNull<Self>) -> NonNull<DeferredDeleteNode> {
        // SAFETY: Caller guarantees `disp` points to a valid, live `Dispatcher`, so its
        // `delete_node` field pointer is in-bounds and non-null.
        unsafe { NonNull::new_unchecked(&raw mut (*disp.as_ptr()).delete_node) }
    }

    /// Returns the ZX object type of this Dispatcher.
    ///
    /// # Panics
    ///
    /// Panics like a failed `fbl::Canary` check if the kind canary does not hold the magic (or, in
    /// debug builds, a valid kind), that is, if this Dispatcher is corrupt or has been destroyed.
    #[inline]
    pub fn get_type(&self) -> zx_types::zx_obj_type_t {
        // In debug builds, `self.kind()` validates both the 24-bit canary magic and that the low
        // byte is a known `DispatcherKind` (catching corruption). In release builds, `get_type()`
        // sits on hot handle-lookup paths, so we check only the magic prefix and mask the low byte
        // directly to avoid the `FROM_RAW` table lookup and extra branch. Both branches produce
        // the same `zx_obj_type_t` for any valid `Dispatcher` because every `DispatcherKind`
        // stores its object type in the `DISPATCHER_KIND_OBJ_TYPE_MASK` bits and
        // `DispatcherKind::obj_type()` extracts those exact bits.
        if cfg!(debug_assertions) {
            self.kind().obj_type()
        } else {
            let value = self.read_kind_canary();
            let Some(raw) = DispatcherKind::raw_from_canary(value) else {
                kind_canary_failed(value);
            };
            (raw & DISPATCHER_KIND_OBJ_TYPE_MASK) as zx_obj_type_t
        }
    }

    /// Returns the kernel object ID (KOID) of this Dispatcher.
    #[inline]
    pub fn get_koid(&self) -> zx_types::zx_koid_t {
        // SAFETY: `self.koid` is initialized in `Dispatcher::init()` and never mutated thereafter.
        unsafe { *self.koid.get() }
    }

    /// Returns the koid of the object this Dispatcher is related to, such as the peer of a peered
    /// dispatcher or the process of a thread, or `ZX_KOID_INVALID`.
    #[inline]
    pub fn get_related_koid(&self) -> zx_types::zx_koid_t {
        self.visit(visitors::GetRelatedKoid)
    }

    /// Clears `signals` without acquiring `self`'s lock.
    #[inline]
    fn clear_signals_inner(&self, signals: zx_signals_t) {
        // Ordering: `AcqRel` preserves the acquire/release invariant on `signals` across
        // concurrent observers, pollers, and locked signal updates.
        self.signals.fetch_and(!signals, Ordering::AcqRel);
    }

    /// Raises `signals` without notifying observers.
    ///
    /// Callers should hold `self`'s lock (`self.get_lock()`) to serialize signal transitions with
    /// observer registration and notification.
    #[inline]
    fn raise_signals_locked_raw(&self, signals: zx_signals_t) -> zx_signals_t {
        // Ordering: `AcqRel` preserves the acquire/release invariant on `signals` across
        // concurrent lock-free `clear_signals` and locked signal reads.
        self.signals.fetch_or(signals, Ordering::AcqRel)
    }

    /// Returns the currently stored signal state.
    ///
    /// Callers should hold `self`'s lock (`self.get_lock()`) when a signal snapshot must be
    /// synchronized with locked state transitions.
    #[inline]
    fn signals_state_locked_raw(&self) -> zx_signals_t {
        // Ordering: `Acquire` synchronizes with `AcqRel` signal updates (`clear_signals`,
        // `raise_signals_locked`, `update_state_locked`).
        self.signals.load(Ordering::Acquire)
    }

    /// Notifies all observers watching one or more signals in `signals`.
    ///
    /// # Safety
    ///
    /// The caller must hold `self`'s lock (`self.get_lock()`).
    unsafe fn notify_observers_locked_raw(
        &self,
        signals: zx_signals_t,
        queue_to_own: Option<&OwnedWaitQueue>,
    ) {
        // SAFETY: Caller holds `self`'s lock, which exclusively guards `self.observers`, and
        // `self.observers` is pinned in place for the lifetime of `self`.
        let observers = unsafe { Pin::new_unchecked(&mut *self.observers.get()) };
        let mut cursor = observers.cursor_front_mut();
        while let Some(observer) = cursor.as_ptr() {
            // SAFETY: `observer` is linked in `self.observers` and `self`'s lock is held.
            let triggering_signals = unsafe { SignalObserver::triggering_signals(observer) };
            if (triggering_signals & signals) == 0 {
                cursor.move_next();
                continue;
            }
            // Unlink and advance the cursor before calling `on_match` because handlers such as
            // `PortObserver::on_match` may destroy the observer before returning.
            let removed = cursor.erase();
            debug_assert!(removed == Some(observer));
            // SAFETY: `observer` came directly from `self.observers` with its original
            // whole-allocation provenance, was just unlinked above, `self`'s lock is held by the
            // caller, `add_observer`/`make_port_observer` guarantee the concrete handler's
            // preconditions hold, and `observer` is not accessed again after this call.
            unsafe {
                SignalObserver::on_match(observer, signals, queue_to_own);
            }
        }
    }

    /// Updates `self.signals` and notifies matching observers.
    ///
    /// # Safety
    ///
    /// The caller must hold `self`'s lock (`self.get_lock()`).
    unsafe fn update_state_locked_raw(
        &self,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
        strobe_mask: zx_signals_t,
    ) {
        debug_assert!(self.is_waitable());

        // Ordering: `Acquire` synchronizes with concurrent lock-free `clear_signals`.
        let mut previous = self.signals.load(Ordering::Acquire);
        let updated = loop {
            let next = (previous & !clear_mask) | set_mask;
            // Ordering: `AcqRel` on success establishes release/acquire synchronization for the
            // new signal state; `Relaxed` on failure simply reloads the current value to retry.
            match self.signals.compare_exchange(previous, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => break next,
                Err(actual) => previous = actual,
            }
        };

        // Because an observer can only be triggered when a signal transitions from inactive to
        // active or when a signal is strobed, there is no need to look for matching observers
        // unless we are in one of those two cases.
        let newly_active = set_mask & !previous;
        if newly_active == 0 && strobe_mask == 0 {
            return;
        }

        // SAFETY: Caller holds `self`'s lock.
        unsafe {
            self.notify_observers_locked_raw(updated | strobe_mask, None);
        }
    }

    /// Updates signal state and notifies matching observers, invoking `get_lock` only when setting
    /// or strobing signals.
    ///
    /// # Panics
    ///
    /// Acquires the lock returned by `get_lock` when `set_mask != 0 || strobe_mask != 0`; calling
    /// with either mask non-zero while the calling thread already holds that lock will deadlock or
    /// panic under lockdep.
    ///
    /// # Safety
    ///
    /// `get_lock` must return `self`'s own lock (the one returned by [`DispatcherImpl::get_lock`]
    /// for `self`'s concrete class).
    #[inline]
    pub(super) unsafe fn update_state_with_lock<'a>(
        &'a self,
        get_lock: impl FnOnce() -> &'a TrackedCriticalMutex,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
        strobe_mask: zx_signals_t,
    ) {
        self.assert_kind_canary();

        if set_mask == 0 && strobe_mask == 0 {
            self.clear_signals_inner(clear_mask);
            return;
        }

        let lock = get_lock();
        // SAFETY: Caller guarantees `get_lock()` returns `self`'s own lock.
        unsafe {
            self.update_state_with_mutex(lock, clear_mask, set_mask, strobe_mask);
        }
    }

    /// Acquires `lock` and updates signal state, notifying matching observers.
    ///
    /// Outlined so multi-arm static-dispatch callers such as `Dispatcher::visit::<UserSignalSelf>`
    /// share one locked update implementation rather than inlining `ksync::lock!` into every arm.
    ///
    /// # Safety
    ///
    /// `lock` must be `self`'s own lock (the one returned by [`DispatcherImpl::get_lock`] for
    /// `self`'s concrete class).
    #[inline(never)]
    unsafe fn update_state_with_mutex(
        &self,
        lock: &TrackedCriticalMutex,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
        strobe_mask: zx_signals_t,
    ) {
        ksync::lock!(let _guard = Self::as_kmutex(lock).lock());
        // SAFETY: Caller guarantees `lock` is `self`'s own lock, which `_guard` now holds.
        unsafe {
            self.update_state_locked_raw(clear_mask, set_mask, strobe_mask);
        }
    }

    /// Updates signal state and notifies matching observers, looking up `self`'s lock dynamically
    /// only when setting or strobing signals.
    fn update_state_with_strobe_dynamic(
        &self,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
        strobe_mask: zx_signals_t,
    ) {
        // SAFETY: `self.get_lock()` returns `self`'s own lock.
        unsafe {
            self.update_state_with_lock(|| self.get_lock(), clear_mask, set_mask, strobe_mask);
        }
    }

    /// Adds an observer to this dispatcher.
    ///
    /// # Safety
    ///
    /// - `observer` must point to the `SignalObserver` base at offset 0 of a valid, live concrete
    ///   observer matching its packed `SignalObserverType`, with provenance over the entire
    ///   concrete observer allocation, and must not already be registered with any `Dispatcher`.
    /// - Unless `add_observer` returns `Err(...)` or synchronously invokes a self-deleting
    ///   `on_match` callback, `observer` must remain live, pinned, and not mutably aliased while
    ///   registered (until unlinked via [`Self::remove_observer`] or notified via `on_match` /
    ///   `on_cancel`), and must be unregistered before `self` is destroyed.
    /// - All preconditions of the concrete observer's `on_match` and `on_cancel` callbacks must
    ///   hold while registered (including synchronous `on_match` dispatch inside `add_observer`).
    /// - The calling thread must not already hold `self`'s lock.
    pub(super) unsafe fn add_observer(
        &self,
        observer: *mut SignalObserver,
        handle: *const core::ffi::c_void,
        signals: zx_types::zx_signals_t,
    ) -> Result<(), Status> {
        debug_assert!(!observer.is_null());

        let Some(lock) = self.waitable_lock() else {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        };

        {
            ksync::lock!(let _guard = Self::as_kmutex(lock).lock());

            // If the currently active signals already match the desired signals, just execute the
            // match now.
            // Ordering: `Acquire` synchronizes with `AcqRel` signal updates (`clear_signals`,
            // `raise_signals_locked`, `update_state_locked`).
            let active_signals = self.signals.load(Ordering::Acquire);
            if (active_signals & signals) != 0 {
                // SAFETY: Caller upholds all `SignalObserver::on_match` preconditions (`observer`
                // is valid, unlinked, has whole-allocation provenance, and satisfies the concrete
                // handler's preconditions), `_guard` holds `self`'s lock, and `observer` is not
                // accessed again after this call.
                unsafe {
                    SignalObserver::on_match(observer, active_signals, None);
                }
            } else {
                // Otherwise, enqueue this observer.
                // SAFETY: `observer` is valid and unlinked per caller contract, `_guard`
                // exclusively guards `self.observers` and the observer's dispatcher-owned
                // registration fields, and `self.observers` is pinned in place for the lifetime of
                // `self`.
                unsafe {
                    SignalObserver::set_registration(observer, handle, signals);
                    Pin::new_unchecked(&mut *self.observers.get()).push_front_raw(observer);
                }
            }
        }

        Ok(())
    }

    /// Removes an observer from this dispatcher.
    ///
    /// Returns `(was_removed, signals)`, where `was_removed` is `true` if `observer` was linked
    /// and removed, and `signals` is the dispatcher's signal state observed under `self`'s lock.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `!self.is_waitable()`.
    ///
    /// # Safety
    ///
    /// - `observer` must point to the `SignalObserver` base at offset 0 of a valid, live concrete
    ///   observer with provenance over the entire concrete observer allocation, and must remain
    ///   pinned and not mutably aliased or destroyed until this call returns.
    /// - `observer` must not currently be observing a different `Dispatcher` (it must either be
    ///   registered with `self`, never registered, or already unlinked from `self`).
    /// - The calling thread must not already hold `self`'s lock.
    pub(super) unsafe fn remove_observer(
        &self,
        observer: *mut SignalObserver,
    ) -> (bool, zx_types::zx_signals_t) {
        debug_assert!(self.is_waitable());
        debug_assert!(!observer.is_null());

        let lock = self.get_lock();
        ksync::lock!(let _guard = Self::as_kmutex(lock).lock());

        // Ordering: `Acquire` synchronizes with `AcqRel` signal updates (`clear_signals`,
        // `raise_signals_locked`, `update_state_locked`).
        let signals = self.signals.load(Ordering::Acquire);

        // SAFETY: `_guard` exclusively guards `self.observers`, `self.observers` is pinned in
        // place for the lifetime of `self`, and caller guarantees `observer` is valid, not mutably
        // aliased, and either unlinked or linked in `self.observers` (never another `Dispatcher`).
        let removed =
            unsafe { Pin::new_unchecked(&mut *self.observers.get()).erase_raw(observer).is_some() };
        (removed, signals)
    }

    /// Returns whether this dispatcher can be viewed as the concrete dispatcher `T`: every
    /// dispatcher is a `Dispatcher` (`T::TYPE` is `None`), and a dispatcher is any other type `T`
    /// if its object type matches `T::TYPE`. So a memory stall event is an `EventDispatcher`.
    ///
    /// Every safe cast of a `Dispatcher` to a concrete dispatcher, in [`Dispatcher::downcast`] and
    /// the handle table lookups, checks this.
    #[inline]
    pub fn is<T: DispatcherOps>(&self) -> bool {
        T::TYPE.is_none_or(|t| self.get_type() == t)
    }

    /// Safely downcasts a `&Dispatcher` reference to a specific concrete dispatcher reference `&T`
    /// if this dispatcher is an instance of `T` (see [`Dispatcher::is`]).
    #[inline]
    pub fn downcast<T: DispatcherOps>(&self) -> Option<&T> {
        if self.is::<T>() {
            // SAFETY: By `DispatcherOps`'s safety contract and `self.is::<T>()`, `T` is either
            // `Dispatcher` (`T::TYPE` is `None`) or a `#[repr(C, align(8))]` concrete dispatcher
            // embedding `Dispatcher` at offset 0 whose `T::TYPE` matches `Some(self.get_type())`
            // and describes this concrete dispatcher object.
            unsafe { Some(self.as_concrete_unchecked()) }
        } else {
            None
        }
    }

    /// Writes the null-terminated name of the dispatcher, of `ZX_MAX_NAME_LEN - 1` or fewer
    /// characters, to `out_name`.
    ///
    /// Fails with `Status::WRONG_TYPE` for object types that don't have `ZX_PROP_NAME`.
    pub fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) -> Result<(), Status> {
        self.visit(visitors::GetName(out_name))
    }

    /// Sets the name of the dispatcher, truncated to `ZX_MAX_NAME_LEN - 1` characters and
    /// null-terminated.
    ///
    /// Fails with `Status::WRONG_TYPE` for object types that don't have `ZX_PROP_NAME`.
    pub fn set_name(&self, name: &[u8]) -> Result<(), Status> {
        self.visit(visitors::SetName(name))
    }

    /// Returns the current number of handles pointing to this dispatcher.
    #[inline]
    pub fn current_handle_count(&self) -> u32 {
        // Ordering: Requesting the count is fundamentally racy with other users of the dispatcher.
        // A handle count is not a refcount and a low count does not imply ownership of the
        // dispatcher (which has its own refcount), so `Relaxed` suffices.
        self.handle_count.load(Ordering::Relaxed)
    }

    /// Increments the handle count pointing to this dispatcher.
    #[inline]
    pub fn increment_handle_count(&self) {
        // Ordering: This returns nothing actionable (not even an implicit lock acquisition), so
        // callers cannot rely on ordering between this increment and other memory accesses;
        // `Relaxed` suffices.
        self.handle_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrements the handle count pointing to this dispatcher. Returns true if count reached zero.
    #[inline]
    pub fn decrement_handle_count(&self) -> bool {
        // Ordering: `Release` synchronizes with the `Acquire` fence below so that changes made
        // prior to the handle count reaching 0 are visible to the thread that observes the 1 -> 0
        // transition, matching `fbl::RefCounted`.
        if self.handle_count.fetch_sub(1, Ordering::Release) == 1 {
            // Ordering: Synchronizes with `Release` `fetch_sub(1)` calls on other threads so all
            // prior accesses happen-before the 1 -> 0 teardown path.
            core::sync::atomic::fence(Ordering::Acquire);
            return true;
        }
        false
    }

    /// Returns whether this dispatcher supports waiting on signals.
    ///
    /// # Panics
    ///
    /// Panics like a failed `fbl::Canary` check if the kind canary does not hold the magic and a
    /// valid kind, that is, if this Dispatcher is corrupt or has been destroyed.
    #[inline]
    fn is_waitable(&self) -> bool {
        // Validate the canary's 24-bit magic prefix and extract the low kind byte.
        let canary = self.read_kind_canary();
        let Some(raw_kind) = DispatcherKind::raw_from_canary(canary) else {
            kind_canary_failed(canary);
        };
        // Validate that `raw_kind` is a defined `DispatcherKind` and look up its waitability via
        // the split 64-bit compile-time masks (exhaustively checked at compile time above).
        let Some(waitable) = DispatcherKind::is_waitable_raw(raw_kind) else {
            kind_canary_failed(canary);
        };
        waitable
    }

    /// Cancels observers of this object's state (e.g., waits on `handle`) if this dispatcher is
    /// waitable.
    ///
    /// Returns `true` if this dispatcher is waitable (and any matching observers were canceled),
    /// or `false` if this dispatcher is not waitable.
    #[inline]
    pub fn cancel_if_waitable(&self, handle: HandleRef<'_>) -> bool {
        self.cancel_if_waitable_raw(handle.as_ptr().cast())
    }

    /// Cancels wait operations on this dispatcher for the given handle pointer.
    ///
    /// Safe to call with any pointer value: `handle` is only used as an identity key and is never
    /// dereferenced.
    ///
    /// # Panics
    ///
    /// Debug-asserts that `self.is_waitable()` is true.
    #[cfg(ktest)]
    #[inline]
    pub fn cancel_raw(&self, handle: *const core::ffi::c_void) {
        let waitable = self.cancel_if_waitable_raw(handle);
        debug_assert!(waitable);
    }

    /// Cancels wait operations on this dispatcher for the given handle pointer if this dispatcher
    /// is waitable.
    ///
    /// Safe to call with any pointer value: `handle` is only used as an identity key and is never
    /// dereferenced.
    ///
    /// Returns `true` if this dispatcher is waitable (and any matching observers were canceled),
    /// or `false` if this dispatcher is not waitable.
    pub fn cancel_if_waitable_raw(&self, handle: *const core::ffi::c_void) -> bool {
        let Some(lock) = self.waitable_lock() else {
            return false;
        };

        ksync::lock!(let _guard = Self::as_kmutex(lock).lock());

        // Ordering: `Acquire` synchronizes with `AcqRel` signal updates (`clear_signals`,
        // `raise_signals_locked`, `update_state_locked`).
        let signals = self.signals.load(Ordering::Acquire);

        // Cancel all observers that registered on `handle`.
        // SAFETY: `_guard` exclusively guards `self.observers`, and `self.observers` is pinned in
        // place for the lifetime of `self`.
        let observers = unsafe { Pin::new_unchecked(&mut *self.observers.get()) };
        let mut cursor = observers.cursor_front_mut();
        while let Some(observer) = cursor.as_ptr() {
            // SAFETY: `observer` is linked in `self.observers` and `_guard` holds `self`'s lock.
            if unsafe { SignalObserver::handle(observer) } != handle {
                cursor.move_next();
                continue;
            }

            // Unlink and advance the cursor before calling `on_cancel` because handlers such as
            // `PortObserver::on_cancel` may destroy the observer before returning.
            let removed = cursor.erase();
            debug_assert!(removed == Some(observer));
            // SAFETY: `observer` came directly from `self.observers` with its original
            // whole-allocation provenance, was just unlinked above, `_guard` holds `self`'s lock,
            // `add_observer`/`make_port_observer` guarantee the concrete handler's preconditions
            // hold, and `observer` is not accessed again after this call.
            unsafe {
                SignalObserver::on_cancel(observer, signals);
            }
        }

        true
    }

    /// Signals this dispatcher directly from user space (`zx_object_signal`).
    #[inline]
    pub fn user_signal_self(&self, clear_mask: u32, set_mask: u32) -> Result<(), Status> {
        self.visit(visitors::UserSignalSelf { clear_mask, set_mask })
    }

    /// Signals this dispatcher's peer from user space (`zx_object_signal_peer`).
    #[inline]
    pub fn user_signal_peer(&self, clear_mask: u32, set_mask: u32) -> Result<(), Status> {
        self.visit(visitors::UserSignalPeer { clear_mask, set_mask })
    }

    /// Makes a port observer on `handle`'s dispatcher which will be triggered when any `signals`
    /// are asserted or canceled when `key` is canceled or `handle` is closed.
    ///
    /// `handle` must be borrowed while holding a read lock on the handle table containing it.
    ///
    /// If `options` does not contain `ZX_WAIT_ASYNC_EDGE`, the signal state is checked on entry
    /// and the observer may be triggered immediately.
    pub fn make_port_observer(
        options: u32,
        handle: HandleRef<'_>,
        signals: zx_types::zx_signals_t,
        key: u64,
        port: &super::port_dispatcher::PortDispatcher,
    ) -> Result<(), Status> {
        let this = handle.dispatcher_ref();
        let Some(lock) = this.waitable_lock() else {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        };

        // Hold the watched dispatcher's lock while initializing the port observer since it has a
        // back reference to `this` via `handle`. If the observer is canceled on another thread
        // before registration is complete, that thread will try to remove the observer from
        // `this.observers`.
        {
            ksync::lock!(let _guard = Self::as_kmutex(lock).lock());

            // First, ask the port to create the observer object and register it on the port.
            match port.make_observer(options, handle, key, signals) {
                Ok(observer) => {
                    // If edge-triggered is not requested and the currently active signals already
                    // match the desired signals, execute the match now.
                    let active_signals = if (options & ZX_WAIT_ASYNC_EDGE) == 0 {
                        // Ordering: `Acquire` synchronizes with `AcqRel` signal updates
                        // (`clear_signals`, `raise_signals_locked`, `update_state_locked`).
                        this.signals.load(Ordering::Acquire)
                    } else {
                        0
                    };
                    if (active_signals & signals) != 0 {
                        // SAFETY: `observer` points to the freshly allocated, unlinked
                        // `PortObserver` with whole-allocation provenance, `_guard` holds `this`'s
                        // lock, and `observer` is not accessed again after this call.
                        unsafe {
                            super::port_dispatcher::PortObserver::on_match(
                                observer.as_ptr(),
                                options,
                                active_signals,
                                None,
                            );
                        }
                    } else {
                        // Otherwise, enqueue this observer.
                        // `signal_observer` is at offset 0 of `PortObserver`; casting from
                        // `observer.as_ptr()` preserves provenance over the entire `PortObserver`.
                        let observer_ptr = observer.as_ptr().cast::<SignalObserver>();
                        // SAFETY: `observer_ptr` points to the offset-0 `SignalObserver` base of
                        // the freshly allocated, unlinked `PortObserver` with whole-allocation
                        // provenance, `_guard` exclusively guards `this.observers` and its
                        // registration fields, and `this.observers` is pinned in place for the
                        // lifetime of `this`.
                        unsafe {
                            SignalObserver::set_registration(
                                observer_ptr,
                                handle.as_ptr().cast(),
                                signals,
                            );
                            Pin::new_unchecked(&mut *this.observers.get())
                                .push_front_raw(observer_ptr);
                        }
                    }
                    Ok(())
                }
                Err(status) => Err(status),
            }
        }
    }

    /// Returns the basic handle information for this dispatcher.
    pub fn get_handle_info(&self, rights: zx_rights_t) -> zx_types::zx_info_handle_basic_t {
        zx_types::zx_info_handle_basic_t {
            koid: self.get_koid(),
            rights,
            type_: self.get_type(),
            related_koid: self.get_related_koid(),
            ..Default::default()
        }
    }

    /// Polls the currently active signals on this dispatcher.
    ///
    /// Might be raced with other threads modifying the signals, so only use when checking for
    /// signals that once set, aren't unset, or when synchronization is done by other means.
    #[cfg(ktest)]
    pub fn poll_signals(&self) -> zx_types::zx_signals_t {
        let lock = self.get_lock();
        ksync::lock!(let _guard = Self::as_kmutex(lock).lock());
        self.signals_state_locked_raw()
    }
}

impl sealed::Sealed for Dispatcher {}

// SAFETY: `Dispatcher` is the `#[repr(C, align(8))]` base struct embedded at offset 0 of every
// concrete dispatcher, `TYPE` is `None` (allowed only for `Dispatcher`), `LockClass` is `()`
// (no lock token is exposed on the base type), and `dispatcher(&self)` returns
// `core::ptr::from_ref(self)`.
unsafe impl DispatcherOps for Dispatcher {
    type LockClass = ();
    // Every dispatcher is a `Dispatcher`, whatever its object type.
    const TYPE: Option<zx_types::zx_obj_type_t> = None;

    fn dispatcher(&self) -> *const Dispatcher {
        core::ptr::from_ref(self)
    }
}

/// Peered dispatchers have opposing endpoints to coordinate state with. For example, writing into
/// one endpoint of a Channel needs to modify `zx_signals_t` state (for the readability bit) on the
/// opposite side. To coordinate their state, they share a mutex, which is held by the
/// `PeerHolder`. Both endpoints have a `RefPtr` back to the `PeerHolder`; no one else ever does.
#[guarded]
#[ref_counted]
#[derive(Recyclable)]
#[repr(C)]
pub struct PeerHolder<Endpoint> {
    #[mutex]
    pub mu: KMutex<TrackedCriticalMutex>,
    _phantom: PhantomData<Endpoint>,
}

impl<Endpoint> PeerHolder<Endpoint> {
    /// Creates a new `PeerHolder`.
    pub fn create() -> Result<RefPtr<Self>, AllocError> {
        pin_make_ref_counted!(Self {
            mu <- KMutex::init(),
            _phantom: PhantomData,
        })
    }
}

/// State shared by peered dispatcher subtypes.
///
/// Peered dispatchers have opposing endpoints to coordinate state with (such as peer KOID, the peer
/// reference, and the shared `PeerHolder` mutex).
#[guarded]
pub struct PeeredState<T: HasRefCount + Recyclable> {
    peer_koid: RelaxedAtomicU64,
    pub holder: RefPtr<PeerHolder<T>>,
    #[guarded_by(mu)]
    pub peer: Option<RefPtr<T>>,
    #[mutex(PeerHolderMuClass<T>)]
    pub mu: KMutex<ksync::PhantomMutex>,
}

impl<T: HasRefCount + Recyclable> PeeredState<T> {
    /// Initializes a `PeeredState` with the given `PeerHolder`.
    pub fn init(holder: RefPtr<PeerHolder<T>>) -> impl pin_init::PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            peer_koid: RelaxedAtomicU64::new(0),
            holder,
            peer: ksync::KCell::new(None),
            mu: KMutex::new(ksync::PhantomMutex),
        })
    }

    /// Returns the peer KOID as `zx_koid_t`, or `0` if not yet initialized.
    #[inline]
    pub fn peer_koid(&self) -> zx_types::zx_koid_t {
        self.peer_koid.load()
    }

    /// Sets the peer KOID.
    #[inline]
    pub fn set_peer_koid(&self, koid: zx_types::zx_koid_t) {
        self.peer_koid.store(koid);
    }

    /// Locks the underlying shared `PeerHolder` mutex (`self.holder.mu`) and returns a guard for
    /// accessing fields protected by `self.mu`.
    #[inline]
    pub fn lock(
        &self,
    ) -> impl pin_init::PinInit<PeeredStateMuGuard<'_, T, TrackedCriticalMutex>, Infallible> {
        // SAFETY: `self.holder` is the immutable `PeerHolder` whose `mu` synchronizes `self`.
        unsafe { self.lock_mu(&self.holder.mu) }
    }
}

/// Dispatcher state tracker unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "statetracker")]
mod tests {
    use super::{Dispatcher, DispatcherOps};
    use crate::object::signal_observer::{CallbackSignalObserver, SignalObserver};
    use crate::object::{EventDispatcher, HandleOwner, PortDispatcher};
    use core::cell::Cell;
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};
    use kalloc::Box;
    use unittest::{
        expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{ZX_SIGNAL_NONE, ZX_WAIT_ASYNC_EDGE, zx_signals_t};

    const TEST_SIGNAL1: zx_signals_t = 1;
    const TEST_SIGNAL2: zx_signals_t = 2;

    struct TestSignalObserverState {
        signals: Cell<zx_signals_t>,
        cancel_called: Cell<bool>,
        match_called: Cell<bool>,
    }

    #[repr(C)]
    struct TestSignalObserverInner {
        observer: CallbackSignalObserver,
        state: TestSignalObserverState,
    }

    zr::static_assert!(core::mem::offset_of!(TestSignalObserverInner, observer) == 0);

    /// Heap-backed test observer that unlinks itself in `Drop` without forming `&mut` over a
    /// linked [`SignalObserver`] node (matching [`crate::object::RootJobObserver`]).
    struct TestSignalObserver<'a> {
        inner: NonNull<TestSignalObserverInner>,
        registered: Cell<bool>,
        dispatcher: &'a Dispatcher,
    }

    impl<'a> TestSignalObserver<'a> {
        fn new(dispatcher: &'a Dispatcher) -> Result<Self, Status> {
            /// # Safety
            ///
            /// `ctx` must point to a valid `TestSignalObserverState`.
            unsafe fn on_match(ctx: *const c_void, signals: zx_signals_t) {
                // SAFETY: `ctx` points to a valid `TestSignalObserverState`.
                let state = unsafe { &*ctx.cast::<TestSignalObserverState>() };
                assert!(!state.cancel_called.get() && !state.match_called.get());
                state.signals.set(signals);
                state.match_called.set(true);
            }
            /// # Safety
            ///
            /// `ctx` must point to a valid `TestSignalObserverState`.
            unsafe fn on_cancel(ctx: *const c_void, signals: zx_signals_t) {
                // SAFETY: `ctx` points to a valid `TestSignalObserverState`.
                let state = unsafe { &*ctx.cast::<TestSignalObserverState>() };
                assert!(!state.cancel_called.get() && !state.match_called.get());
                state.signals.set(signals);
                state.cancel_called.set(true);
            }

            let boxed = Box::try_new(TestSignalObserverInner {
                observer: CallbackSignalObserver::new(on_match, on_cancel),
                state: TestSignalObserverState {
                    signals: Cell::new(ZX_SIGNAL_NONE),
                    cancel_called: Cell::new(false),
                    match_called: Cell::new(false),
                },
            })
            .map_err(|_| Status::NO_MEMORY)?;
            let raw = Box::into_raw(boxed);
            // SAFETY: `raw` points to a freshly heap-allocated, unlinked `TestSignalObserverInner`
            // with no other references; setting `ctx` to `&raw const (*raw).state` derives a raw
            // pointer with provenance over `state` before any `Dispatcher` registration.
            unsafe {
                (*raw).observer.set_ctx((&raw const (*raw).state).cast());
            }
            // SAFETY: `raw` was obtained from `Box::into_raw` and is non-null.
            Ok(Self {
                inner: unsafe { NonNull::new_unchecked(raw) },
                registered: Cell::new(false),
                dispatcher,
            })
        }

        /// Registers this observer with `self.dispatcher`.
        fn add(&self, handle: *const c_void, signals: zx_signals_t) -> Result<(), Status> {
            assert!(!self.registered.get(), "TestSignalObserver already registered");
            let obs_ptr = self.inner.as_ptr().cast::<SignalObserver>();
            // SAFETY: Each precondition of `Dispatcher::add_observer` holds:
            // - `obs_ptr` comes from `Box::into_raw` on `TestSignalObserverInner` (which has
            //   `CallbackSignalObserver` at offset 0 and `SignalObserver` at offset 0 of that), so
            //   it points to a live `SignalObserver` built with `SignalObserverType::Callback` and
            //   carries provenance over the entire `TestSignalObserverInner`, and the assertion
            //   above ensures this is its first registration with any `Dispatcher`.
            // - `*self.inner` is heap-pinned and never mutably aliased (even when `Drop` runs, as
            //   `TestSignalObserver` holds `NonNull<TestSignalObserverInner>`); because
            //   `self.dispatcher` borrows `&'a Dispatcher`, `TestSignalObserver::drop` is
            //   guaranteed to run and unlink `obs_ptr` before `*self.inner` or `self.dispatcher`
            //   is destroyed.
            // - `set_ctx` in `new` pointed the callback context at the heap-pinned `state` field,
            //   which lives until `Drop` reclaims `*self.inner` after unlinking, satisfying
            //   `on_match` and `on_cancel`.
            // - `TestSignalObserver` is private to `mod tests`, whose single-threaded test
            //   functions never hold `self.dispatcher`'s lock.
            let res = unsafe { self.dispatcher.add_observer(obs_ptr, handle, signals) };
            if res.is_ok() {
                self.registered.set(true);
            }
            res
        }

        /// Removes this observer from `self.dispatcher`.
        fn remove(&self) -> (bool, zx_signals_t) {
            let obs_ptr = self.inner.as_ptr().cast::<SignalObserver>();
            // SAFETY: Each precondition of `Dispatcher::remove_observer` holds:
            // - `obs_ptr` points to the offset-0 `SignalObserver` base of the live, heap-pinned
            //   `TestSignalObserverInner` with provenance over the entire allocation, and
            //   `*self.inner` is not mutably aliased or destroyed until this call returns.
            // - `TestSignalObserver` only ever registers `obs_ptr` with `self.dispatcher`, so it
            //   is either registered with `self.dispatcher`, never registered, or already unlinked
            //   from `self.dispatcher`.
            // - `TestSignalObserver` is private to `mod tests`, whose single-threaded test
            //   functions never hold `self.dispatcher`'s lock.
            unsafe { self.dispatcher.remove_observer(obs_ptr) }
        }

        fn state(&self) -> &TestSignalObserverState {
            // SAFETY: `self.inner` points to a live heap-allocated `TestSignalObserverInner`
            // until `Drop`. Projecting to the disjoint `state` field never borrows `observer`,
            // and `TestSignalObserver` is single-threaded within `mod tests` so no callback
            // mutates `state` concurrently while the returned reference is read.
            unsafe { &(*self.inner.as_ptr()).state }
        }

        fn match_called(&self) -> bool {
            self.state().match_called.get()
        }

        fn cancel_called(&self) -> bool {
            self.state().cancel_called.get()
        }

        fn signals(&self) -> zx_signals_t {
            self.state().signals.get()
        }
    }

    impl Drop for TestSignalObserver<'_> {
        fn drop(&mut self) {
            let raw = self.inner.as_ptr();
            if self.registered.get() {
                // SAFETY: Each precondition of `Dispatcher::remove_observer` holds:
                // - `raw` points to the live, heap-pinned `TestSignalObserverInner` whose
                //   offset-0 `SignalObserver` base carries whole-allocation provenance, and
                //   holding `inner` behind `NonNull` ensures entering `Drop::drop(&mut self)`
                //   never forms `&mut` over `*raw` while `observer` is linked.
                // - `raw` was only ever registered with `self.dispatcher` (never another
                //   `Dispatcher`).
                // - `TestSignalObserver` is private to `mod tests`, whose single-threaded test
                //   functions never hold `self.dispatcher`'s lock.
                unsafe {
                    let _ = self.dispatcher.remove_observer(raw.cast::<SignalObserver>());
                }
            }
            // SAFETY: `raw` was allocated via `Box::try_new` and converted via `Box::into_raw`.
            // If `observer` was registered, `remove_observer` above has unlinked it under
            // `self.dispatcher`'s lock, so no references or list pointers to `*raw` remain.
            unsafe {
                drop(Box::from_raw(raw));
            }
        }
    }

    /// TestBasicMatch
    #[test]
    fn test_basic_match() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));

        // Add observer.
        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Trigger a signal we are not watching.
        tracker.update_state(0, TEST_SIGNAL2);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Trigger the observer's signal.
        tracker.update_state(0, TEST_SIGNAL1);
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1 | TEST_SIGNAL2, observer.signals());
    }

    /// TestAlreadyMatched
    #[test]
    fn test_already_matched() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();

        // Set the signal.
        tracker.update_state(0, TEST_SIGNAL1);

        // Add observer waiting on the already-set signal.
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));
        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());
    }

    /// TestCancelled
    #[test]
    fn test_cancelled() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));
        let dummy_handle: usize = 0;
        let handle_ptr = ptr::from_ref(&dummy_handle).cast::<c_void>();
        let dummy_handle2: usize = 0;
        let handle2_ptr = ptr::from_ref(&dummy_handle2).cast::<c_void>();

        // Add observer.
        expect_ok!(observer.add(handle_ptr, TEST_SIGNAL1));

        // Unrelated signal arrives.
        tracker.update_state(0, TEST_SIGNAL2);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Cancel a different handle.
        tracker.cancel_raw(handle2_ptr);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Cancel observer.
        tracker.cancel_raw(handle_ptr);
        expect_false!(observer.match_called());
        expect_true!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL2, observer.signals());
    }

    /// TestRemoveObserver
    #[test]
    fn test_remove_observer() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));

        // Add observer.
        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));

        // Unrelated signal arrives.
        tracker.update_state(0, TEST_SIGNAL2);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Remove observer.
        let (removed, signals) = observer.remove();
        expect_true!(removed);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL2, signals);

        // Removing again fails and still reports the current signal state.
        let (removed, signals) = observer.remove();
        expect_false!(removed);
        expect_eq!(TEST_SIGNAL2, signals);

        // Trigger the observer's signal after removal.
        tracker.update_state(0, TEST_SIGNAL1);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());
    }

    /// TestRemoveObserverAfterMatch
    #[test]
    fn test_remove_observer_after_match() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));

        // Add observer.
        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));

        // Trigger the observer's signal.
        tracker.update_state(0, TEST_SIGNAL1);
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());

        // Remove observer.
        let (removed, signals) = observer.remove();
        expect_false!(removed);
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, signals);
        expect_eq!(TEST_SIGNAL1, observer.signals());
    }

    /// Tests that a dispatcher that is not waitable takes no observers.
    #[test]
    fn test_add_observer_not_waitable() {
        let (handle, _rights) = unwrap_ok!(PortDispatcher::create(0));
        let tracker: &Dispatcher = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));

        expect_err!(observer.add(ptr::null(), TEST_SIGNAL1), Status::NOT_SUPPORTED);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());
    }

    /// Tests `poll_signals`, `clear_signals`, and lock-free clear via `update_state`.
    #[test]
    fn test_clear_and_poll_signals() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        expect_eq!(ZX_SIGNAL_NONE, tracker.poll_signals());

        tracker.update_state(0, TEST_SIGNAL1 | TEST_SIGNAL2);
        expect_eq!(TEST_SIGNAL1 | TEST_SIGNAL2, tracker.poll_signals());

        // `clear_signals` clears only the requested bits.
        tracker.clear_signals(TEST_SIGNAL1);
        expect_eq!(TEST_SIGNAL2, tracker.poll_signals());

        // Lock-free clear path (`set_mask == 0 && strobe_mask == 0`) clears remaining signals
        // without notifying observers.
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));
        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));
        tracker.update_state(TEST_SIGNAL2, 0);
        expect_eq!(ZX_SIGNAL_NONE, tracker.poll_signals());
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());
    }

    /// Tests strobed signals and already-active signal updates.
    #[test]
    fn test_strobe_signals() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = unwrap_ok!(TestSignalObserver::new(tracker));

        expect_ok!(observer.add(ptr::null(), TEST_SIGNAL1));

        // Strobing `TEST_SIGNAL1` wakes the observer with `TEST_SIGNAL1` without keeping it set.
        tracker.update_state_with_strobe(0, 0, TEST_SIGNAL1);
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());
        expect_eq!(ZX_SIGNAL_NONE, tracker.poll_signals());

        // Re-asserting an already-active signal without a strobe does not notify observers
        // watching an unrelated signal.
        tracker.update_state(0, TEST_SIGNAL2);
        let observer2 = unwrap_ok!(TestSignalObserver::new(tracker));
        expect_ok!(observer2.add(ptr::null(), TEST_SIGNAL1));
        tracker.update_state(0, TEST_SIGNAL2);
        expect_false!(observer2.match_called());
        expect_eq!(TEST_SIGNAL2, tracker.poll_signals());
    }

    /// Tests multiple observers on one dispatcher with selective match and handle cancellation.
    #[test]
    fn test_multiple_observers() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let dummy_h1: usize = 0;
        let h1 = ptr::from_ref(&dummy_h1).cast::<c_void>();
        let dummy_h2: usize = 0;
        let h2 = ptr::from_ref(&dummy_h2).cast::<c_void>();

        let obs1 = unwrap_ok!(TestSignalObserver::new(tracker));
        let obs2 = unwrap_ok!(TestSignalObserver::new(tracker));
        let obs3 = unwrap_ok!(TestSignalObserver::new(tracker));

        expect_ok!(obs1.add(h1, TEST_SIGNAL1));
        expect_ok!(obs2.add(h1, TEST_SIGNAL2));
        expect_ok!(obs3.add(h2, TEST_SIGNAL1 | TEST_SIGNAL2));

        // Asserting `TEST_SIGNAL1` notifies `obs1` and `obs3`, leaving `obs2` queued.
        tracker.update_state(0, TEST_SIGNAL1);
        expect_true!(obs1.match_called());
        expect_false!(obs2.match_called());
        expect_true!(obs3.match_called());
        expect_eq!(TEST_SIGNAL1, obs1.signals());
        expect_eq!(TEST_SIGNAL1, obs3.signals());

        // Cancelling `h2` leaves `obs2` (registered on `h1`) untouched; cancelling `h1` cancels
        // `obs2` with the active signal state.
        tracker.cancel_raw(h2);
        expect_false!(obs2.cancel_called());
        tracker.cancel_raw(h1);
        expect_true!(obs2.cancel_called());
        expect_eq!(TEST_SIGNAL1, obs2.signals());
    }

    /// Tests `make_port_observer` (non-waitable, level, edge, and cancellation).
    #[test]
    fn test_make_port_observer() {
        const KEY_LEVEL: u64 = 10;
        const KEY_EDGE: u64 = 20;
        const KEY_CANCEL: u64 = 30;

        let (port_kh, port_rights) = unwrap_ok!(PortDispatcher::create(0));
        let port = port_kh.dispatcher().clone();
        let port_handle = unwrap_some!(HandleOwner::make(port_kh, port_rights));

        // Non-waitable dispatcher rejects `make_port_observer` and `cancel_if_waitable`.
        expect_err!(
            Dispatcher::make_port_observer(0, port_handle.as_ref(), TEST_SIGNAL1, KEY_LEVEL, &port),
            Status::NOT_SUPPORTED
        );
        expect_false!(port.cancel_if_waitable(port_handle.as_ref()));

        let (event_kh, event_rights) = unwrap_ok!(EventDispatcher::create());
        let event = event_kh.dispatcher().clone();
        let event_handle = unwrap_some!(HandleOwner::make(event_kh, event_rights));
        let event_token =
            unwrap_some!(NonNull::new(event_handle.as_ref().as_ptr().cast_mut())).cast::<c_void>();

        // Set `TEST_SIGNAL1` before registering observers.
        event.update_state(0, TEST_SIGNAL1);

        // Level-triggered registration matches immediately and queues a packet on `port`.
        expect_ok!(Dispatcher::make_port_observer(
            0,
            event_handle.as_ref(),
            TEST_SIGNAL1,
            KEY_LEVEL,
            &port
        ));
        expect_true!(port.cancel_queued_handle(event_token, KEY_LEVEL));
        expect_err!(port.cancel_key(KEY_LEVEL), Status::NOT_FOUND);

        // Edge-triggered registration does not match immediately even though `TEST_SIGNAL1` is set;
        // it queues only once `TEST_SIGNAL1` is strobed.
        expect_ok!(Dispatcher::make_port_observer(
            ZX_WAIT_ASYNC_EDGE,
            event_handle.as_ref(),
            TEST_SIGNAL1,
            KEY_EDGE,
            &port
        ));
        expect_false!(port.cancel_queued_handle(event_token, KEY_EDGE));
        event.update_state_with_strobe(0, 0, TEST_SIGNAL1);
        expect_true!(port.cancel_queued_handle(event_token, KEY_EDGE));
        expect_err!(port.cancel_key(KEY_EDGE), Status::NOT_FOUND);

        // An unmatched port observer can be canceled via `PortDispatcher::cancel_key`.
        expect_ok!(Dispatcher::make_port_observer(
            0,
            event_handle.as_ref(),
            TEST_SIGNAL2,
            KEY_CANCEL,
            &port
        ));
        expect_ok!(port.cancel_key(KEY_CANCEL));
        expect_err!(port.cancel_key(KEY_CANCEL), Status::NOT_FOUND);
        expect_false!(port.cancel_queued_handle(event_token, KEY_CANCEL));

        // `cancel_if_waitable` returns `true` on waitable dispatchers and cancels matching
        // observers.
        expect_ok!(Dispatcher::make_port_observer(
            0,
            event_handle.as_ref(),
            TEST_SIGNAL2,
            KEY_CANCEL,
            &port
        ));
        expect_true!(event.cancel_if_waitable(event_handle.as_ref()));
        expect_err!(port.cancel_key(KEY_CANCEL), Status::NOT_FOUND);
        expect_false!(port.cancel_queued_handle(event_token, KEY_CANCEL));
    }
}

/// Tests for dispatcher kinds and the dispatch on them.
#[cfg(ktest)]
#[unittest::suite(name = "dispatcher")]
mod kind_tests {
    use super::{
        DISPATCHER_KIND_CANARY_MAGIC, DISPATCHER_KIND_CANARY_MAGIC_MASK, Dispatcher,
        DispatcherImpl, DispatcherKind, DispatcherRef, DispatcherVisitor,
    };
    use crate::kernel::deferred_deleter::{self, DeferredDeleteGuard, DeferredDeleteScope};
    use crate::object::resource_dispatcher::ResourceStorage;
    use crate::object::virtual_interrupt_dispatcher::VirtualInterruptDispatcher;
    use crate::object::{
        ChannelDispatcher, ClockDispatcher, CounterDispatcher, EventDispatcher,
        EventPairDispatcher, FifoDispatcher, HandleOwner, IoBufferDispatcher, JobDispatcher,
        KernelHandle, PagerDispatcher, PortDispatcher, ProcessDispatcher, ResourceDispatcher,
        SocketDispatcher, ThreadDispatcher, get_root_job_dispatcher,
    };
    use core::mem::MaybeUninit;
    use core::ptr::NonNull;
    use fbl::{HasRefCount, Recyclable, RefPtr};
    use pin_init::{PinInit, stack_pin_init};
    use unittest::{
        assert_eq, assert_false, assert_true, expect_eq, expect_err, expect_false, expect_ok,
        expect_true, subtest, unwrap_ok,
    };
    use zerocopy::FromZeros;
    use zx_status::Status;
    use zx_types::{
        ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_CHANNEL_WRITABLE, ZX_COUNTER_SIGNALED,
        ZX_EVENT_SIGNALED, ZX_EVENTPAIR_PEER_CLOSED, ZX_INTERRUPT_VIRTUAL,
        ZX_IOB_ACCESS_EP0_CAN_MAP_READ, ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE,
        ZX_IOB_DISCIPLINE_TYPE_NONE, ZX_IOB_REGION_TYPE_PRIVATE, ZX_KOID_INVALID, ZX_MAX_NAME_LEN,
        ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_COUNTER, ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_EVENTPAIR,
        ZX_OBJ_TYPE_FIFO, ZX_OBJ_TYPE_NONE, ZX_OBJ_TYPE_SOCKET, ZX_OBJECT_SIGNAL_3,
        ZX_OBJECT_SIGNAL_4, ZX_RSRC_KIND_MMIO, ZX_SYSTEM_MEMORY_STALL_SOME, ZX_USER_SIGNAL_0,
        ZX_USER_SIGNAL_1, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, zx_clock_create_args_v1_t,
        zx_iob_region_t, zx_koid_t, zx_obj_type_t, zx_signals_t,
    };

    struct VisitObjType;

    impl DispatcherVisitor<'_> for VisitObjType {
        type Output = zx_obj_type_t;

        fn visit<T: DispatcherImpl>(self, disp: &T) -> zx_obj_type_t {
            disp.base().get_type()
        }
    }

    struct VisitRelatedKoid;

    impl DispatcherVisitor<'_> for VisitRelatedKoid {
        type Output = zx_koid_t;

        fn visit<T: DispatcherImpl>(self, disp: &T) -> zx_koid_t {
            disp.get_related_koid()
        }
    }

    /// Checks that `disp` has kind `kind`, and that every path reports object type `obj_type`.
    fn check_kind(disp: &Dispatcher, kind: DispatcherKind, obj_type: zx_obj_type_t) -> bool {
        let check = subtest!(|disp: &Dispatcher, kind: DispatcherKind, obj_type: zx_obj_type_t| {
            expect_eq!(kind, disp.kind());
            expect_eq!(obj_type, kind.obj_type());
            expect_eq!(obj_type, disp.get_type());
            expect_eq!(obj_type, disp.as_dyn().base().get_type());
            expect_eq!(obj_type, disp.visit(VisitObjType));
        });
        check(disp, kind, obj_type)
    }

    /// Tests the kinds and object types of dispatchers of several classes.
    #[test]
    fn kind_and_type() {
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        expect_true!(check_kind(event.dispatcher(), DispatcherKind::Event, ZX_OBJ_TYPE_EVENT));
        expect_true!(matches!(event.dispatcher().classify(), DispatcherRef::Event(_)));
        expect_eq!(ZX_KOID_INVALID, event.dispatcher().as_dyn().get_related_koid());
        expect_eq!(ZX_KOID_INVALID, event.dispatcher().visit(VisitRelatedKoid));

        let (counter, _rights) = unwrap_ok!(CounterDispatcher::create());
        let kind = DispatcherKind::Counter;
        expect_true!(check_kind(counter.dispatcher(), kind, ZX_OBJ_TYPE_COUNTER));
        expect_true!(matches!(counter.dispatcher().classify(), DispatcherRef::Counter(_)));

        let (eventpair, peer, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let kind = DispatcherKind::EventPair;
        expect_true!(check_kind(eventpair.dispatcher(), kind, ZX_OBJ_TYPE_EVENTPAIR));
        expect_true!(matches!(eventpair.dispatcher().classify(), DispatcherRef::EventPair(_)));
        let peer_koid = peer.dispatcher().get_koid();
        expect_eq!(peer_koid, eventpair.dispatcher().as_dyn().get_related_koid());
        expect_eq!(peer_koid, eventpair.dispatcher().visit(VisitRelatedKoid));

        let (channel, _peer, _rights) = unwrap_ok!(ChannelDispatcher::create());
        let kind = DispatcherKind::Channel;
        expect_true!(check_kind(channel.dispatcher(), kind, ZX_OBJ_TYPE_CHANNEL));
        expect_true!(matches!(channel.dispatcher().classify(), DispatcherRef::Channel(_)));

        let (socket, _peer, _rights) = unwrap_ok!(SocketDispatcher::create(0));
        let kind = DispatcherKind::Socket;
        expect_true!(check_kind(socket.dispatcher(), kind, ZX_OBJ_TYPE_SOCKET));
        expect_true!(matches!(socket.dispatcher().classify(), DispatcherRef::Socket(_)));

        let (fifo, _peer, _rights) = unwrap_ok!(FifoDispatcher::create(4, 8));
        expect_true!(check_kind(fifo.dispatcher(), DispatcherKind::Fifo, ZX_OBJ_TYPE_FIFO));
        expect_true!(matches!(fifo.dispatcher().classify(), DispatcherRef::Fifo(_)));
    }

    /// Tests that a memory stall event has a kind of its own, but is an event.
    #[test]
    fn memory_stall_event_kind() {
        // Any valid threshold and window will do.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create_memory_stall(
            ZX_SYSTEM_MEMORY_STALL_SOME,
            1_000_000,
            1_000_000_000
        ));
        let disp: &Dispatcher = event.dispatcher();
        expect_true!(check_kind(disp, DispatcherKind::MemoryStallEvent, ZX_OBJ_TYPE_EVENT));
        expect_true!(matches!(disp.classify(), DispatcherRef::MemoryStallEvent(_)));
        // Downcasts go by object type, so a memory stall event is an `EventDispatcher`.
        expect_true!(disp.downcast::<EventDispatcher>().is_some());
    }

    /// Tests downcasting by object type.
    #[test]
    fn downcast() {
        let (counter, _rights) = unwrap_ok!(CounterDispatcher::create());
        let disp: &Dispatcher = counter.dispatcher();
        expect_true!(disp.is::<CounterDispatcher>());
        expect_true!(disp.downcast::<CounterDispatcher>().is_some());
        expect_true!(!disp.is::<EventDispatcher>());
        expect_true!(disp.downcast::<EventDispatcher>().is_none());
        // Every dispatcher is a `Dispatcher`.
        expect_true!(disp.is::<Dispatcher>());
        expect_true!(disp.downcast::<Dispatcher>().is_some());
    }

    /// Returns the name that `get_name` wrote to `buf`, without its null terminator.
    fn name_in(buf: &[u8; ZX_MAX_NAME_LEN]) -> &[u8] {
        let len = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
        &buf[..len]
    }

    /// Returns whether all of `signals` are active on `disp`.
    fn has_signals(disp: &Dispatcher, signals: zx_signals_t) -> bool {
        disp.poll_signals() & signals == signals
    }

    /// Tests `get_related_koid` on kinds with and without a related object.
    #[test]
    fn get_related_koid() {
        // Most kinds have no related object.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let disp: &Dispatcher = event.dispatcher();
        expect_eq!(ZX_KOID_INVALID, disp.get_related_koid());
        expect_eq!(ZX_KOID_INVALID, disp.as_dyn().get_related_koid());

        // The endpoints of a peered dispatcher are related to each other.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp0: &Dispatcher = ep0.dispatcher();
        let disp1: &Dispatcher = ep1.dispatcher();
        expect_true!(disp0.get_koid() != disp1.get_koid());
        expect_eq!(disp1.get_koid(), disp0.get_related_koid());
        expect_eq!(disp0.get_koid(), disp1.get_related_koid());
        expect_eq!(disp1.get_koid(), disp0.as_dyn().get_related_koid());

        // A job is related to its parent, a process to its job and a thread to its process.
        let root_job = get_root_job_dispatcher();
        let (job, _rights) = unwrap_ok!(JobDispatcher::create(0, root_job.clone()));
        let job_disp: &Dispatcher = job.dispatcher();
        expect_eq!(root_job.get_koid(), job_disp.get_related_koid());

        let (process, _rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(job.dispatcher().clone(), b"test-process", 0));
        let process_disp: &Dispatcher = process.dispatcher();
        expect_eq!(job_disp.get_koid(), process_disp.get_related_koid());

        let (thread, _rights) =
            unwrap_ok!(ThreadDispatcher::create(process.dispatcher().clone(), 0, b"test-thread"));
        let thread_disp: &Dispatcher = thread.dispatcher();
        expect_eq!(process_disp.get_koid(), thread_disp.get_related_koid());
    }

    /// Tests `is_waitable` on kinds that are and are not waitable.
    #[test]
    fn is_waitable() {
        // The default rights of an event have ZX_RIGHT_WAIT.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let disp: &Dispatcher = event.dispatcher();
        expect_true!(disp.is_waitable());
        expect_true!(disp.as_dyn().is_waitable());

        // A memory stall event has kind >= 64 (`0x45`), exercising the high bitmask word.
        let (stall_event, _rights) = unwrap_ok!(EventDispatcher::create_memory_stall(
            ZX_SYSTEM_MEMORY_STALL_SOME,
            1_000_000,
            1_000_000_000
        ));
        let disp: &Dispatcher = stall_event.dispatcher();
        expect_true!(disp.is_waitable());
        expect_true!(disp.as_dyn().is_waitable());

        // Peered dispatchers and interrupts are waitable.
        let (ep0, _ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp: &Dispatcher = ep0.dispatcher();
        expect_true!(disp.is_waitable());
        let (interrupt, _rights) =
            unwrap_ok!(VirtualInterruptDispatcher::create(ZX_INTERRUPT_VIRTUAL));
        let disp: &Dispatcher = interrupt.dispatcher();
        expect_true!(disp.is_waitable());

        // The default rights of a port lack ZX_RIGHT_WAIT.
        let (port, _rights) = unwrap_ok!(PortDispatcher::create(0));
        let disp: &Dispatcher = port.dispatcher();
        expect_false!(disp.is_waitable());
        expect_false!(disp.as_dyn().is_waitable());

        // Pagers are not waitable.
        let (pager, _rights) = unwrap_ok!(PagerDispatcher::create());
        let disp: &Dispatcher = pager.dispatcher();
        expect_false!(disp.is_waitable());

        // Check `is_waitable_raw` boundary cases across the low word, high word, and out-of-range
        // values.
        expect_true!(DispatcherKind::is_waitable_raw(ZX_OBJ_TYPE_NONE as u8).is_none());
        expect_true!(DispatcherKind::is_waitable_raw(DispatcherKind::Event as u8) == Some(true));
        expect_true!(DispatcherKind::is_waitable_raw(DispatcherKind::Port as u8) == Some(false));
        expect_true!(
            DispatcherKind::is_waitable_raw(DispatcherKind::MemoryStallEvent as u8) == Some(true)
        );
        expect_true!(DispatcherKind::is_waitable_raw(DispatcherKind::MASK_WORD_BITS).is_none());
        expect_true!(DispatcherKind::is_waitable_raw(DispatcherKind::MASK_MAX_KIND).is_none());
        expect_true!(DispatcherKind::is_waitable_raw(u8::MAX).is_none());
    }

    /// Tests the signals that `user_signal_self` clears and sets, and the masks it rejects.
    #[test]
    fn user_signal_self() {
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let disp: &Dispatcher = event.dispatcher();
        expect_eq!(0, disp.poll_signals());

        // An event takes the user signals and ZX_EVENT_SIGNALED.
        expect_ok!(disp.user_signal_self(0, ZX_USER_SIGNAL_0 | ZX_EVENT_SIGNALED));
        expect_eq!(ZX_USER_SIGNAL_0 | ZX_EVENT_SIGNALED, disp.poll_signals());
        expect_ok!(disp.user_signal_self(ZX_USER_SIGNAL_0, ZX_USER_SIGNAL_1));
        expect_eq!(ZX_USER_SIGNAL_1 | ZX_EVENT_SIGNALED, disp.poll_signals());

        // Any other signal in either mask is rejected, and nothing changes.
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);
        expect_err!(disp.user_signal_self(ZX_OBJECT_SIGNAL_4, 0), Status::INVALID_ARGS);
        expect_err!(
            disp.user_signal_self(ZX_USER_SIGNAL_1, ZX_USER_SIGNAL_0 | ZX_OBJECT_SIGNAL_4),
            Status::INVALID_ARGS
        );
        expect_eq!(ZX_USER_SIGNAL_1 | ZX_EVENT_SIGNALED, disp.poll_signals());

        expect_ok!(disp.as_dyn().user_signal_self(ZX_USER_SIGNAL_1 | ZX_EVENT_SIGNALED, 0));
        expect_eq!(0, disp.poll_signals());
    }

    /// Tests the signals that each kind lets `user_signal_self` change besides the user signals.
    #[test]
    fn user_signal_self_extra_signals() {
        // A memory stall event is an event.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create_memory_stall(
            ZX_SYSTEM_MEMORY_STALL_SOME,
            1_000_000,
            1_000_000_000
        ));
        let disp: &Dispatcher = event.dispatcher();
        expect_ok!(disp.user_signal_self(0, ZX_EVENT_SIGNALED));
        expect_true!(has_signals(disp, ZX_EVENT_SIGNALED));
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);

        let (counter, _rights) = unwrap_ok!(CounterDispatcher::create());
        let disp: &Dispatcher = counter.dispatcher();
        expect_ok!(disp.user_signal_self(0, ZX_COUNTER_SIGNALED));
        expect_true!(has_signals(disp, ZX_COUNTER_SIGNALED));
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);

        // A virtual interrupt takes ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, which it starts out with.
        let (interrupt, _rights) =
            unwrap_ok!(VirtualInterruptDispatcher::create(ZX_INTERRUPT_VIRTUAL));
        let disp: &Dispatcher = interrupt.dispatcher();
        expect_true!(has_signals(disp, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED));
        expect_ok!(disp.user_signal_self(ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, 0));
        expect_false!(has_signals(disp, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED));
        expect_ok!(disp.user_signal_self(0, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED));
        expect_true!(has_signals(disp, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED));
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_3), Status::INVALID_ARGS);

        // A clock takes the user signals only.
        let args = zx_clock_create_args_v1_t { backstop_time: 0 };
        let (clock, _rights) = unwrap_ok!(ClockDispatcher::create(0, &args));
        let disp: &Dispatcher = clock.dispatcher();
        expect_ok!(disp.user_signal_self(0, ZX_USER_SIGNAL_0));
        expect_true!(has_signals(disp, ZX_USER_SIGNAL_0));
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_3), Status::INVALID_ARGS);
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);

        // The endpoint of an eventpair signals itself, not its peer.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp0: &Dispatcher = ep0.dispatcher();
        let disp1: &Dispatcher = ep1.dispatcher();
        expect_ok!(disp0.user_signal_self(0, ZX_USER_SIGNAL_0 | ZX_EVENT_SIGNALED));
        expect_true!(has_signals(disp0, ZX_USER_SIGNAL_0 | ZX_EVENT_SIGNALED));
        expect_eq!(0, disp1.poll_signals() & (ZX_USER_SIGNAL_0 | ZX_EVENT_SIGNALED));
        expect_err!(disp0.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);

        // A channel takes the user signals only, rejecting kernel-owned channel signals.
        let (ch0, ch1, _rights) = unwrap_ok!(ChannelDispatcher::create());
        let disp0: &Dispatcher = ch0.dispatcher();
        let disp1: &Dispatcher = ch1.dispatcher();
        expect_eq!(ZX_CHANNEL_WRITABLE, disp0.poll_signals());
        expect_ok!(disp0.user_signal_self(0, ZX_USER_SIGNAL_0));
        expect_eq!(ZX_CHANNEL_WRITABLE | ZX_USER_SIGNAL_0, disp0.poll_signals());
        expect_eq!(ZX_CHANNEL_WRITABLE, disp1.poll_signals());
        for sig in [ZX_CHANNEL_READABLE, ZX_CHANNEL_WRITABLE, ZX_CHANNEL_PEER_CLOSED] {
            expect_err!(disp0.user_signal_self(0, sig), Status::INVALID_ARGS);
            expect_err!(disp0.user_signal_self(sig, 0), Status::INVALID_ARGS);
        }
        expect_eq!(ZX_CHANNEL_WRITABLE | ZX_USER_SIGNAL_0, disp0.poll_signals());
    }

    /// Tests that `user_signal_self` is not supported on non-waitable kinds.
    #[test]
    fn user_signal_self_not_supported() {
        // Whether the masks are valid does not matter.
        let (port, _rights) = unwrap_ok!(PortDispatcher::create(0));
        let disp: &Dispatcher = port.dispatcher();
        expect_err!(disp.user_signal_self(0, ZX_USER_SIGNAL_0), Status::NOT_SUPPORTED);
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::NOT_SUPPORTED);
        expect_err!(disp.as_dyn().user_signal_self(0, ZX_USER_SIGNAL_0), Status::NOT_SUPPORTED);
        expect_eq!(0, disp.poll_signals() & ZX_USER_SIGNAL_0);

        stack_pin_init!(let storage = ResourceStorage::init());
        expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        ));
        let (resource, _rights) = unwrap_ok!(ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            page::SIZE,
            0,
            b"test-resource",
            &storage,
        ));
        let disp: &Dispatcher = resource.dispatcher();
        expect_err!(disp.user_signal_self(0, ZX_USER_SIGNAL_0), Status::NOT_SUPPORTED);
        expect_err!(disp.user_signal_self(0, ZX_OBJECT_SIGNAL_4), Status::NOT_SUPPORTED);
    }

    /// Tests that `user_signal_peer` signals the peer of a peered dispatcher, if it has one.
    #[test]
    fn user_signal_peer() {
        // Kinds that have no peer don't support it.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let disp: &Dispatcher = event.dispatcher();
        expect_err!(disp.user_signal_peer(0, ZX_USER_SIGNAL_0), Status::NOT_SUPPORTED);
        expect_err!(disp.as_dyn().user_signal_peer(0, ZX_USER_SIGNAL_0), Status::NOT_SUPPORTED);
        expect_eq!(0, disp.poll_signals());

        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp0: &Dispatcher = ep0.dispatcher();
        let disp1: &Dispatcher = ep1.dispatcher();
        expect_ok!(disp0.user_signal_peer(0, ZX_USER_SIGNAL_0));
        expect_true!(has_signals(disp1, ZX_USER_SIGNAL_0));
        expect_eq!(0, disp0.poll_signals() & ZX_USER_SIGNAL_0);
        expect_ok!(disp0.as_dyn().user_signal_peer(ZX_USER_SIGNAL_0, ZX_USER_SIGNAL_1));
        expect_eq!(ZX_USER_SIGNAL_1, disp1.poll_signals() & (ZX_USER_SIGNAL_0 | ZX_USER_SIGNAL_1));
        expect_err!(disp0.user_signal_peer(0, ZX_OBJECT_SIGNAL_4), Status::INVALID_ARGS);

        // Once the last handle to the peer has gone away, there is no peer to signal.
        drop(ep1);
        expect_err!(disp0.user_signal_peer(0, ZX_USER_SIGNAL_0), Status::PEER_CLOSED);

        // A channel lets `user_signal_peer` change user signals only.
        let (ch0, ch1, _rights) = unwrap_ok!(ChannelDispatcher::create());
        let disp0: &Dispatcher = ch0.dispatcher();
        let disp1: &Dispatcher = ch1.dispatcher();
        expect_ok!(disp0.user_signal_peer(0, ZX_USER_SIGNAL_0));
        expect_eq!(ZX_CHANNEL_WRITABLE | ZX_USER_SIGNAL_0, disp1.poll_signals());
        for sig in [ZX_CHANNEL_READABLE, ZX_CHANNEL_WRITABLE, ZX_CHANNEL_PEER_CLOSED] {
            expect_err!(disp0.user_signal_peer(0, sig), Status::INVALID_ARGS);
            expect_err!(disp0.user_signal_peer(sig, 0), Status::INVALID_ARGS);
        }
        expect_eq!(ZX_CHANNEL_WRITABLE | ZX_USER_SIGNAL_0, disp1.poll_signals());
        expect_eq!(ZX_CHANNEL_WRITABLE, disp0.poll_signals());
    }

    /// Tests that `on_zero_handles` reaches the concrete class however the last handle goes away.
    #[test]
    fn on_zero_handles() {
        // An eventpair endpoint with no handles left tells its peer that it has closed.
        // A `KernelHandle` to the concrete class.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp1: &Dispatcher = ep1.dispatcher();
        expect_false!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
        drop(ep0);
        expect_true!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));

        // A `KernelHandle` to a `Dispatcher`, which dispatches on the kind.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp1: &Dispatcher = ep1.dispatcher();
        let ep0 = ep0.cast();
        expect_false!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
        drop(ep0);
        expect_true!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));

        // A `Handle`.
        let (ep0, ep1, rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp1: &Dispatcher = ep1.dispatcher();
        let handle = HandleOwner::make(ep0, rights);
        expect_true!(handle.is_some());
        expect_false!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
        drop(handle);
        expect_true!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));

        // Calling `Dispatcher::on_zero_handles()` directly through the base `&Dispatcher`.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp1: &Dispatcher = ep1.dispatcher();
        let ep0 = ep0.release();
        expect_false!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
        Dispatcher::on_zero_handles(&ep0);
        expect_true!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
    }

    /// Tests `get_name` and `set_name` on kinds with and without `ZX_PROP_NAME`.
    #[test]
    fn get_and_set_name() {
        let mut name = [0xff; ZX_MAX_NAME_LEN];

        // An event has no name.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let disp: &Dispatcher = event.dispatcher();
        expect_err!(disp.get_name(&mut name), Status::WRONG_TYPE);
        expect_err!(disp.set_name(b"test-event"), Status::WRONG_TYPE);
        expect_err!(disp.as_dyn().get_name(&mut name), Status::WRONG_TYPE);
        expect_err!(disp.as_dyn().set_name(b"test-event"), Status::WRONG_TYPE);

        let args = zx_clock_create_args_v1_t { backstop_time: 0 };
        let (clock, _rights) = unwrap_ok!(ClockDispatcher::create(0, &args));
        let disp: &Dispatcher = clock.dispatcher();
        expect_ok!(disp.set_name(b"test-clock"));
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-clock");
        expect_ok!(disp.as_dyn().set_name(b"dyn-clock"));
        expect_ok!(disp.as_dyn().get_name(&mut name));
        expect_true!(name_in(&name) == b"dyn-clock");

        // An IOBuffer is a peered dispatcher with a name, that of its regions' VMOs.
        let mut region = zx_iob_region_t::new_zeroed();
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;
        let (iob0, _iob1, _rights) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
        let disp: &Dispatcher = iob0.dispatcher();
        expect_ok!(disp.set_name(b"test-iob"));
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-iob");

        let (job, _rights) =
            unwrap_ok!(JobDispatcher::create(0, get_root_job_dispatcher().clone()));
        let disp: &Dispatcher = job.dispatcher();
        expect_ok!(disp.set_name(b"test-job"));
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-job");

        let (process, _rights, _vmar, _vmar_rights) =
            unwrap_ok!(ProcessDispatcher::create(job.dispatcher().clone(), b"test-process", 0));
        let disp: &Dispatcher = process.dispatcher();
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-process");
        expect_ok!(disp.set_name(b"renamed-process"));
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"renamed-process");

        let (thread, _rights) =
            unwrap_ok!(ThreadDispatcher::create(process.dispatcher().clone(), 0, b"test-thread"));
        let disp: &Dispatcher = thread.dispatcher();
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-thread");
        expect_ok!(disp.set_name(b"renamed-thread"));
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"renamed-thread");
    }

    /// Tests that the name of a resource can be read but not set.
    #[test]
    fn resource_name() {
        stack_pin_init!(let storage = ResourceStorage::init());
        expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        ));
        let (resource, _rights) = unwrap_ok!(ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            page::SIZE,
            0,
            b"test-resource",
            &storage,
        ));
        let disp: &Dispatcher = resource.dispatcher();

        let mut name = [0xff; ZX_MAX_NAME_LEN];
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-resource");
        expect_err!(disp.set_name(b"renamed-resource"), Status::WRONG_TYPE);
        expect_ok!(disp.get_name(&mut name));
        expect_true!(name_in(&name) == b"test-resource");
    }

    /// Tests decoding the values of kind canaries.
    #[test]
    fn kind_from_canary() {
        let value = DISPATCHER_KIND_CANARY_MAGIC | DispatcherKind::MemoryStallEvent as u32;
        expect_true!(DispatcherKind::from_canary(value) == Some(DispatcherKind::MemoryStallEvent));
        // A destroyed canary, a missing kind and a wrong magic are rejected.
        expect_true!(DispatcherKind::from_canary(0).is_none());
        expect_true!(DispatcherKind::from_canary(DISPATCHER_KIND_CANARY_MAGIC).is_none());
        let wrong_magic = value ^ DISPATCHER_KIND_CANARY_MAGIC_MASK;
        expect_true!(DispatcherKind::from_canary(wrong_magic).is_none());
        // No concrete class has the `Dispatcher` base's object type, ZX_OBJ_TYPE_NONE.
        expect_true!(DispatcherKind::from_raw(ZX_OBJ_TYPE_NONE as u8).is_none());
    }

    /// Tests KOID uniqueness and handle count tracking on `Dispatcher`.
    #[test]
    fn handle_count_and_koid() {
        let (event1, _rights1) = unwrap_ok!(EventDispatcher::create());
        let (event2, rights2) = unwrap_ok!(EventDispatcher::create());
        let disp1: &Dispatcher = event1.dispatcher();
        let disp2 = event2.dispatcher().clone();

        expect_true!(disp1.get_koid() != ZX_KOID_INVALID);
        expect_true!(disp2.get_koid() != ZX_KOID_INVALID);
        expect_true!(disp1.get_koid() != disp2.get_koid());

        // `KernelHandle` does not own a user `Handle`, so handle count starts at 0.
        expect_eq!(0, disp1.current_handle_count());
        disp1.increment_handle_count();
        expect_eq!(1, disp1.current_handle_count());
        disp1.increment_handle_count();
        expect_eq!(2, disp1.current_handle_count());
        expect_false!(disp1.decrement_handle_count());
        expect_eq!(1, disp1.current_handle_count());
        expect_true!(disp1.decrement_handle_count());
        expect_eq!(0, disp1.current_handle_count());

        // Converting a `KernelHandle` into a `HandleOwner` increments handle count to 1, and
        // dropping the `HandleOwner` returns it to 0.
        let handle = HandleOwner::make(event2, rights2);
        expect_true!(handle.is_some());
        expect_eq!(1, disp2.current_handle_count());
        drop(handle);
        expect_eq!(0, disp2.current_handle_count());
    }

    /// Tests iterative teardown of a deep `JobDispatcher` chain without an active scope.
    #[test]
    fn iterative_teardown_deep_job_chain() {
        assert_false!(deferred_deleter::tests::has_active_scope());

        let root = get_root_job_dispatcher();
        let (anchor, _rights) = unwrap_ok!(JobDispatcher::create(0, root.clone()));
        let anchor_disp: &Dispatcher = anchor.dispatcher();
        expect_true!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));

        // Build a chain down to `max_height == 0`, dropping each intermediate `KernelHandle` so
        // only each child's parent `RefPtr` keeps its ancestor alive.
        let mut parent = anchor.dispatcher().clone();
        let mut depth = 0usize;
        let mut leaf_handle = None;
        while let Ok((child, _child_rights)) = JobDispatcher::create(0, parent.clone()) {
            parent = child.dispatcher().clone();
            leaf_handle = Some(child);
            depth += 1;
        }
        expect_true!(depth >= 16);
        expect_false!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));

        // Drop the extra `RefPtr` held in `parent`, then drop the sole leaf handle so teardown
        // cascades up through every intermediate job iteratively.
        drop(parent);
        drop(leaf_handle);

        expect_true!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));
    }

    /// Tests deferred teardown of a deep `JobDispatcher` chain inside an active scope.
    #[test]
    fn iterative_teardown_deep_job_chain_deferred_scope() {
        assert_false!(deferred_deleter::tests::has_active_scope());

        let root = get_root_job_dispatcher();
        let (anchor, _rights) = unwrap_ok!(JobDispatcher::create(0, root.clone()));
        let anchor_disp: &Dispatcher = anchor.dispatcher();
        expect_true!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));

        let mut parent = anchor.dispatcher().clone();
        let mut depth = 0usize;
        let mut leaf_handle = None;
        while let Ok((child, _child_rights)) = JobDispatcher::create(0, parent.clone()) {
            parent = child.dispatcher().clone();
            leaf_handle = Some(child);
            depth += 1;
        }
        expect_true!(depth >= 16);
        expect_false!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is a fresh stack slot not active on any thread, this kernel unit
            // test runs on an initialized `Thread` in blockable thread context with interrupts
            // enabled and no locks held, and `guard` is dropped before `scope` goes out of scope.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            expect_true!(deferred_deleter::tests::has_active_scope());

            drop(parent);
            drop(leaf_handle);

            // While the outer `DeferredDeleteScope` is active, queued jobs have not yet been
            // destroyed, so `anchor` still sees its child job.
            expect_false!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));
        }

        // Exiting the scope drains the entire chain iteratively.
        expect_false!(deferred_deleter::tests::has_active_scope());
        expect_true!(has_signals(anchor_disp, zx_types::ZX_JOB_NO_JOBS));
    }

    /// Tests `Dispatcher::init`, refcounting/upgrade lifecycle, and canary zeroing in `PinnedDrop`.
    #[test]
    fn refcount_and_canary_lifecycle() {
        // SAFETY: This test exercises only `Dispatcher` base methods (`kind`, `get_type`,
        // `get_koid`, `current_handle_count`, `read_kind_canary`, and `RefCounted` operations) on
        // standalone stack storage and never invokes concrete state-accessing methods or
        // `Recyclable::recycle`.
        let disp_init = unsafe { Dispatcher::init(DispatcherKind::Event, ZX_USER_SIGNAL_0) };
        stack_pin_init!(let disp_pin = disp_init);
        let disp: &Dispatcher = &disp_pin;

        expect_eq!(DispatcherKind::Event, disp.kind());
        expect_eq!(ZX_OBJ_TYPE_EVENT, disp.get_type());
        expect_true!(disp.get_koid() != ZX_KOID_INVALID);
        expect_eq!(0, disp.current_handle_count());
        expect_eq!(
            DISPATCHER_KIND_CANARY_MAGIC | DispatcherKind::Event as u32,
            disp.read_kind_canary()
        );

        // SAFETY: `disp` was freshly initialized above and has not yet been adopted.
        unsafe { disp.ref_count().adopt() };
        assert_eq!(1, disp.ref_count().ref_count_debug());

        RefPtr::add_ref(disp);
        assert_eq!(2, disp.ref_count().ref_count_debug());

        // SAFETY: `disp` is live on this stack frame and this test owns the two logical references
        // from `adopt()` and `add_ref()`.
        assert_false!(unsafe { Dispatcher::release_raw(disp) });
        assert_eq!(1, disp.ref_count().ref_count_debug());
        // SAFETY: `disp` is live on this stack frame and this test owns the remaining logical
        // reference.
        assert_true!(unsafe { Dispatcher::release_raw(disp) });
        assert_eq!(0, disp.ref_count().ref_count_debug());

        // Exercise `RefPtr::make_ref_ptr_upgrade_from_raw` on a heap-allocated `EventDispatcher`
        // cast to `Dispatcher`, using raw pointers derived from `RefPtr::as_ptr` and
        // `RefPtr::into_raw` so whole-allocation provenance and `Dispatcher::recycle`
        // compatibility hold.
        let (event, _rights) = unwrap_ok!(EventDispatcher::create());
        let event_disp: RefPtr<Dispatcher> = event.cast().release();
        assert_eq!(1, event_disp.ref_count().ref_count_debug());

        let raw_live = RefPtr::as_ptr(&event_disp);
        // SAFETY: `raw_live` comes from `RefPtr::as_ptr` on a live heap-allocated
        // `EventDispatcher` cast to `Dispatcher`, carries whole-allocation provenance, is
        // allocated compatibly with `Dispatcher::recycle`, and `event_disp` keeps `*raw_live`
        // alive for the duration of the call.
        let upgraded = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(raw_live) };
        assert_true!(upgraded.is_some());
        assert_eq!(2, event_disp.ref_count().ref_count_debug());
        drop(upgraded);
        assert_eq!(1, event_disp.ref_count().ref_count_debug());

        // Drop the sole refcount to 0 without recycling yet, verify upgrade returns `None`, then
        // recycle the heap allocation via `Dispatcher::recycle`.
        let raw_zero = RefPtr::into_raw(event_disp);
        // SAFETY: `raw_zero` came from `RefPtr::into_raw` on the sole `RefPtr`, so it is non-null,
        // properly aligned, and points to a live `Dispatcher` whose single logical reference this
        // test owns and transfers into `release_raw()`.
        assert_true!(unsafe { Dispatcher::release_raw(raw_zero) });
        let mut recycle_guard = zr::defer(|| {
            // SAFETY: `raw_zero` came from `RefPtr::into_raw` on a heap-allocated
            // `EventDispatcher` cast to `Dispatcher` (non-null, whole-allocation provenance), and
            // `release_raw()` returned `true` above so this test holds unique ownership
            // (`refcount == 0`) with an unqueued `delete_node`. This kernel unit test runs on an
            // initialized `Thread` in blockable context with interrupts enabled and no locks held.
            unsafe {
                <Dispatcher as Recyclable>::recycle(NonNull::new_unchecked(raw_zero.cast_mut()));
            }
        });
        // SAFETY: `raw_zero` remains valid and live until `recycle_guard` runs.
        assert_eq!(0, unsafe { (*raw_zero).ref_count().ref_count_debug() });
        // SAFETY: `raw_zero` came from `RefPtr::into_raw` on a live heap-allocated
        // `EventDispatcher` cast to `Dispatcher`, carries whole-allocation provenance, is
        // allocated compatibly with `Dispatcher::recycle`, and remains live until `recycle_guard`
        // runs.
        let failed_upgrade = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(raw_zero) };
        if failed_upgrade.is_some() {
            // Avoid double-recycling if `failed_upgrade` unexpectedly took ownership.
            recycle_guard.cancel();
        }
        assert_true!(failed_upgrade.is_none());
        drop(recycle_guard);

        // Dropping a `Dispatcher` in place must assert and zero its kind canary.
        let mut storage = MaybeUninit::<Dispatcher>::uninit();
        // SAFETY:
        // - This test drops `storage` directly via `assume_init_drop` without ever invoking
        //   concrete state-accessing methods or `Recyclable::recycle`, satisfying
        //   `Dispatcher::init`.
        // - `__pinned_init` is used directly because `InPlaceWrite::write_pin_init` requires
        //   `&'static mut MaybeUninit<T>`. `storage` stays pinned on this stack frame until
        //   `assume_init_drop` below.
        let Ok(()) = unsafe {
            Dispatcher::init(DispatcherKind::Event, 0).__pinned_init(storage.as_mut_ptr())
        };
        // SAFETY: `storage` was initialized above, has no observers or list links, and is not
        // accessed as an initialized `Dispatcher` again.
        unsafe { storage.assume_init_drop() };
        let canary_ptr = storage
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(core::mem::offset_of!(Dispatcher, kind_canary))
            .cast::<u32>();
        // SAFETY: `storage` is still live on the stack and `Dispatcher::drop` wrote `0` to the
        // 4-byte `kind_canary` field with `write_volatile`.
        expect_eq!(0, unsafe { canary_ptr.read_volatile() });

        // Also exercise concrete deletion through `RefPtr<Dispatcher>` for `MemoryStallEvent`.
        let (stall, _rights) = unwrap_ok!(EventDispatcher::create_memory_stall(
            ZX_SYSTEM_MEMORY_STALL_SOME,
            1_000_000,
            1_000_000_000,
        ));
        let stall_base: KernelHandle<Dispatcher> = stall.cast();
        drop(stall_base);
    }
}

/// Tests deferred deletion of concrete `Dispatcher` subclasses through typed `RefPtr<T>`s.
#[cfg(ktest)]
#[unittest::suite(name = "dispatcher_deferred_delete")]
mod deferred_delete_tests {
    use super::DispatcherKind;
    use crate::kernel::deferred_deleter::{self, DeferredDeleteGuard, DeferredDeleteScope};
    use crate::object::event_dispatcher::MemoryStallEventDispatcher;
    use crate::object::vm_object_dispatcher::InitialMutability;
    use crate::object::{
        EventDispatcher, KernelHandle, PortDispatcher, VirtualInterruptDispatcher,
        VmObjectDispatcher,
    };
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::mem::MaybeUninit;
    use fbl::{HasRefCount, RefPtr};
    use unittest::{assert_eq, assert_false, expect_eq, expect_false, expect_true, unwrap_ok};
    use zx_status::Status;
    use zx_types::{ZX_INTERRUPT_VIRTUAL, ZX_PORT_BIND_TO_INTERRUPT, ZX_SYSTEM_MEMORY_STALL_SOME};

    fn create_observed_vmo_dispatcher()
    -> Result<(RefPtr<VmObjectPaged>, KernelHandle<VmObjectDispatcher>), Status> {
        let vmo = VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page::SIZE as u64)?;
        let (handle, _rights) =
            VmObjectDispatcher::create(vmo.vmo(), 0, InitialMutability::Mutable)?;
        Ok((vmo, handle))
    }

    /// Dropping the last VMO dispatcher ref in an active scope defers teardown until scope exit.
    #[test]
    fn drop_vmo_in_scope_defers_to_scope_exit() {
        assert_false!(deferred_deleter::tests::has_active_scope());

        let (vmo, mut handle) = unwrap_ok!(create_observed_vmo_dispatcher());
        assert_eq!(2, vmo.ref_count().ref_count_debug());

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is a fresh stack slot not active on any thread, this kernel unit
            // test runs on an initialized `Thread` in blockable thread context with interrupts
            // enabled and no locks held, and `_guard` is dropped before `scope` goes out of scope.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            expect_true!(deferred_deleter::tests::has_active_scope());

            handle.reset();
            expect_eq!(2, vmo.ref_count().ref_count_debug());
        }

        expect_false!(deferred_deleter::tests::has_active_scope());
        expect_eq!(1, vmo.ref_count().ref_count_debug());
    }

    /// Dropping the last VMO dispatcher ref without a scope destroys it synchronously.
    #[test]
    fn drop_vmo_without_scope_destroys_synchronously() {
        assert_false!(deferred_deleter::tests::has_active_scope());

        let (vmo, mut handle) = unwrap_ok!(create_observed_vmo_dispatcher());
        assert_eq!(2, vmo.ref_count().ref_count_debug());

        handle.reset();
        expect_eq!(1, vmo.ref_count().ref_count_debug());
    }

    /// Exercises typed `EventDispatcher` and `MemoryStallEventDispatcher` drops in a scope.
    #[test]
    fn drop_event_and_memory_stall_event_in_scope() {
        assert_false!(deferred_deleter::tests::has_active_scope());

        let (event_kh, _rights) = unwrap_ok!(EventDispatcher::create());
        let event_ref: RefPtr<EventDispatcher> = event_kh.release();

        let stall_ref: RefPtr<MemoryStallEventDispatcher> =
            unwrap_ok!(MemoryStallEventDispatcher::alloc_for_test(
                ZX_SYSTEM_MEMORY_STALL_SOME,
                1_000_000,
                1_000_000_000,
            ));
        assert_eq!(DispatcherKind::MemoryStallEvent, stall_ref.kind());

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is a fresh stack slot not active on any thread, this kernel unit
            // test runs on an initialized `Thread` in blockable thread context with interrupts
            // enabled and no locks held, and `_guard` is dropped before `scope` goes out of scope.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            expect_true!(deferred_deleter::tests::has_active_scope());

            drop(event_ref);
            drop(stall_ref);
        }

        expect_false!(deferred_deleter::tests::has_active_scope());
    }

    /// Verifies releasing a port-bound interrupt still removes its queued packet in teardown.
    #[test]
    fn drop_port_bound_interrupt_after_release_removes_packet() {
        let (port, _rights) = unwrap_ok!(PortDispatcher::create(ZX_PORT_BIND_TO_INTERRUPT));
        let (interrupt, _rights) =
            unwrap_ok!(VirtualInterruptDispatcher::create(ZX_INTERRUPT_VIRTUAL));
        unwrap_ok!(interrupt.dispatcher().bind(port.dispatcher().clone(), 0x1234));
        unwrap_ok!(interrupt.dispatcher().trigger(42));

        // Release `KernelHandle` without calling `on_zero_handles` and drop the final `RefPtr`.
        expect_true!(port.dispatcher().has_queued_interrupt_packets());
        drop(interrupt.release());

        // The queued `PortInterruptPacket` must have been removed by `teardown` -> `destroy()`.
        expect_false!(port.dispatcher().has_queued_interrupt_packets());
    }
}
