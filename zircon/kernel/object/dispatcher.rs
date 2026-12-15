// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher_ffi::{
    cpp_dispatcher_add_observer, cpp_dispatcher_cancel, cpp_dispatcher_cancel_by_key,
    cpp_dispatcher_clear_signals, cpp_dispatcher_current_handle_count,
    cpp_dispatcher_decrement_handle_count, cpp_dispatcher_destroy_deferred,
    cpp_dispatcher_get_delete_node, cpp_dispatcher_get_ref_counted,
    cpp_dispatcher_increment_handle_count, cpp_dispatcher_make_port_observer,
    cpp_dispatcher_notify_observers_locked, cpp_dispatcher_poll_signals,
    cpp_dispatcher_raise_signals_locked, cpp_dispatcher_recycle, cpp_dispatcher_remove_observer,
    cpp_dispatcher_signals_state_locked, cpp_dispatcher_update_state,
    cpp_dispatcher_update_state_locked,
};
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
use crate::kernel::deferred_deleter::DeferredDeleteNode;
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::ksync_kernel::TrackedCriticalMutex;
use core::convert::Infallible;
use core::marker::PhantomData;
use core::ptr::NonNull;
use fbl::{Recyclable, RefPtr, pin_make_ref_counted, ref_counted};
use kalloc::AllocError;
use ksync::{KMutex, LockToken, guarded};
use object_constants_rs::{
    kDispatcherKindCanaryMagic, kDispatcherKindCanaryMagicMask, kDispatcherKindCanaryOffset,
    kDispatcherKindObjTypeMask, kDispatcherKindVariantMemoryStallEvent,
    kDispatcherKindVariantShift,
};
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
    ZX_USER_SIGNAL_ALL, zx_koid_t, zx_obj_type_t, zx_rights_t, zx_signals_t,
};

/// Seals [`DispatcherOps`] to `crate::object`: only [`Dispatcher`] and the facade macros of this
/// module implement it.
pub(in crate::object) mod sealed {
    pub trait Sealed {}
}

/// Common trait defining ops for kernel [`Dispatcher`] facades.
///
/// Safe casts between [`Dispatcher`] and a facade `T` (in [`Dispatcher::downcast`],
/// [`HandleTable`](super::HandleTable) lookups, and [`KernelHandle`](super::KernelHandle)) and the
/// default FFI methods below rely on this trait's layout, type-tag, and lock invariants. It is
/// both `unsafe` to implement and sealed to `crate::object`: only [`Dispatcher`] and the facade
/// macros of this module implement it.
///
/// # Safety
///
/// Implementors must uphold all of the following invariants:
///
/// - `Self` must be a zero-sized `#[repr(C)]` facade struct (wrapping
///   [`fbl::OpaqueRefCountedFacade`]) for a C++ `Dispatcher` class whose `Dispatcher` base
///   subobject is at offset 0, with alignment at most `align_of::<Dispatcher>()`, so pointer and
///   [`RefPtr`] casts between `Self` and [`Dispatcher`] are layout-compatible.
/// - `Self::TYPE` may be `None` only when `Self` is [`Dispatcher`].
/// - When `Self::TYPE` is `Some(obj_type)`, `obj_type` must equal the `zx_obj_type_t` reported by
///   [`Dispatcher::get_type`] for the C++ `Dispatcher` class(es) fronted by `Self`, and every
///   live `Dispatcher` with that object type must be a valid instance of the C++ class fronted by
///   `Self`.
/// - `Self::LockClass` must be the `ksync` lock class of the mutex returned by C++
///   `Dispatcher::get_lock()` on `Self` (or `()` when `Self` exposes no lock of that class in
///   Rust).
/// - `self.dispatcher()` must return a valid, non-null `*const Dispatcher` pointing to `self`'s
///   initialized `Dispatcher` base subobject at the same address (`from_ref(self).cast()`), and
///   default trait methods must not be overridden in ways that violate their contracts.
pub unsafe trait DispatcherOps: sealed::Sealed {
    type LockClass;
    /// The object type of the dispatchers this facade describes, or `None` for the base
    /// `Dispatcher` facade (which matches every dispatcher).
    const TYPE: Option<zx_types::zx_obj_type_t>;

    fn dispatcher(&self) -> *const Dispatcher;

    #[inline]
    fn current_handle_count(&self) -> u32 {
        // SAFETY: self.dispatcher() returns a valid pointer to an initialized Dispatcher.
        unsafe { cpp_dispatcher_current_handle_count(self.dispatcher()) }
    }

    /// Called when the last handle to this dispatcher goes away. Runs the
    /// [`DispatcherImpl::on_zero_handles`] of the dispatcher's concrete class.
    #[inline]
    fn on_zero_handles(&self) {
        // SAFETY: self.dispatcher() returns a valid pointer to an initialized Dispatcher.
        let dispatcher = unsafe { &*self.dispatcher() };
        dispatcher.visit(visitors::OnZeroHandles);
    }

    #[inline]
    fn clear_signals(&self, signals: zx_types::zx_signals_t) {
        // SAFETY: self.dispatcher() returns a valid pointer to an initialized Dispatcher.
        unsafe {
            cpp_dispatcher_clear_signals(self.dispatcher(), signals);
        }
    }

    #[inline]
    fn update_state(&self, clear_mask: u32, set_mask: u32) {
        self.update_state_with_strobe(clear_mask, set_mask, 0);
    }

    #[inline]
    fn update_state_with_strobe(&self, clear_mask: u32, set_mask: u32, strobe_mask: u32) {
        // SAFETY: self.dispatcher() returns a valid pointer to an initialized Dispatcher.
        unsafe {
            cpp_dispatcher_update_state(self.dispatcher(), clear_mask, set_mask, strobe_mask);
        }
    }

    #[inline]
    fn update_state_locked(
        &self,
        token: &LockToken<'_, Self::LockClass>,
        clear_mask: u32,
        set_mask: u32,
    ) {
        self.update_state_with_strobe_locked(token, clear_mask, set_mask, 0);
    }

    #[inline]
    fn update_state_with_strobe_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        clear_mask: u32,
        set_mask: u32,
        strobe_mask: u32,
    ) {
        // SAFETY: self.dispatcher() is valid, and the proof token guarantees the state lock is
        // held.
        unsafe {
            cpp_dispatcher_update_state_locked(
                self.dispatcher(),
                clear_mask,
                set_mask,
                strobe_mask,
            );
        }
    }

    #[inline]
    fn raise_signals_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        signals: zx_types::zx_signals_t,
    ) -> zx_types::zx_signals_t {
        // SAFETY: self.dispatcher() is valid, and the proof token guarantees the state lock is
        // held.
        unsafe { cpp_dispatcher_raise_signals_locked(self.dispatcher(), signals) }
    }

    #[inline]
    fn notify_observers_locked_with_queue(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
        signals: zx_types::zx_signals_t,
        queue_to_own: Option<&OwnedWaitQueue>,
    ) {
        let queue_ptr = queue_to_own.map_or(core::ptr::null_mut(), OwnedWaitQueue::as_ptr);
        // SAFETY: self.dispatcher() is valid, queue_ptr is null or a valid OwnedWaitQueue, and
        // the proof token guarantees the state lock is held.
        unsafe {
            cpp_dispatcher_notify_observers_locked(self.dispatcher(), signals, queue_ptr);
        }
    }

    #[inline]
    fn signals_state_locked(
        &self,
        _token: &LockToken<'_, Self::LockClass>,
    ) -> zx_types::zx_signals_t {
        // SAFETY: self.dispatcher() is valid, and the proof token guarantees the state lock is
        // held.
        unsafe { cpp_dispatcher_signals_state_locked(self.dispatcher()) }
    }
}

