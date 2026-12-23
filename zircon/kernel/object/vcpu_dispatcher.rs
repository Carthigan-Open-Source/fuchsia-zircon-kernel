// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{blocking_disallowed, ints_disabled};
use crate::counters::define_kcounter;
use crate::kernel::thread::current_get;
use crate::ksync_kernel::TrackedCriticalMutex;
use core::pin::Pin;
use fbl::{Canary, RefPtr, UniquePtr};
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_RIGHT_DUPLICATE, ZX_RIGHT_EXECUTE, ZX_RIGHT_INSPECT, ZX_RIGHT_READ, ZX_RIGHT_SIGNAL,
    ZX_RIGHT_TRANSFER, ZX_RIGHT_WAIT, ZX_RIGHT_WRITE, zx_info_vcpu_t, zx_port_packet_t,
    zx_rights_t, zx_vaddr_t, zx_vcpu_io_t, zx_vcpu_state_t,
};

use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};
use super::guest_dispatcher::GuestDispatcher;
use super::{KernelHandle, Vcpu};

/// Default rights assigned to a VcpuDispatcher handle (`ZX_DEFAULT_VCPU_RIGHTS`).
pub const DEFAULT_RIGHTS: zx_rights_t = ZX_RIGHT_TRANSFER
    | ZX_RIGHT_DUPLICATE
    | ZX_RIGHT_WAIT
    | ZX_RIGHT_INSPECT
    | ZX_RIGHT_READ
    | ZX_RIGHT_WRITE
    | ZX_RIGHT_EXECUTE
    | ZX_RIGHT_SIGNAL;

define_kcounter!(DISPATCHER_VCPU_CREATE_COUNT, "dispatcher.vcpu.create", Sum);
define_kcounter!(DISPATCHER_VCPU_DESTROY_COUNT, "dispatcher.vcpu.destroy", Sum);

/// Internal state storage for `VcpuDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct VcpuDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"VCPU") }>,

    /// Owned pointer to the underlying `Vcpu` object (not protected by lock).
    ///
    /// Declared before `guest_dispatcher` so that it is dropped first, as it refers to the guest.
    vcpu: Pin<UniquePtr<Vcpu>>,

    /// The guest this VCPU belongs to. Keeps the guest alive for the VCPU's lifetime.
    guest_dispatcher: RefPtr<GuestDispatcher>,

    /// Mutex guarding state operations.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl VcpuDispatcherState {
    /// Initializes the `VcpuDispatcherState`.
    #[inline]
    fn init(
        vcpu: Pin<UniquePtr<Vcpu>>,
        guest_dispatcher: RefPtr<GuestDispatcher>,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_VCPU_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            vcpu,
            guest_dispatcher,
            lock <- KMutex::init(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for VcpuDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_VCPU_DESTROY_COUNT.add(1);
    }
}

/// Dispatcher for hypervisor VCPU objects.
pub type VcpuDispatcher = TypedDispatcher<VcpuDispatcherState>;

// SAFETY: `VcpuDispatcher` is the unique concrete dispatcher type registered for `ZX_OBJ_TYPE_VCPU`
// (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently returns `&self.lock`,
// the single mutex exclusively guarding signal/observer state, without acquiring locks or
// blocking.
unsafe impl DispatcherState for VcpuDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Vcpu;
    const IS_WAITABLE: bool = true;
    type LockClass = VcpuDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }
}

impl VcpuDispatcher {
    /// Returns default rights for a `VcpuDispatcher` handle.
    pub const fn default_rights() -> zx_rights_t {
        DEFAULT_RIGHTS
    }