/// Helper macro to declare facade structs and implement common facade traits for [`Dispatcher`]
/// subtypes.
///
/// `DispatcherSubtype::KIND` is derived from `$obj_type` via [`DispatcherKind::from_obj_type`]
/// (variant 0). Because [`Dispatcher::is`] matches facades by `zx_obj_type_t`, this macro must
/// only be used for the base facade of a given `$obj_type`, not for a narrower subclass that
/// shares an object type with a distinct sibling or base class.
///
/// # Safety
///
/// This macro emits `unsafe impl fbl::IsOpaqueRefCounted` and `unsafe impl DispatcherOps` for
/// `$type`. Callers must ensure:
///
/// - `$type` fronts a C++ `Dispatcher` class whose `Dispatcher` base subobject is at offset 0.
/// - Every live `Dispatcher` whose [`Dispatcher::get_type`] equals `$obj_type` is a valid
///   instance of the C++ class fronted by `$type`.
/// - `$lock_class` is the `ksync` lock class of the mutex returned by C++ `Dispatcher::get_lock()`
///   on `$type` (or `()` when `$type` exposes no lock of that class in Rust).
/// - Any forwarded attributes (`$(#[$meta:meta])*`) do not alter the zero-sized `#[repr(C)]`
///   layout or increase alignment above `align_of::<Dispatcher>()` (checked by static assertion).
macro_rules! impl_dispatcher_facade {
    ($(#[$meta:meta])* $vis:vis struct $type:ident, $obj_type:expr, $lock_class:ty) => {
        $(#[$meta])*
        #[repr(C, align(8))]
        $vis struct $type {
            _facade: fbl::OpaqueRefCountedFacade<$crate::object::Dispatcher>,
        }

        zr::static_assert!(
            core::mem::size_of::<$type>() == 0
                && core::mem::align_of::<$type>()
                    <= core::mem::align_of::<$crate::object::Dispatcher>()
        );

        impl core::ops::Deref for $type {
            type Target = $crate::object::Dispatcher;
            #[inline]
            fn deref(&self) -> &Self::Target {
                // SAFETY: `self` is a valid facade reference, and the base `Dispatcher`
                // is part of the same allocation.
                unsafe { &*<Self as $crate::object::DispatcherOps>::dispatcher(self) }
            }
        }

        // SAFETY: `$type` is a zero-sized `#[repr(C, align(8))]` facade struct whose C++ class
        // starts with `Dispatcher` at offset 0 (per caller safety contract) and has alignment at
        // most `align_of::<Dispatcher>()` (statically asserted above).
        unsafe impl fbl::IsOpaqueRefCounted for $type {
            type TargetBase = $crate::object::Dispatcher;
        }

        impl $crate::object::dispatcher::sealed::Sealed for $type {}

        // SAFETY: `$type` is a zero-sized `#[repr(C, align(8))]` facade wrapping
        // `OpaqueRefCountedFacade<Dispatcher>` with alignment at most `align_of::<Dispatcher>()`
        // (statically asserted above). By this macro's caller safety contract, the fronted C++
        // class places its `Dispatcher` base at offset 0, every live `Dispatcher` with object type
        // `$obj_type` is a valid instance of that C++ class, and `$lock_class` matches its
        // `get_lock()` lock class (or `()`). `TYPE` is `Some($obj_type)`, and `dispatcher(&self)`
        // returns `self` cast to `*const Dispatcher`.
        unsafe impl $crate::object::DispatcherOps for $type {
            const TYPE: Option<zx_types::zx_obj_type_t> = Some($obj_type);
            type LockClass = $lock_class;

            #[inline]
            fn dispatcher(&self) -> *const $crate::object::Dispatcher {
                self as *const Self as *const $crate::object::Dispatcher
            }

            // `$type` is the facade of every kind of dispatcher it can refer to, so there is no
            // need to dispatch on the kind.
            #[inline]
            fn on_zero_handles(&self) {
                <Self as $crate::object::DispatcherImpl>::on_zero_handles(self);
            }
        }

        impl $crate::object::DispatcherSubtype for $type {
            const KIND: $crate::object::DispatcherKind =
                $crate::object::DispatcherKind::from_obj_type($obj_type);
        }
    };
    ($(#[$meta:meta])* $vis:vis struct $type:ident, $obj_type:expr) => {
        $crate::object::dispatcher::impl_dispatcher_facade!(
            $(#[$meta])* $vis struct $type, $obj_type, ()
        );
    };
}
pub(crate) use impl_dispatcher_facade;

/// Helper macro to declare facade structs and implement common facade traits and state access
/// methods for Dispatcher subtypes with state.
macro_rules! impl_dispatcher_facade_with_state {
    (
        @base
        $(#[$meta:meta])* $vis:vis struct $type:ident,
        $state:ident,
        $obj_type:expr,
        $offset_const:expr,
        $lock_class:ty,
        $get_lock:expr
    ) => {
        paste::paste! {
            $crate::object::dispatcher::impl_dispatcher_facade!($(#[$meta])* $vis struct $type, $obj_type, $lock_class);

            impl $type {
                /// Returns a reference to the underlying state object.
                #[inline]
                pub fn state(&self) -> &$state {
                    let state = core::ptr::with_exposed_provenance::<$state>(
                        core::ptr::from_ref(self).addr().wrapping_add($offset_const as usize),
                    );
                    // SAFETY: Every concrete `Dispatcher` exposes its whole-allocation provenance
                    // in `Dispatcher::Dispatcher()` via `rust_dispatcher_expose_provenance`, and
                    // its C++ constructor statically asserts that an initialized, aligned `$state`
                    // lives at byte offset `$offset_const` for the lifetime of `&self`.
                    unsafe { &*state }
                }
            }

            /// Returns a pointer to the mutex inside `$state`.
            ///
            /// # Safety
            ///
            /// `ptr` must point to a valid, initialized `$state`.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn [<rust_ $type:snake _state_get_lock>](
                ptr: *const $state,
            ) -> *mut ksync::KMutex<$lock_class, $crate::ksync_kernel::TrackedCriticalMutex> {
                let lock_ref: &ksync::KMutex<
                    $lock_class,
                    $crate::ksync_kernel::TrackedCriticalMutex,
                > = ($get_lock)(ptr);
                zr::ToMutPtr::to_mut_ptr(lock_ref)
            }

            /// Destroys a `$state` in-place.
            ///
            /// # Safety
            ///
            /// `state` must be a valid, aligned, non-null pointer with exclusive access to an
            /// initialized and pinned `$state`. Neither `state` nor the enclosing dispatcher's
            /// Rust state may be accessed again after this call.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn [<rust_ $type:snake _state_destroy>](
                state: *mut $state,
            ) {
                // SAFETY: Guaranteed by the caller; drops the pinned `$state` in place.
                unsafe {
                    core::ptr::drop_in_place(state);
                }
            }
        }
    };
    ($(#[$meta:meta])* $vis:vis struct $type:ident, $state:ident, $obj_type:expr, $offset_const:expr) => {
        paste::paste! {
            $crate::object::dispatcher::impl_dispatcher_facade_with_state!(
                @base
                $(#[$meta])* $vis struct $type,
                $state,
                $obj_type,
                $offset_const,
                [<$state LockClass>],
                // SAFETY: The caller of `rust_<type>_state_get_lock` guarantees `ptr` points
                // to a valid, initialized `$state`.
                |ptr: *const $state| unsafe { &(*ptr).lock }
            );
        }
    };
}
pub(crate) use impl_dispatcher_facade_with_state;

/// Helper macro to declare facade structs and implement common facade traits, state access methods,
/// and peered dispatcher operations (init_peer, get_related_koid, user_signal_self,
/// user_signal_peer, on_zero_handles) for PeeredDispatcher subtypes with state.
///
/// It also implements `DispatcherImpl` with those operations, and with the methods given in
/// `dispatcher_impl`, if any. If `on_zero_handles_unlocked` is given, it is invoked at the end of
/// `on_zero_handles` after the peer mutex has been released. Peered dispatchers are waitable.
macro_rules! impl_peered_dispatcher_facade_with_state {
    (
        $(#[$meta:meta])* $vis:vis struct $type:ident,
        $state:ident,
        $obj_type:expr,
        $offset_const:expr,
        allowed_signals: $allowed_signals:expr
        $(, on_zero_handles_unlocked: $on_zero_handles_unlocked:expr)?
        $(, dispatcher_impl: { $($dispatcher_impl:tt)* })? $(,)?
    ) => {
        $crate::object::dispatcher::impl_dispatcher_facade_with_state!(
            @base
            $(#[$meta])* $vis struct $type,
            $state,
            $obj_type,
            $offset_const,
            $crate::object::dispatcher::PeerHolderMuClass<$type>,
            // SAFETY: The caller of `rust_<type>_state_get_lock` guarantees `ptr` points
            // to a valid, initialized `$state`.
            |ptr: *const $state| unsafe { &(&(*ptr).peered.holder).mu }
        );

        impl $crate::object::DispatcherImpl for $type {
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
                self.update_state_locked(guard.token(), clear_mask, set_mask);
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
                peer.update_state_locked(guard.token(), clear_mask, set_mask);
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
pub(crate) use impl_peered_dispatcher_facade_with_state;

/// Helper macro to generate the standard `rust_<type>_state_init` FFI trampoline of a peered
/// dispatcher.
macro_rules! impl_peered_dispatcher_state_init {
    ($type:ident, $state:ident $(, $arg:ident : $arg_ty:ty)* $(,)?) => {
        paste::paste! {
            /// Initializes a `$state` in-place using `$state::init(holder, ...)`.
            ///
            /// # Safety
            ///
            /// `ptr` must point to uninitialized memory of at least `size_of::<$state>()` bytes,
            /// and the other arguments must satisfy the requirements of `$state::init`.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn [<rust_ $type:snake _state_init>](
                ptr: *mut $state,
                holder: fbl::RefPtr<$crate::object::dispatcher::PeerHolder<$type>>,
                $( $arg : $arg_ty ),*
            ) {
                // SAFETY: `ptr` points to uninitialized memory allocated for `$state`, and the
                // other arguments satisfy the requirements of `$state::init`.
                unsafe {
                    let _ = pin_init::PinInit::__pinned_init(
                        $state::init(holder, $( $arg ),*),
                        ptr,
                    );
                }
            }
        }
    };
}
pub(crate) use impl_peered_dispatcher_state_init;

/// Helper macro to generate standard `rust_<type>_state_init` FFI trampolines.
macro_rules! impl_dispatcher_state_init {
    ($type:ident, $state:ident $(, $arg:ident : $arg_ty:ty)* $(,)?) => {
        paste::paste! {
            /// Initializes a `$state` in-place using `$state::init(dispatcher, ...)`.
            ///
            /// # Safety
            ///
            /// `ptr` must point to uninitialized memory of at least `size_of::<$state>()` bytes,
            /// `dispatcher` must point to the enclosing `$type`, and the other arguments must
            /// satisfy the requirements of `$state::init`.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn [<rust_ $type:snake _state_init>](
                ptr: *mut $state,
                dispatcher: *const $type,
                $( $arg : $arg_ty ),*
            ) {
                // SAFETY: `ptr` points to uninitialized memory allocated for `$state`, and the
                // other arguments satisfy the requirements of `$state::init`.
                unsafe {
                    let _ = pin_init::PinInit::__pinned_init(
                        $state::init(dispatcher, $( $arg ),*),
                        ptr,
                    );
                }
            }
        }
    };
}
pub(crate) use impl_dispatcher_state_init;

fbl::impl_opaque_ref_counted_facade!(
    /// Base facade type for kernel Dispatchers.
    #[repr(align(8))]
    pub struct Dispatcher,
    cpp_dispatcher_recycle,
    cpp_dispatcher_get_ref_counted,
);

/// A facade for a concrete dispatcher class, which unlike the `Dispatcher` facade has a kind of
/// its own. Implemented by the facade macros.
pub trait DispatcherSubtype: DispatcherOps {
    /// The kind of the concrete class this facade describes.
    const KIND: DispatcherKind;
}

/// Gives access to the `Dispatcher` base of a dispatcher facade, including through a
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

/// The behavior of a concrete dispatcher class. Every dispatcher facade implements it.
///
/// Within `crate::object`, `Dispatcher::as_dyn` returns a `&dyn DispatcherImpl` for any
/// dispatcher, and `Dispatcher::visit` calls into it with static dispatch. The `Dispatcher`
/// methods of the same names (except [`Dispatcher::is_waitable`], which checks a compile-time
/// bitmask derived from each facade's `IS_WAITABLE` constant) and `DispatcherOps::on_zero_handles`
/// dispatch to this trait through `Dispatcher::visit`.
///
/// An implementation that forwards to an inherent method of its facade must name that method by
/// path (`Self::get_name(self, out_name)`), never call it as `self.get_name(out_name)`. If the
/// facade has no inherent method of that name, the method call finds the `Dispatcher` one through
/// `Deref`, which dispatches back to the implementation and recurses without end.
pub trait DispatcherImpl: DispatcherBase {
    /// Returns the koid of the object this one is related to, such as the peer of a peered
    /// dispatcher or the process of a thread, or `ZX_KOID_INVALID`.
    #[inline]
    fn get_related_koid(&self) -> zx_koid_t {
        ZX_KOID_INVALID
    }

    /// Returns whether this dispatcher supports waiting on signals.
    ///
    /// Callers invoke this while holding the dispatcher's `CriticalMutex` (for example,
    /// `Dispatcher::UpdateStateLocked`) or the handle table read lock (for example,
    /// `sys_port_cancel`), so implementations must not acquire locks, block, or access
    /// lock-guarded state.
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
    disp.base().update_state(clear_mask, set_mask);
    Ok(())
}

/// An operation that [`Dispatcher::visit`] applies to the facade of a dispatcher's concrete
/// class.
pub(super) trait DispatcherVisitor {
    /// The result of the operation.
    type Output;

    /// Applies the operation to `disp`, the facade of a dispatcher whose concrete class `T`
    /// describes.
    fn visit<T: DispatcherImpl>(self, disp: &T) -> Self::Output;
}

/// The visitors that dispatch the methods of [`Dispatcher`] and
/// [`DispatcherOps::on_zero_handles`] to the [`DispatcherImpl`] of a dispatcher's concrete class.
mod visitors {
    use super::{DispatcherImpl, DispatcherVisitor};
    use zx_status::Status;
    use zx_types::{ZX_MAX_NAME_LEN, zx_koid_t};

    /// Calls [`DispatcherImpl::get_related_koid`].
    pub(super) struct GetRelatedKoid;

    impl DispatcherVisitor for GetRelatedKoid {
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

    impl DispatcherVisitor for UserSignalSelf {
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

    impl DispatcherVisitor for UserSignalPeer {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.user_signal_peer(self.clear_mask, self.set_mask)
        }
    }

    /// Calls [`DispatcherImpl::on_zero_handles`].
    pub(super) struct OnZeroHandles;

    impl DispatcherVisitor for OnZeroHandles {
        type Output = ();

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) {
            disp.on_zero_handles();
        }
    }

    /// Calls [`DispatcherImpl::get_name`].
    pub(super) struct GetName<'a>(pub(super) &'a mut [u8; ZX_MAX_NAME_LEN]);

    impl DispatcherVisitor for GetName<'_> {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.get_name(self.0)
        }
    }

    /// Calls [`DispatcherImpl::set_name`].
    pub(super) struct SetName<'a>(pub(super) &'a [u8]);

    impl DispatcherVisitor for SetName<'_> {
        type Output = Result<(), Status>;

        #[inline]
        fn visit<T: DispatcherImpl>(self, disp: &T) -> Result<(), Status> {
            disp.set_name(self.0)
        }
    }
}

/// Returns the value of the `DispatcherKind` with object type `obj_type` and variant `variant`.
const fn kind_value(obj_type: zx_obj_type_t, variant: u8) -> u8 {
    assert!(obj_type & !(kDispatcherKindObjTypeMask as zx_obj_type_t) == 0);
    assert!(variant <= u8::MAX >> kDispatcherKindVariantShift);
    (obj_type as u8) | (variant << kDispatcherKindVariantShift)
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

/// Defines `DispatcherKind`, and everything else that depends on the set of kinds, from one list.
///
/// Each entry names a concrete C++ dispatcher class without its `Dispatcher` suffix, its object
/// type, its variant if another class has the same object type, and the facade that implements
/// its behavior in Rust.
macro_rules! define_dispatcher_kinds {
    ($($kind:ident($obj_type:expr $(, $variant:expr)?) => $facade:ident,)+) => {
        /// Names the concrete class of a [`Dispatcher`], like the C++ `DispatcherKind`.
        ///
        /// The low bits of a kind are the object type of its class, and the bits from
        /// `kDispatcherKindVariantShift` up tell apart classes that share an object type. Every
        /// `Dispatcher` stores its kind in a canary, where [`Dispatcher::kind`] reads it.
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum DispatcherKind {
            $(
                #[doc = concat!("A C++ `", stringify!($kind), "Dispatcher`.")]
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
            /// Because `kDispatcherKindVariantShift == 6`, all variant-0 kinds (the 31 base object
            /// types) have values in `0..64` and occupy the low word, while variant-1 kinds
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
            /// facade's `IS_WAITABLE` constant.
            const WAITABLE_MASK: u128 = {
                let mut mask = 0u128;
                $(
                    assert!(
                        (Self::$kind as u32) < Self::MASK_MAX_KIND as u32,
                        "DispatcherKind value exceeds 128-bit mask capacity",
                    );
                    if $facade::IS_WAITABLE {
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
                        Self::$kind => $facade::IS_WAITABLE,
                    )+
                }
            }

            /// Returns the kind whose value is `raw`, or `None` if there is none.
            #[inline]
            pub const fn from_raw(raw: u8) -> Option<Self> {
                Self::FROM_RAW[raw as usize]
            }
        }

        /// A reference to a dispatcher as the facade of its concrete class, for code that
        /// handles each kind. Returned by [`Dispatcher::classify`].
        // Giving each variant its `DispatcherKind` discriminant lets `Dispatcher::classify` return
        // `(kind, self)` directly without a tag-remapping branch tree.
        #[repr(u8)]
        #[derive(Clone, Copy)]
        pub enum DispatcherRef<'a> {
            $(
                #[doc = concat!("A C++ `", stringify!($kind), "Dispatcher`.")]
                $kind(&'a $facade) = DispatcherKind::$kind as u8,
            )+
        }

        impl Dispatcher {
            /// Returns this dispatcher as a trait object for the facade of its concrete class.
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
                            // SAFETY: `$facade` is the facade of objects of this kind.
                            let facade: &$facade = unsafe { self.as_facade_unchecked() };
                            facade as &dyn DispatcherImpl
                        }
                    )+
                }
            }

            /// Applies `visitor` to the facade of this dispatcher's concrete class.
            ///
            /// The call to `visitor.visit()` is statically dispatched: each kind calls its own
            /// monomorphization.
            pub(super) fn visit<V: DispatcherVisitor>(&self, visitor: V) -> V::Output {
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
                                // SAFETY: `$facade` is the facade of objects of this kind.
                                let facade: &$facade = unsafe { self.as_facade_unchecked() };
                                visitor.visit(facade)
                            }
                        )+
                        _ => kind_canary_failed(value),
                    }
                }
            }

            /// Returns this dispatcher as the facade of its concrete class.
            #[inline]
            pub fn classify(&self) -> DispatcherRef<'_> {
                match self.kind() {
                    $(
                        DispatcherKind::$kind => {
                            // SAFETY: `$facade` is the facade of objects of this kind.
                            DispatcherRef::$kind(unsafe { self.as_facade_unchecked() })
                        }
                    )+
                }
            }
        }

        // The facade of each kind describes objects of the kind's object type, and is the facade
        // of a kind with that object type.
        $(
            zr::static_assert!(matches!(
                <$facade as DispatcherOps>::TYPE,
                Some(obj_type) if obj_type == DispatcherKind::$kind.obj_type()
            ));
            zr::static_assert!(matches!(
                <$facade as DispatcherOps>::TYPE,
                Some(obj_type) if obj_type == <$facade as DispatcherSubtype>::KIND.obj_type()
            ));
        )+
    };
}

// LINT.IfChange(DispatcherKind)
define_dispatcher_kinds! {
    Process(ZX_OBJ_TYPE_PROCESS) => ProcessDispatcher,
    Thread(ZX_OBJ_TYPE_THREAD) => ThreadDispatcher,
    VmObject(ZX_OBJ_TYPE_VMO) => VmObjectDispatcher,
    Channel(ZX_OBJ_TYPE_CHANNEL) => ChannelDispatcher,
    Event(ZX_OBJ_TYPE_EVENT) => EventDispatcher,
    Port(ZX_OBJ_TYPE_PORT) => PortDispatcher,
    Interrupt(ZX_OBJ_TYPE_INTERRUPT) => InterruptDispatcher,
    Log(ZX_OBJ_TYPE_DEBUGLOG) => LogDispatcher,
    Socket(ZX_OBJ_TYPE_SOCKET) => SocketDispatcher,
    Resource(ZX_OBJ_TYPE_RESOURCE) => ResourceDispatcher,
    EventPair(ZX_OBJ_TYPE_EVENTPAIR) => EventPairDispatcher,
    Job(ZX_OBJ_TYPE_JOB) => JobDispatcher,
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
    IoBuffer(ZX_OBJ_TYPE_IOB) => IoBufferDispatcher,
    Counter(ZX_OBJ_TYPE_COUNTER) => CounterDispatcher,
    IoBufferSharedRegion(ZX_OBJ_TYPE_IOB_SHARED_REGION) => IoBufferSharedRegionDispatcher,
    Sampler(ZX_OBJ_TYPE_SAMPLER) => SamplerDispatcher,
    // A `MemoryStallEventDispatcher` is an `EventDispatcher`.
    MemoryStallEvent(ZX_OBJ_TYPE_EVENT, kDispatcherKindVariantMemoryStallEvent) => EventDispatcher,
}
// LINT.ThenChange(//zircon/kernel/object/include/object/dispatcher.h:DispatcherKind)