    /// Creates a new `VcpuDispatcher` within `guest_dispatcher`, entering at `entry`.
    ///
    /// # Panics
    ///
    /// Panics if called from a non-detached thread, with interrupts or blocking disabled, or while
    /// holding a spinlock.
    pub fn create(
        guest_dispatcher: RefPtr<GuestDispatcher>,
        entry: zx_vaddr_t,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let current = current_get();
        // SAFETY: Holding a live `guest_dispatcher: RefPtr<GuestDispatcher>` guarantees
        // `LK_INIT_LEVEL_KERNEL` (`thread::init_early()`) has completed (via `Guest`'s
        // `# Safety-usable invariant`), so `!ints_disabled()` and `!current.is_null()` ensure
        // `current` points to the live, initialized calling `Thread`, which cannot exit while
        // executing this check.
        assert!(!current.is_null() && unsafe { &*current }.detached());
        // SAFETY: `guest_dispatcher` holds a `Guest` created via `Guest::create` and outlives
        // `vcpu` because `VcpuDispatcherState` (and `VcpuInitArgs` on allocation failure) declares
        // `vcpu` before `guest_dispatcher`, so `vcpu` is always dropped first. Neither
        // `GuestDispatcher` nor `VcpuDispatcherState` exposes `&mut Guest` or `&mut Vcpu`. Holding
        // a live `GuestDispatcher` guarantees `LK_INIT_LEVEL_KERNEL` (including
        // `thread::init_early()` / `thread_lists_init()`) has completed (via `Guest`'s
        // `# Safety-usable invariant`), and the runtime `assert!`s above guarantee a detached,
        // normal running kernel thread with `!ints_disabled()`, `!blocking_disallowed()`, and
        // `num_spinlocks_held() == 0` (ruling out spinlocks, scheduler `queue_lock_`, and active
        // `ChainLockTransaction`s, which disable interrupts).
        let vcpu = unsafe { Vcpu::create(guest_dispatcher.guest(), entry) }?;

        // Bundle `vcpu` before `guest_dispatcher` so Rust's declaration-order drop rule guarantees
        // `vcpu` is dropped before `guest_dispatcher` even if `alloc_with_state` fails on OOM
        // before running the initializer closure.
        struct VcpuInitArgs {
            vcpu: Pin<UniquePtr<Vcpu>>,
            guest_dispatcher: RefPtr<GuestDispatcher>,
        }
        let args = VcpuInitArgs { vcpu, guest_dispatcher };
        let disp = Self::alloc_with_state(0, |_, _| {
            let VcpuInitArgs { vcpu, guest_dispatcher } = args;
            VcpuDispatcherState::init(vcpu, guest_dispatcher)
        })?;

        Ok((KernelHandle::new(disp), Self::default_rights()))
    }

    /// Enters the guest, returning once the guest traps, faults, or is kicked.
    pub fn enter(&self, packet: &mut zx_port_packet_t) -> Result<(), Status> {
        self.state().canary.assert();
        self.state().vcpu.enter(packet)
    }

    /// Kicks the VCPU out of the guest.
    #[inline]
    pub fn kick(&self) {
        self.state().canary.assert();
        self.state().vcpu.kick()
    }

    /// Raises an interrupt on the VCPU.
    #[inline]
    pub fn interrupt(&self, vector: u32) -> Result<(), Status> {
        self.state().canary.assert();
        self.state().vcpu.interrupt(vector)
    }

    /// Reads the VCPU's register state.
    #[inline]
    pub fn read_state(&self) -> Result<zx_vcpu_state_t, Status> {
        self.state().canary.assert();
        self.state().vcpu.read_state()
    }

    /// Writes the VCPU's register state.
    #[inline]
    pub fn write_state(&self, vcpu_state: &zx_vcpu_state_t) -> Result<(), Status> {
        self.state().canary.assert();
        self.state().vcpu.write_state(vcpu_state)
    }

    /// Writes the VCPU's pending I/O state.
    #[inline]
    pub fn write_io_state(&self, io_state: &zx_vcpu_io_t) -> Result<(), Status> {
        self.state().canary.assert();
        self.state().vcpu.write_io_state(io_state)
    }

    /// Returns information about the VCPU.
    #[inline]
    pub fn get_info(&self) -> zx_info_vcpu_t {
        self.state().canary.assert();
        self.state().vcpu.get_info()
    }
}