impl DispatcherKind {
    /// Returns the object type of dispatchers of this kind.
    #[inline]
    pub const fn obj_type(self) -> zx_obj_type_t {
        (self as u8 & kDispatcherKindObjTypeMask) as zx_obj_type_t
    }

    /// Returns the kind of the class that is the only one with object type `obj_type`, that is,
    /// the kind with that object type and variant 0.
    ///
    /// # Panics
    ///
    /// Panics if there is no such kind. The facade macros call this in constant context, where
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
        if value & kDispatcherKindCanaryMagicMask != kDispatcherKindCanaryMagic {
            return None;
        }
        Some((value & !kDispatcherKindCanaryMagicMask) as u8)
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
zr::static_assert!(kDispatcherKindVariantShift < u8::BITS);
zr::static_assert!(ZX_OBJ_TYPE_UPPER_BOUND <= 1 << kDispatcherKindVariantShift);
zr::static_assert!(
    kDispatcherKindVariantMemoryStallEvent <= u8::MAX >> kDispatcherKindVariantShift
);
zr::static_assert!(
    kDispatcherKindCanaryMagic == fbl::magic(b"DISP") & kDispatcherKindCanaryMagicMask
);
zr::static_assert!(!kDispatcherKindCanaryMagicMask == u8::MAX as u32);
// The 64-bit bitmask word boundary matches the variant bit, so all variant-0 kinds fit in the
// low 64-bit word and variant-1 kinds fit in the high 64-bit word.
zr::static_assert!(1u32 << kDispatcherKindVariantShift == DispatcherKind::MASK_WORD_BITS as u32);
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
// facade of the concrete class take two.
zr::static_assert!(core::mem::size_of::<RefPtr<Dispatcher>>() == core::mem::size_of::<usize>());
zr::static_assert!(
    core::mem::size_of::<&dyn DispatcherImpl>() == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<DispatcherRef<'static>>() == 2 * core::mem::size_of::<usize>()
);

/// Exposes the provenance of the allocation that holds a freshly constructed C++ `Dispatcher`, so
/// that Rust can later recover it from a `&Dispatcher`, which as a reference to a zero-sized
/// facade grants access to no bytes, via `core::ptr::with_exposed_provenance`.
///
/// The C++ `Dispatcher` constructor calls this through the `extern "C"` declaration in
/// `zircon/kernel/object/dispatcher.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_expose_provenance(dispatcher: *const Dispatcher) {
    let _ = dispatcher.expose_provenance();
}

/// Panics with the message of a failed `fbl::Canary` check.
#[cold]
#[inline(never)]
fn kind_canary_failed(observed: u32) -> ! {
    panic!(
        "Invalid canary (expt: {:06x}xx, got: {:08x})",
        kDispatcherKindCanaryMagic >> 8,
        observed
    );
}

impl Dispatcher {
    /// Reads the raw 32-bit kind canary of this `Dispatcher`.
    #[inline]
    fn read_kind_canary(&self) -> u32 {
        // `Dispatcher` is a zero-sized facade, so a pointer derived from `&self` may not access
        // any bytes of the C++ object. Recover the provenance of the whole allocation, which the
        // C++ constructor exposed through `rust_dispatcher_expose_provenance`, instead.
        let canary = core::ptr::with_exposed_provenance::<u32>(
            core::ptr::from_ref(self).addr().wrapping_add(kDispatcherKindCanaryOffset),
        );
        // SAFETY: Every `Dispatcher` has a 4-byte aligned kind canary at
        // `kDispatcherKindCanaryOffset` (statically asserted by its C++ constructor) that stays
        // initialized for as long as the Dispatcher is alive, and whose allocation has exposed
        // provenance. The canary is written only by the C++ constructor and destructor, while
        // they have exclusive access to the object, so this read does not race with a write.
        unsafe { *canary }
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

    /// Returns `self` as a reference to the facade type `T`.
    ///
    /// # Safety
    ///
    /// `T` must describe the object `self` is the base of: it is the facade of `self.kind()`, or
    /// a facade of a base class of that kind's class.
    #[inline]
    unsafe fn as_facade_unchecked<T: DispatcherOps>(&self) -> &T {
        // SAFETY: Facades are zero-sized `#[repr(C)]` views of a C++ object that starts with its
        // `Dispatcher` base, and the caller guarantees that `T` describes this object.
        unsafe { &*(self as *const Self).cast::<T>() }
    }

    /// Returns a pointer to `disp`'s embedded [`DeferredDeleteNode`].
    ///
    /// # Safety
    ///
    /// `disp` must be the C++ `Dispatcher` base-subobject pointer of a valid, live `Dispatcher`.
    #[inline]
    pub(crate) unsafe fn delete_node_raw(disp: NonNull<Self>) -> NonNull<DeferredDeleteNode> {
        // SAFETY: Caller guarantees `disp` is the base-subobject pointer of a valid, live
        // `Dispatcher`.
        unsafe { cpp_dispatcher_get_delete_node(disp) }
    }

    /// Destroys and frees `disp` (C++ `delete disp` through the virtual `~Dispatcher`) after it
    /// has been unlinked from the deferred deletion queue.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// * `disp` is the `Dispatcher` base-subobject pointer that `Dispatcher::fbl_recycle` passed
    ///   (as `this`) to `DeferredDeleter::EnqueueDispatcher`, for an object allocated with a C++
    ///   new-expression, so that `delete` through the virtual `~Dispatcher` is valid.
    /// * The object's reference count has reached zero, the caller owns it exclusively, and its
    ///   embedded [`DeferredDeleteNode`] is unqueued.
    /// * Ownership is consumed: neither `disp` nor any pointer or reference derived from it is
    ///   used after this call.
    /// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread`
    ///   / `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), with
    ///   interrupts enabled once the scheduler is active on the calling CPU, and holds no
    ///   spinlocks, `ChainLockTransaction`, or locks conflicting with `disp`'s destructor.
    /// * Any `DeferredDeleteScope` installed on the calling thread has no aliasing Rust references
    ///   (`&` or `&mut`), since `~Dispatcher` may transitively drop other `Dispatcher`s and
    ///   enqueue them via `Dispatcher::fbl_recycle`.
    #[inline]
    pub(crate) unsafe fn destroy_deferred(disp: NonNull<Self>) {
        // SAFETY: Caller guarantees `disp` is the uniquely owned (`refcount == 0`), unqueued
        // base-subobject pointer of a C++ new-expression allocation, relinquishes it here, runs on
        // an initialized current `Thread` pointer in blockable thread context with interrupts
        // enabled (once the scheduler is active on the calling CPU) and no spinlocks,
        // `ChainLockTransaction`, or conflicting locks held, and holds no aliasing Rust references
        // (`&` or `&mut`) to any installed `DeferredDeleteScope` (required if `~Dispatcher`
        // transitively enqueues another `Dispatcher`).
        unsafe { cpp_dispatcher_destroy_deferred(disp) };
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
        // byte is a known `DispatcherKind` (catching corruption or C++/Rust enum drift). In
        // release builds, `get_type()` sits on hot handle-lookup paths, so we check only the magic
        // prefix (matching C++ `DispatcherKindCanary::kind()`) and mask the low byte directly to
        // avoid the `FROM_RAW` table lookup and extra branch. Both branches produce the same
        // `zx_obj_type_t` for any valid `Dispatcher` because every `DispatcherKind` stores its
        // object type in the `kDispatcherKindObjTypeMask` bits and `DispatcherKind::obj_type()`
        // extracts those exact bits.
        if cfg!(debug_assertions) {
            self.kind().obj_type()
        } else {
            let value = self.read_kind_canary();
            let Some(raw) = DispatcherKind::raw_from_canary(value) else {
                kind_canary_failed(value);
            };
            (raw & kDispatcherKindObjTypeMask) as zx_obj_type_t
        }
    }

    /// Returns the kernel object ID (KOID) of this Dispatcher.
    #[inline]
    pub fn get_koid(&self) -> zx_types::zx_koid_t {
        // SAFETY: self is a valid reference to an initialized Dispatcher.
        unsafe { super::dispatcher_ffi::cpp_dispatcher_get_koid(self) }
    }

    /// Returns the koid of the object this Dispatcher is related to, such as the peer of a peered
    /// dispatcher or the process of a thread, or `ZX_KOID_INVALID`.
    #[inline]
    pub fn get_related_koid(&self) -> zx_types::zx_koid_t {
        self.visit(visitors::GetRelatedKoid)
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
    #[inline]
    pub(super) unsafe fn add_observer(
        &self,
        observer: *mut SignalObserver,
        handle: *const core::ffi::c_void,
        signals: zx_types::zx_signals_t,
    ) -> Result<(), Status> {
        // SAFETY: `self` is a valid `Dispatcher` and caller upholds the `observer` and locking
        // preconditions.
        let status = unsafe { cpp_dispatcher_add_observer(self, observer, handle, signals) };
        Status::ok(status)
    }

    /// Removes an observer from this dispatcher.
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
    #[inline]
    pub(super) unsafe fn remove_observer(
        &self,
        observer: *mut SignalObserver,
        out_signals: &mut zx_types::zx_signals_t,
    ) -> bool {
        // SAFETY: `self` is a valid `Dispatcher`, `observer` is valid and not observing another
        // `Dispatcher` per the caller contract, `self`'s lock is not held, and `out_signals` is a
        // valid mutable reference.
        unsafe { cpp_dispatcher_remove_observer(self, observer, out_signals) }
    }

    /// Returns whether this dispatcher can be viewed as the facade `T`, like the C++
    /// `DownCastDispatcher<T>` check: every dispatcher is a `Dispatcher` (`T::TYPE` is `None`),
    /// and a dispatcher is any other facade `T` if its object type matches `T::TYPE`. So a memory
    /// stall event is an `EventDispatcher`.
    ///
    /// Every safe cast of a `Dispatcher` to a facade, in [`Dispatcher::downcast`] and the handle
    /// table lookups, checks this.
    #[inline]
    pub fn is<T: DispatcherOps>(&self) -> bool {
        T::TYPE.is_none_or(|t| self.get_type() == t)
    }

    /// Safely downcasts a `&Dispatcher` reference to a specific facade reference `&T` if this
    /// dispatcher is an instance of `T` (see [`Dispatcher::is`]).
    #[inline]
    pub fn downcast<T: DispatcherOps>(&self) -> Option<&T> {
        if self.is::<T>() {
            // SAFETY: By `DispatcherOps`'s safety contract and `self.is::<T>()`, `T` is either
            // `Dispatcher` (`T::TYPE` is `None`) or a zero-sized `#[repr(C)]` facade whose
            // `T::TYPE` matches `Some(self.get_type())` and describes this C++ dispatcher object.
            unsafe { Some(self.as_facade_unchecked()) }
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
    pub fn current_handle_count(&self) -> u32 {
        // SAFETY: self is a valid Dispatcher reference.
        unsafe { cpp_dispatcher_current_handle_count(self) }
    }

    /// Increments the handle count pointing to this dispatcher.
    pub fn increment_handle_count(&self) {
        // SAFETY: self is a valid Dispatcher reference.
        unsafe { cpp_dispatcher_increment_handle_count(self) };
    }

    /// Decrements the handle count pointing to this dispatcher. Returns true if count reached zero.
    pub fn decrement_handle_count(&self) -> bool {
        // SAFETY: self is a valid Dispatcher reference.
        unsafe { cpp_dispatcher_decrement_handle_count(self) }
    }

    /// Returns whether this dispatcher supports waiting on signals.
    ///
    /// # Panics
    ///
    /// Panics like a failed `fbl::Canary` check if the kind canary does not hold the magic and a
    /// valid kind, that is, if this Dispatcher is corrupt or has been destroyed.
    #[inline]
    pub fn is_waitable(&self) -> bool {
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

    /// Cancels observers waiting on `handle` for this dispatcher.
    ///
    /// May only be called when `self.is_waitable()` is true.
    #[inline]
    pub fn cancel(&self, handle: HandleRef<'_>) {
        // SAFETY: self is a valid Dispatcher reference and handle is a valid HandleRef.
        unsafe { cpp_dispatcher_cancel(self, handle.as_ptr().cast()) }
    }

    /// Cancels wait operations on this dispatcher for the given handle pointer.
    pub fn cancel_raw(&self, handle: *const core::ffi::c_void) {
        // SAFETY: self is a valid Dispatcher reference.
        unsafe { cpp_dispatcher_cancel(self, handle) };
    }

    /// Like [`Self::cancel`], but issued via `zx_port_cancel()`.
    ///
    /// Returns `true` if an observer was canceled.
    ///
    /// # Panics
    ///
    /// Panics if `self.is_waitable()` is false.
    #[inline]
    pub fn cancel_by_key(
        &self,
        handle: HandleRef<'_>,
        port: &super::port_dispatcher::PortDispatcher,
        key: u64,
    ) -> bool {
        assert!(self.is_waitable());
        // SAFETY: `self` is a valid `Dispatcher` reference, `handle` is a valid `HandleRef`, and
        // `port` is a valid `PortDispatcher` reference.
        unsafe { cpp_dispatcher_cancel_by_key(self, handle.as_ptr().cast(), port, key) }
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

    /// Makes a port observer which will be triggered when any `signals` are asserted or canceled
    /// when `key` is canceled or `handle` is closed.
    ///
    /// `handle` must be borrowed while holding a read lock on the handle table containing it.
    ///
    /// If `options` does not contain `ZX_WAIT_ASYNC_EDGE`, the signal state is checked on entry
    /// and the observer may be triggered immediately.
    #[inline]
    pub fn make_port_observer(
        &self,
        options: u32,
        handle: HandleRef<'_>,
        signals: zx_types::zx_signals_t,
        key: u64,
        port: &super::port_dispatcher::PortDispatcher,
    ) -> Result<(), Status> {
        // SAFETY: `self` is a valid `Dispatcher` reference, `handle` is a valid `HandleRef`
        // protected by the handle table lock, and `port` is a valid `PortDispatcher` reference.
        let status = unsafe {
            cpp_dispatcher_make_port_observer(
                self,
                options,
                handle.as_ptr().cast(),
                signals,
                key,
                port,
            )
        };
        Status::ok(status)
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
    #[inline]
    pub fn poll_signals(&self) -> zx_types::zx_signals_t {
        // SAFETY: `self` is a valid `Dispatcher` reference.
        unsafe { cpp_dispatcher_poll_signals(self) }
    }

    /// Cancels observers matching `handle`, `port`, and `key`.
    #[cfg(ktest)]
    #[inline]
    pub fn cancel_by_key_raw(
        &self,
        handle: *const core::ffi::c_void,
        port: *const core::ffi::c_void,
        key: u64,
    ) -> bool {
        assert!(self.is_waitable());
        // SAFETY: `self` is a valid `Dispatcher` reference, and `cpp_dispatcher_cancel_by_key`
        // only compares `handle` and `port` by address without dereferencing them.
        unsafe { cpp_dispatcher_cancel_by_key(self, handle, port.cast(), key) }
    }
}

impl sealed::Sealed for Dispatcher {}

// SAFETY: `Dispatcher` is the zero-sized `#[repr(C, align(8))]` base facade generated by
// `impl_opaque_ref_counted_facade!` for the C++ `Dispatcher` base class, `TYPE` is `None`
// (allowed only for `Dispatcher`), `LockClass` is `()` (no lock token is exposed on the base
// facade), and `dispatcher(&self)` returns `self`.
unsafe impl DispatcherOps for Dispatcher {
    type LockClass = ();
    // Every dispatcher is a `Dispatcher`, whatever its object type.
    const TYPE: Option<zx_types::zx_obj_type_t> = None;

    fn dispatcher(&self) -> *const Dispatcher {
        self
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
#[repr(C)]
pub struct PeeredState<T: fbl::IsOpaqueRefCounted> {
    peer_koid: RelaxedAtomicU64,
    pub holder: RefPtr<PeerHolder<T>>,
    #[guarded_by(mu)]
    pub peer: Option<RefPtr<T>>,
    #[mutex(PeerHolderMuClass<T>)]
    pub mu: KMutex<ksync::PhantomMutex>,
}

impl<T: fbl::IsOpaqueRefCounted> PeeredState<T> {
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
    use crate::object::{EventDispatcher, PortDispatcher};
    use core::cell::Cell;
    use core::ffi::c_void;
    use core::pin::Pin;
    use core::ptr;
    use unittest::{expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok};
    use zx_status::Status;
    use zx_types::{ZX_SIGNAL_NONE, zx_signals_t};

    const TEST_SIGNAL1: zx_signals_t = 1;
    const TEST_SIGNAL2: zx_signals_t = 2;

    struct TestSignalObserverState {
        signals: Cell<zx_signals_t>,
        cancel_called: Cell<bool>,
        match_called: Cell<bool>,
        port: *const c_void,
        key: u64,
    }

    struct TestSignalObserver<'a> {
        observer: CallbackSignalObserver,
        registered: Cell<bool>,
        dispatcher: &'a Dispatcher,
        state: TestSignalObserverState,
    }

    impl<'a> TestSignalObserver<'a> {
        fn new_in_place(dispatcher: &'a Dispatcher) -> Self {
            Self::new_with_key(dispatcher, ptr::null(), 0)
        }

        fn new_with_key(dispatcher: &'a Dispatcher, port: *const c_void, key: u64) -> Self {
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
            /// # Safety
            ///
            /// `ctx` must point to a valid `TestSignalObserverState`.
            unsafe fn matches_key(ctx: *const c_void, port: *const c_void, key: u64) -> bool {
                // SAFETY: `ctx` points to a valid `TestSignalObserverState`.
                let state = unsafe { &*ctx.cast::<TestSignalObserverState>() };
                !state.port.is_null() && port == state.port && key == state.key
            }

            Self {
                observer: CallbackSignalObserver::new(on_match, on_cancel, matches_key),
                registered: Cell::new(false),
                dispatcher,
                state: TestSignalObserverState {
                    signals: Cell::new(ZX_SIGNAL_NONE),
                    cancel_called: Cell::new(false),
                    match_called: Cell::new(false),
                    port,
                    key,
                },
            }
        }

        fn init(self: Pin<&Self>) -> *mut SignalObserver {
            let self_ref = self.get_ref();
            self_ref.observer.set_ctx(ptr::from_ref(&self_ref.state).cast());
            self_ref.registered.set(true);
            self_ref.observer.as_signal_observer_ptr()
        }

        fn match_called(&self) -> bool {
            self.state.match_called.get()
        }

        fn cancel_called(&self) -> bool {
            self.state.cancel_called.get()
        }

        fn signals(&self) -> zx_signals_t {
            self.state.signals.get()
        }
    }

    impl Drop for TestSignalObserver<'_> {
        fn drop(&mut self) {
            if self.registered.get() {
                let obs_ptr = ptr::from_mut(&mut self.observer).cast::<SignalObserver>();
                let mut signals: zx_signals_t = 0;
                // SAFETY: `self` was stack-pinned when `init` was called, `obs_ptr` has provenance
                // over `self.observer` with no live aliasing reference across the call,
                // `self.observer` was only ever registered with single-threaded `self.dispatcher`,
                // and `self.dispatcher`'s lock is not held.
                unsafe {
                    let _ = self.dispatcher.remove_observer(obs_ptr, &mut signals);
                }
            }
        }
    }

    /// TestBasicMatch
    #[test]
    fn test_basic_match() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();

        // Add observer.
        // SAFETY: `obs_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs_ptr, ptr::null(), TEST_SIGNAL1) });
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
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();
        // SAFETY: `obs_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs_ptr, ptr::null(), TEST_SIGNAL1) });
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());
    }

    /// TestCancelled
    #[test]
    fn test_cancelled() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();
        let dummy_handle: usize = 0;
        let handle_ptr = ptr::from_ref(&dummy_handle).cast::<c_void>();
        let dummy_handle2: usize = 0;
        let handle2_ptr = ptr::from_ref(&dummy_handle2).cast::<c_void>();

        // Add observer.
        // SAFETY: `obs_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs_ptr, handle_ptr, TEST_SIGNAL1) });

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
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();

        // Add observer.
        // SAFETY: `obs_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs_ptr, ptr::null(), TEST_SIGNAL1) });

        // Unrelated signal arrives.
        tracker.update_state(0, TEST_SIGNAL2);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // Remove observer.
        let mut signals: zx_signals_t = 0;
        // SAFETY: `obs_ptr` is stack-pinned, registered only on `tracker`, and no locks are held.
        expect_true!(unsafe { tracker.remove_observer(obs_ptr, &mut signals) });
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL2, signals);

        // Removing again fails.
        // SAFETY: `obs_ptr` is stack-pinned, already unlinked from `tracker`, and no locks are
        // held.
        expect_false!(unsafe { tracker.remove_observer(obs_ptr, &mut signals) });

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
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();

        // Add observer.
        // SAFETY: `obs_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs_ptr, ptr::null(), TEST_SIGNAL1) });

        // Trigger the observer's signal.
        tracker.update_state(0, TEST_SIGNAL1);
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());

        // Remove observer.
        let mut signals: zx_signals_t = 0;
        // SAFETY: `obs_ptr` is stack-pinned, already unlinked from `tracker`, and no locks are
        // held.
        expect_false!(unsafe { tracker.remove_observer(obs_ptr, &mut signals) });
        expect_true!(observer.match_called());
        expect_false!(observer.cancel_called());
        expect_eq!(TEST_SIGNAL1, observer.signals());
    }

    /// Tests that a dispatcher that is not waitable takes no observers.
    #[test]
    fn test_add_observer_not_waitable() {
        // The C++ `Dispatcher::AddObserver` asks Rust whether the dispatcher is waitable.
        let (handle, _rights) = unwrap_ok!(PortDispatcher::create(0));
        let tracker: &Dispatcher = handle.dispatcher();
        let observer = core::pin::pin!(TestSignalObserver::new_in_place(tracker));
        let observer = observer.into_ref();
        let obs_ptr = observer.init();

        // SAFETY: Each precondition of `Dispatcher::add_observer` holds:
        // - `obs_ptr` comes from `init()`, so it points to the `SignalObserver` base at offset 0
        //   of the `CallbackSignalObserver` inside `observer`. That observer is live, was built
        //   with `SignalObserverType::Callback`, and `obs_ptr` has provenance over all of it.
        //   This is its first registration with any `Dispatcher`.
        // - `observer` is pinned on this stack frame and only shared references to it are used
        //   below. A port is not waitable, so the call is expected to return `Err` without
        //   registering it. If it were registered, `TestSignalObserver::drop` would remove it
        //   before `handle` is dropped, since `handle` is declared first and keeps `tracker`
        //   alive.
        // - `init()` pointed the callback context at `observer.state`, a
        //   `TestSignalObserverState` that lives as long as `observer`, which is all that
        //   `on_match` and `on_cancel` require.
        // - This thread holds no dispatcher lock.
        let result = unsafe { tracker.add_observer(obs_ptr, ptr::null(), TEST_SIGNAL1) };
        expect_err!(result, Status::NOT_SUPPORTED);
        expect_false!(observer.match_called());
        expect_false!(observer.cancel_called());

        // The observer was not added, and `remove_observer` may only be called on a waitable
        // dispatcher, so keep `TestSignalObserver::drop` from calling it.
        if result.is_err() {
            observer.registered.set(false);
        }
    }

    /// TestRemoveByKey
    #[test]
    fn test_remove_by_key() {
        let (handle, _rights) = unwrap_ok!(EventDispatcher::create());
        let tracker = handle.dispatcher();
        let dummy_handle: usize = 0;
        let handle_ptr = ptr::from_ref(&dummy_handle).cast::<c_void>();
        let dummy_handle2: usize = 0;
        let handle2_ptr = ptr::from_ref(&dummy_handle2).cast::<c_void>();
        let dummy_port: usize = 0;
        let port_ptr = ptr::from_ref(&dummy_port).cast::<c_void>();
        let dummy_port2: usize = 0;
        let port2_ptr = ptr::from_ref(&dummy_port2).cast::<c_void>();
        const KEY1: u64 = 1;
        const KEY2: u64 = 2;

        // Add two observers with different keys.
        let observer1 = core::pin::pin!(TestSignalObserver::new_with_key(tracker, port_ptr, KEY1));
        let observer1 = observer1.into_ref();
        let observer2 = core::pin::pin!(TestSignalObserver::new_with_key(tracker, port_ptr, KEY2));
        let observer2 = observer2.into_ref();
        let obs1_ptr = observer1.init();
        let obs2_ptr = observer2.init();
        // SAFETY: `obs1_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs1_ptr, handle_ptr, TEST_SIGNAL1) });
        // SAFETY: `obs2_ptr` is stack-pinned on `tracker` with whole-struct provenance and no
        // locks held.
        expect_ok!(unsafe { tracker.add_observer(obs2_ptr, handle_ptr, TEST_SIGNAL2) });

        // Cancelling with wrong handle, wrong port, or wrong key does not match.
        expect_false!(tracker.cancel_by_key_raw(handle2_ptr, port_ptr, KEY1));
        expect_false!(tracker.cancel_by_key_raw(handle_ptr, port2_ptr, KEY1));
        expect_false!(tracker.cancel_by_key_raw(handle_ptr, port_ptr, 0x321));

        // Cancel observer 1 by key.
        expect_true!(tracker.cancel_by_key_raw(handle_ptr, port_ptr, KEY1));
        expect_false!(observer1.match_called());
        expect_true!(observer1.cancel_called());
        expect_false!(observer2.match_called());
        expect_false!(observer2.cancel_called());

        // Ensure observer 2 still works.
        tracker.update_state(0, TEST_SIGNAL1 | TEST_SIGNAL2);
        expect_false!(observer1.match_called());
        expect_true!(observer2.match_called());
    }
}

/// Tests for dispatcher kinds and the dispatch on them.
#[cfg(ktest)]
#[unittest::suite(name = "dispatcher")]
mod kind_tests {
    use super::{Dispatcher, DispatcherImpl, DispatcherKind, DispatcherRef, DispatcherVisitor};
    use crate::object::dispatcher_ffi::rust_dispatcher_on_zero_handles;
    use crate::object::resource_dispatcher::ResourceStorage;
    use crate::object::virtual_interrupt_dispatcher::VirtualInterruptDispatcher;
    use crate::object::{
        ChannelDispatcher, ClockDispatcher, CounterDispatcher, EventDispatcher,
        EventPairDispatcher, FifoDispatcher, HandleOwner, IoBufferDispatcher, JobDispatcher,
        PagerDispatcher, PortDispatcher, ProcessDispatcher, ResourceDispatcher, SocketDispatcher,
        ThreadDispatcher, get_root_job_dispatcher,
    };
    use object_constants_rs::{kDispatcherKindCanaryMagic, kDispatcherKindCanaryMagicMask};
    use pin_init::stack_pin_init;
    use unittest::{
        expect_eq, expect_err, expect_false, expect_ok, expect_true, subtest, unwrap_ok,
    };
    use zerocopy::FromZeros;
    use zx_status::Status;
    use zx_types::{
        ZX_COUNTER_SIGNALED, ZX_EVENT_SIGNALED, ZX_EVENTPAIR_PEER_CLOSED, ZX_INTERRUPT_VIRTUAL,
        ZX_IOB_ACCESS_EP0_CAN_MAP_READ, ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE,
        ZX_IOB_DISCIPLINE_TYPE_NONE, ZX_IOB_REGION_TYPE_PRIVATE, ZX_KOID_INVALID, ZX_MAX_NAME_LEN,
        ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_COUNTER, ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_EVENTPAIR,
        ZX_OBJ_TYPE_FIFO, ZX_OBJ_TYPE_NONE, ZX_OBJ_TYPE_SOCKET, ZX_OBJECT_SIGNAL_3,
        ZX_OBJECT_SIGNAL_4, ZX_RSRC_KIND_MMIO, ZX_SYSTEM_MEMORY_STALL_SOME, ZX_USER_SIGNAL_0,
        ZX_USER_SIGNAL_1, ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, zx_clock_create_args_v1_t,
        zx_iob_region_t, zx_koid_t, zx_obj_type_t, zx_signals_t,
    };

    struct VisitObjType;

    impl DispatcherVisitor for VisitObjType {
        type Output = zx_obj_type_t;

        fn visit<T: DispatcherImpl>(self, disp: &T) -> zx_obj_type_t {
            disp.base().get_type()
        }
    }

    struct VisitRelatedKoid;

    impl DispatcherVisitor for VisitRelatedKoid {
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
    }

    /// Tests that `on_zero_handles` reaches the concrete class however the last handle goes away.
    #[test]
    fn on_zero_handles() {
        // An eventpair endpoint with no handles left tells its peer that it has closed.
        // A `KernelHandle` to the facade of the concrete class.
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

        // A C++ `KernelHandle`, which calls `Dispatcher::on_zero_handles()`.
        let (ep0, ep1, _rights) = unwrap_ok!(EventPairDispatcher::create());
        let disp1: &Dispatcher = ep1.dispatcher();
        let ep0 = ep0.release();
        expect_false!(has_signals(disp1, ZX_EVENTPAIR_PEER_CLOSED));
        rust_dispatcher_on_zero_handles(&ep0);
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
        let value = kDispatcherKindCanaryMagic | DispatcherKind::MemoryStallEvent as u32;
        expect_true!(DispatcherKind::from_canary(value) == Some(DispatcherKind::MemoryStallEvent));
        // A destroyed canary, a missing kind and a wrong magic are rejected.
        expect_true!(DispatcherKind::from_canary(0).is_none());
        expect_true!(DispatcherKind::from_canary(kDispatcherKindCanaryMagic).is_none());
        let wrong_magic = value ^ kDispatcherKindCanaryMagicMask;
        expect_true!(DispatcherKind::from_canary(wrong_magic).is_none());
        // No concrete class has the `Dispatcher` base's object type, ZX_OBJ_TYPE_NONE.
        expect_true!(DispatcherKind::from_raw(ZX_OBJ_TYPE_NONE as u8).is_none());
    }
}
