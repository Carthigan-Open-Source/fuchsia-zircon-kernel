// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Virtual CPUs of the x86 hypervisor.

use core::cell::UnsafeCell;
use core::mem::{ManuallyDrop, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{Recyclable, UniquePtr};
use kalloc::prelude::*;
use pin_init::{Init, PinInit, pin_data, pin_init, pinned_drop};
use zr::static_assert;
use zx_status::Status;
use zx_types::{zx_info_vcpu_t, zx_port_packet_t, zx_vaddr_t, zx_vcpu_io_t, zx_vcpu_state_t};

use super::common::local_apic::LocalApicState;
use super::common::pv::PvClockState;
use super::common::vcpu_common::{VcpuCommon, VcpuKind};
use super::common::xcr::ExtendedRegisterState;
use super::guest::{Guest, GuestBackend};
use super::svm::vcpu::SvmVcpu;
use super::vmx::vcpu::VmxVcpu;
use crate::kernel::thread::Thread;

/// Hardware backend-specific per-VCPU state stored inline inside [`Vcpu`].
///
/// The active variant is identified immutably by `VcpuCommon::kind`. `#[repr(C)]` places both
/// `ManuallyDrop<VmxVcpu>` and `ManuallyDrop<SvmVcpu>` at offset 0 with compatible alignment so
/// either variant can be initialized directly in place via `pin_init::cast_init`.
#[repr(C)]
union VcpuStorage {
    vmx: ManuallyDrop<VmxVcpu>,
    svm: ManuallyDrop<SvmVcpu>,
}

static_assert!(size_of::<SvmVcpu>() <= size_of::<VmxVcpu>());
static_assert!(size_of::<VcpuStorage>() == size_of::<VmxVcpu>());
static_assert!(align_of::<VcpuStorage>() == align_of::<VmxVcpu>());
static_assert!(offset_of!(VcpuStorage, vmx) == 0);
static_assert!(offset_of!(VcpuStorage, svm) == 0);

impl VcpuStorage {
    /// Allocates VMX backend resources and returns an in-place initializer for the `vmx` variant.
    ///
    /// # Safety
    ///
    /// The current CPU must support VMX (`X86_FEATURE_VMX`, e.g. a live `VmxGuestState` exists).
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(init)`, running `init` initializes the `VcpuStorage::vmx` variant
    /// with an allocated, revision-stamped `vmcs_page`.
    unsafe fn init_vmx() -> Result<impl Init<Self>, Status> {
        // SAFETY: Caller guarantees the current CPU supports `X86_FEATURE_VMX`.
        let vmx_init = unsafe { VmxVcpu::init() }?;
        // SAFETY: `VcpuStorage` is `#[repr(C)]` with `vmx: ManuallyDrop<VmxVcpu>` at offset 0
        // (`ManuallyDrop` is `#[repr(transparent)]`, `size_of::<VmxVcpu>() <= size_of::<Self>()`,
        // and `align_of::<Self>() == align_of::<VmxVcpu>()`). Writing a valid `VmxVcpu` through
        // `*mut Self` cast to `*mut VmxVcpu` yields a valid `VcpuStorage` with active variant
        // `vmx` (any trailing union padding bytes may remain uninitialized).
        Ok(unsafe { pin_init::cast_init::<VmxVcpu, Self, _>(vmx_init) })
    }

    /// Allocates SVM backend resources and returns an in-place initializer for the `svm` variant.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(init)`, running `init` initializes the `VcpuStorage::svm` variant
    /// with an allocated, zero-initialized 4-KiB `vmcb_page`.
    fn init_svm() -> Result<impl Init<Self>, Status> {
        let svm_init = SvmVcpu::init()?;
        // SAFETY: `VcpuStorage` is `#[repr(C)]` with `svm: ManuallyDrop<SvmVcpu>` at offset 0
        // (`ManuallyDrop` is `#[repr(transparent)]`, `size_of::<SvmVcpu>() <= size_of::<Self>()`,
        // and `align_of::<Self>() >= align_of::<SvmVcpu>()`). Writing a valid `SvmVcpu` through
        // `*mut Self` cast to `*mut SvmVcpu` yields a valid `VcpuStorage` with active variant
        // `svm` (any trailing union padding bytes may remain uninitialized).
        Ok(unsafe { pin_init::cast_init::<SvmVcpu, Self, _>(svm_init) })
    }
}

/// Represents a virtual CPU within a guest.
///
/// `#[repr(C)]` places the compact 24-byte `common` header (keeping `common.kind`,
/// `common.last_cpu`, and `common.thread` together in cache line 0) and inline `storage`
/// (`VmxVcpu` or `SvmVcpu`) ahead of `local_apic_state` (outside cache line 0 so
/// `local_apic_state` is isolated from `common.kicked`), `pv_clock_state`, and the
/// 64-byte-aligned 1024-byte `extended_register_state` at the tail. Structurally `!Unpin` via
/// `#[pin] local_apic_state` (`Timer` + `VcpuInterruptTracker`), as thread migrate/context-switch
/// callbacks and timers hold raw pointers to `Vcpu`.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct Vcpu {
    common: VcpuCommon,
    // Safety invariant: The active variant matches `self.common.kind()` (immutable from
    // `Vcpu::init` until `PinnedDrop::drop`).
    storage: VcpuStorage,
    // Safety invariant: Structurally pinned; `timer` is canceled in `Vcpu::teardown_shared`
    // before this `Vcpu` is dropped, and `local_apic_state` is never mutably aliased while
    // `timer` is armed or firing.
    #[pin]
    local_apic_state: LocalApicState,
    // Safety invariant: Only accessed by `common.thread` in a non-reentrant normal thread context
    // (enforced by `VcpuCommon::enter_our_thread` / `VcpuInUseGuard`) or during
    // initialization/drop.
    pv_clock_state: UnsafeCell<PvClockState>,
    /// The guest may enable any state, so the XSAVE area is the maximum size.
    extended_register_state: UnsafeCell<ExtendedRegisterState>,
}

// When lockdep is enabled, `LocalApicState`'s `TrackedSpinlock` pushes `extended_register_state`
// from offset 512 to the next 64-byte boundary (576).
const EXPECTED_VCPU_SIZE: usize = if cfg!(with_lock_dep) { 1600 } else { 1536 };

static_assert!(size_of::<Vcpu>() == EXPECTED_VCPU_SIZE);
static_assert!(align_of::<Vcpu>() == 64);
static_assert!(offset_of!(Vcpu, common) == 0);
// Keep `common.kind`, `common.last_cpu`, and `common.thread` together in cache line 0, and isolate
// `local_apic_state` outside cache line 0 (away from `common.kicked`).
static_assert!(offset_of!(Vcpu, common) + VcpuCommon::KIND_OFFSET < 64);
static_assert!(offset_of!(Vcpu, common) + VcpuCommon::LAST_CPU_OFFSET < 64);
static_assert!(offset_of!(Vcpu, common) + VcpuCommon::THREAD_OFFSET < 64);
static_assert!(offset_of!(Vcpu, local_apic_state) >= 64);
static_assert!(offset_of!(Vcpu, storage) + SvmVcpu::HOT_FIELDS_OFFSET >= 64);

// SAFETY: `common`, `storage`, `local_apic_state`, and `ExtendedRegisterState` are `Send`
// (asserted below), and `local_apic_state` is structurally `!Unpin` (via `Timer` and
// `VcpuInterruptTracker`), so `Send` only transfers pinned ownership. `pv_clock_state` is only
// accessed by `common.thread` in a non-reentrant normal thread context (enforced by
// `VcpuCommon::enter_our_thread` / `VcpuInUseGuard`) or during initialization/drop. Cross-thread
// `Drop` of `!Send` `PvClockState` (`Option<NonNull<pv_clock_system_time>>` + `GuestPtr`) is
// sound because `GuestPtr::drop` (`GuestPtr::reset`) destroys its kernel `VmMapping` and unpins
// its `PinnedVmObject` pages via thread-safe VM operations once no VCPU accesses the mapping.
unsafe impl Send for Vcpu {}

// SAFETY: `common`, `storage`, and `local_apic_state` are `Sync` (asserted below).
// `pv_clock_state` and `extended_register_state` (initialized during `finish_create` before `Vcpu`
// is shared) are only accessed exclusively by `common.thread` in a non-reentrant normal thread
// context (enforced by `common.enter_our_thread` verifying thread identity via
// `thread_is_our_thread` and acquiring the `in_use` CAS via `VcpuInUseGuard`), together with
// `enter_our_thread`'s interrupts-enabled assertion preventing reentrancy while a live
// `AutoVmcs` / `AutoVmcb` disables interrupts around `load_extended_registers` /
// `save_extended_registers`, and `thread`'s migrate and context-switch callbacks never access
// `pv_clock_state` or `extended_register_state`.
unsafe impl Sync for Vcpu {}

/// Sendable raw pointer to a pinned [`Vcpu`] captured by `Thread` migrate and context-switch
/// callbacks (shared across both VMX and SVM backends).
#[derive(Clone, Copy)]
pub(super) struct VcpuCallbackPtr(pub(super) *const Vcpu);

impl VcpuCallbackPtr {
    #[inline]
    pub(super) fn as_ptr(self) -> *const Vcpu {
        self.0
    }
}

// SAFETY: `Vcpu` is `Sync`, and `VcpuCallbackPtr` is only projected via `Vcpu::common_ptr` /
// `Vcpu::vmx_ptr` to disjoint subfields while the owning `Vcpu` remains pinned and alive (before
// `Vcpu::recycle` -> `teardown_shared` clears the callbacks on `thread`, or
// `MigrateStage::Exiting` clears `context_switch_fn` when `thread` exits).
unsafe impl Send for VcpuCallbackPtr {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VcpuCommon>();
    assert_send_sync::<VmxVcpu>();
    assert_send_sync::<SvmVcpu>();
    assert_send_sync::<VcpuStorage>();
    assert_send_sync::<LocalApicState>();
    assert_send_sync::<ExtendedRegisterState>();
    assert_send_sync::<Vcpu>();
};

// SAFETY: `Vcpu` is allocated via `kalloc::Box` in `Vcpu::create` and destroyed below by
// unregistering concurrent callbacks and canceling `local_apic_state.timer` through `&Self`
// before reconstructing and dropping the `kalloc::Box`.
unsafe impl Recyclable for Vcpu {
    /// # Safety
    ///
    /// The caller must ensure that `ptr` is the unique owning pointer to a live, pinned `Vcpu`
    /// allocated via `kalloc::Box` in `Vcpu::create` (whose `guest` is still alive), that no
    /// external references to `*ptr` exist (only `thread`'s callbacks and
    /// `local_apic_state.timer` may hold shared references until `teardown_shared` completes),
    /// and that `ptr` is not used after this call.
    ///
    /// # Panics
    ///
    /// Panics (via `VcpuCommon::unregister_thread_callbacks`) if called when interrupts are
    /// disabled, blocking is disallowed, or any spinlock is held (`!ints_disabled() &&
    /// !blocking_disallowed() && num_spinlocks_held() == 0`).
    unsafe fn recycle(ptr: NonNull<Self>) {
        // Unregister `thread`'s callbacks and cancel `local_apic_state.timer` through a shared
        // reference before `kalloc::Box::from_non_null` / `PinnedDrop::drop` forms an exclusive
        // `&mut Self` covering `Freeze` fields (which would race with `migrate_fn`,
        // `context_switch_fn`, or `deadline_callback` under Stacked/Tree Borrows and violate
        // `vmexit_handler`'s `# Safety` contract on `local_apic_state`).
        // SAFETY: `ptr` points to a valid `Vcpu` created by `Vcpu::create` (after
        // `thread_lists_init`, with `thread` not erased while non-null), and only `thread`'s
        // callbacks and `local_apic_state.timer` may hold shared references until
        // `teardown_shared` completes.
        unsafe { ptr.as_ref().teardown_shared() };
        // SAFETY: `ptr` was allocated via `kalloc::Box` in `Vcpu::create`, and all concurrent
        // callbacks and timers have been unregistered and canceled above, so `ptr` is uniquely
        // owned.
        let _ = unsafe { kalloc::Box::from_non_null(ptr) };
    }
}

impl Vcpu {
    /// Returns the backend-agnostic header of this VCPU.
    #[inline]
    pub(super) fn common(&self) -> &VcpuCommon {
        &self.common
    }

    /// Returns the Intel VMX state of this VCPU.
    ///
    /// # Panics
    ///
    /// Panics if this VCPU was not created with the Intel VMX backend.
    #[inline]
    pub(super) fn vmx(&self) -> &VmxVcpu {
        assert_eq!(self.common.kind(), VcpuKind::Vmx);
        // SAFETY: `self.common.kind() == VcpuKind::Vmx` was verified above, and `Vcpu::create`
        // pairs `VcpuKind::Vmx` immutably with `VcpuStorage::init_vmx` until `PinnedDrop::drop`.
        unsafe { &self.storage.vmx }
    }

    /// Returns the AMD SVM state of this VCPU.
    ///
    /// # Panics
    ///
    /// Panics if this VCPU was not created with the AMD SVM backend.
    #[inline]
    pub(super) fn svm(&self) -> &SvmVcpu {
        assert_eq!(self.common.kind(), VcpuKind::Svm);
        // SAFETY: `self.common.kind() == VcpuKind::Svm` was verified above, and `Vcpu::create`
        // pairs `VcpuKind::Svm` immutably with `VcpuStorage::init_svm` until `PinnedDrop::drop`.
        unsafe { &self.storage.svm }
    }

    /// Returns the virtual local APIC state of this VCPU.
    #[inline]
    pub(super) fn local_apic_state(&self) -> &LocalApicState {
        &self.local_apic_state
    }

    /// Returns a raw mutable pointer to the PV clock state of this VCPU.
    #[inline]
    pub(super) fn pv_clock_state(&self) -> *mut PvClockState {
        self.pv_clock_state.get()
    }

    /// Returns the `UnsafeCell` wrapping this VCPU's extended register save area.
    #[inline]
    pub(super) fn extended_register_state(&self) -> &UnsafeCell<ExtendedRegisterState> {
        &self.extended_register_state
    }

    /// Projects a raw pointer to `common` from `vcpu` without forming `&Vcpu`.
    ///
    /// # Safety
    ///
    /// `vcpu` must be non-null, properly aligned for `Vcpu`, and point to the start of a live
    /// allocated `Vcpu` object.
    #[inline]
    pub(super) unsafe fn common_ptr(vcpu: *const Self) -> *const VcpuCommon {
        // SAFETY: Caller guarantees `vcpu` is non-null, properly aligned for `Vcpu`, and points
        // to the start of a live allocated `Vcpu` object, so projecting to `common` stays in
        // bounds without dereferencing `*vcpu` or forming `&Vcpu`.
        unsafe { &raw const (*vcpu).common }
    }

    /// Projects a raw pointer to the VMX variant of `storage` from `vcpu` without forming `&Vcpu`.
    ///
    /// # Safety
    ///
    /// `vcpu` must be non-null, properly aligned for `Vcpu`, and point to the start of a live
    /// allocated VMX `Vcpu` object (`kind == VcpuKind::Vmx`).
    #[inline]
    pub(super) unsafe fn vmx_ptr(vcpu: *const Self) -> *const VmxVcpu {
        // SAFETY: Caller guarantees `vcpu` is non-null, properly aligned for `Vcpu`, and points
        // to the start of a live allocated VMX `Vcpu` object (`ManuallyDrop<VmxVcpu>` is
        // `#[repr(transparent)]` at offset 0 of `#[repr(C)]` `VcpuStorage`), so projecting to
        // `storage.vmx` stays in bounds without dereferencing `*vcpu` or forming `&Vcpu`.
        unsafe { (&raw const (*vcpu).storage.vmx).cast::<VmxVcpu>() }
    }

    /// Unregisters `thread`'s migrate and context-switch callbacks (clearing `thread.vcpu`) and
    /// cancels `self.local_apic_state.timer` through `&self`.
    ///
    /// # Safety
    ///
    /// - `thread_lists_init` must have completed.
    /// - If `self.common.thread` is non-null, it must not have been erased from the global thread
    ///   lists.
    /// - Must be called during teardown of `self` while only `thread`'s callbacks and
    ///   `self.local_apic_state.timer` may hold shared references until this call completes (no
    ///   other external references remain).
    ///
    /// # Panics
    ///
    /// Panics (via `VcpuCommon::unregister_thread_callbacks`) if called when interrupts are
    /// disabled, blocking is disallowed, or any spinlock is held (`!ints_disabled() &&
    /// !blocking_disallowed() && num_spinlocks_held() == 0`).
    unsafe fn teardown_shared(&self) {
        // SAFETY: Caller guarantees `thread_lists_init` has completed, `self.common.thread` has
        // not been erased from the global thread lists if non-null, and this runs during teardown
        // of `self` with no external references remaining beyond `thread`'s callbacks and `timer`.
        unsafe { self.common.unregister_thread_callbacks() };
        self.local_apic_state.timer.cancel();
    }

    /// Returns an in-place pinned initializer for a [`Vcpu`] belonging to `guest` with 1-based
    /// `vcpu_id`, backend `kind` / `storage_init`, running on `thread`.
    ///
    /// Note that `extended_register_state` is only zero-initialized here (not yet a valid XSAVE
    /// image; an all-zeroes buffer faults `#GP(0)` on `xrstors`); the backend's `finish_create`
    /// (`vmcs_init` / `vmcb_init` -> `init_extended_register_state`) must populate it before
    /// `load_extended_registers` is called.
    ///
    /// # Safety
    ///
    /// The caller must uphold the safety preconditions of [`VcpuCommon::init`] and ensure
    /// `storage_init` initializes the `VcpuStorage` variant matching `kind`:
    ///
    /// - `guest` must outlive the initialized `Vcpu`, and no `&mut Guest` reference may be created
    ///   while this `Vcpu` exists.
    /// - `thread` must be the live current thread (`current_get()`), and the caller must ensure
    ///   `common.thread` is nulled under `Thread::get_list_lock()` before `thread` exits (by
    ///   registering a `MigrateFn` on `thread` calling `VcpuCommon::clear_thread_on_exit` during
    ///   `MigrateStage::Exiting` and never clearing or replacing it while `common.thread` is
    ///   non-null except via `Vcpu::teardown_shared`, or by calling `Vcpu::teardown_shared` before
    ///   `thread` exits).
    /// - Before dropping the initialized `Vcpu`, any callbacks registered on `thread` and
    ///   `local_apic_state.timer` must be cleared via [`Self::teardown_shared`] (e.g. from
    ///   `Vcpu::recycle`).
    /// - `vcpu_id` must be in `1..=(MAX_GUEST_VCPUS as u16)`.
    unsafe fn init(
        guest: &Guest,
        vcpu_id: u16,
        kind: VcpuKind,
        storage_init: impl Init<VcpuStorage>,
        thread: NonNull<Thread>,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            // SAFETY: Caller guarantees `guest` outlives the initialized `Vcpu` with no `&mut
            // Guest` aliases, `thread` is the live current thread whose `common.thread` will be
            // nulled under `Thread::get_list_lock()` before exit, callbacks will be cleared via
            // `teardown_shared` before drop, and `vcpu_id` is in `1..=(MAX_GUEST_VCPUS as u16)`.
            common <- unsafe { VcpuCommon::init(guest, vcpu_id, kind, thread) },
            storage <- storage_init,
            local_apic_state <- LocalApicState::init(),
            pv_clock_state: UnsafeCell::new(PvClockState::new()),
            extended_register_state <- pin_init::init_zeroed(),
        })
    }

    /// Creates a new `Vcpu` within `guest`, which begins execution at `entry`, and runs on the
    /// calling thread.
    ///
    /// # Safety
    ///
    /// - `guest` must outlive the returned `Vcpu`, and no exclusive `&mut Guest` reference (e.g.
    ///   via `Pin::as_mut()` / `DerefMut`) may be created while the returned `Vcpu` exists.
    /// - No exclusive `&mut Vcpu` reference (e.g. via `Pin::as_mut()` / `DerefMut`) may be created
    ///   to the returned `Vcpu` until it is dropped via `Vcpu::recycle`.
    /// - Must be called in a normal thread context (`!ints_disabled()`, `!blocking_disallowed()`,
    ///   and no spinlocks, scheduler `queue_lock_`, or active `ChainLockTransaction` held on the
    ///   calling thread) after `LK_INIT_LEVEL_KERNEL` (`thread_lists_init`,
    ///   `extended_register_init` on every online CPU, and `%gs.base` setup) has completed.
    ///
    /// # Panics
    ///
    /// Dropping the returned `Pin<UniquePtr<Self>>` (via `Vcpu::recycle` ->
    /// `VcpuCommon::unregister_thread_callbacks`) panics if called when interrupts are disabled,
    /// blocking is disallowed, or any spinlock is held (`!ints_disabled() &&
    /// !blocking_disallowed() && num_spinlocks_held() == 0`).
    pub unsafe fn create(guest: &Guest, entry: zx_vaddr_t) -> Result<Pin<UniquePtr<Self>>, Status> {
        let thread = VcpuCommon::validate_create_args(guest, entry)?;
        let vpid = guest.try_alloc_vpid()?;
        let mut free_vpid = zr::defer(|| {
            let result = guest.free_vpid(vpid);
            debug_assert!(result.is_ok());
        });

        let vcpu = match guest.backend() {
            GuestBackend::Vmx(_) => {
                // SAFETY: By `Guest`'s `# Safety-usable invariant`, `GuestBackend::Vmx` guarantees
                // every CPU supports `X86_FEATURE_VMX`.
                let storage_init = unsafe { VcpuStorage::init_vmx() }?;
                // SAFETY: Caller guarantees `guest` outlives the returned `Vcpu` with no `&mut`
                // references to `guest` or the returned `Vcpu`; `thread` is the live current
                // thread from `validate_create_args` (so it cannot exit before `finish_create`
                // registers `migrate_fn` calling `clear_thread_on_exit` during
                // `MigrateStage::Exiting`, or fails and triggers `Vcpu::recycle` ->
                // `teardown_shared`); `vpid` was allocated from `[1, MAX_GUEST_VCPUS]`;
                // `storage_init` initializes `VcpuStorage::vmx` matching `VcpuKind::Vmx`; and any
                // initialized `Vcpu` is converted unconditionally to `UniquePtr` below so
                // `Vcpu::recycle` always runs `teardown_shared` before drop.
                let vcpu_init =
                    unsafe { Self::init(guest, vpid, VcpuKind::Vmx, storage_init, thread) };
                kalloc::Box::try_pin_init(vcpu_init).map_err(|_| Status::NO_MEMORY)?
            }
            GuestBackend::Svm(_) => {
                let storage_init = VcpuStorage::init_svm()?;
                // SAFETY: As for the VMX branch above, with `storage_init` initializing
                // `VcpuStorage::svm` matching `VcpuKind::Svm`.
                let vcpu_init =
                    unsafe { Self::init(guest, vpid, VcpuKind::Svm, storage_init, thread) };
                kalloc::Box::try_pin_init(vcpu_init).map_err(|_| Status::NO_MEMORY)?
            }
        };
        // Ownership of `vpid` now belongs to `vcpu` (`PinnedDrop::drop` frees it).
        free_vpid.cancel();

        // SAFETY: Only the pointer to the VCPU moves, not the VCPU, and the `UniquePtr` is pinned
        // again below. `Recyclable for Vcpu` frees the VCPU as a `kalloc::Box` after running
        // `teardown_shared`.
        let vcpu = unsafe {
            UniquePtr::from_raw(
                kalloc::Box::into_raw_with_allocator(Pin::into_inner_unchecked(vcpu)).0,
            )
        };
        // Capture root allocation provenance before pinning/borrowing so long-lived thread
        // callbacks and VMX `HOST_RSP` do not round-trip through `UniquePtr::deref`.
        let vcpu_ptr = UniquePtr::as_ptr(&vcpu);
        // SAFETY: `UniquePtr` never moves its pointee, and the VCPU was pinned above.
        let vcpu = unsafe { Pin::new_unchecked(vcpu) };

        // SAFETY: `thread` is the live current thread, and this temporary `&Thread` is dropped
        // before `finish_create`. `vcpu` is already a `UniquePtr`, so any error from
        // `finish_create` drops `vcpu` via `Vcpu::recycle` -> `teardown_shared`, which clears
        // `vcpu` on `thread`.
        unsafe { thread.as_ref() }.set_vcpu(true);

        match guest.backend() {
            GuestBackend::Vmx(vmx_guest) => {
                // SAFETY: `vcpu` is pinned at its final address with no `&mut` references to
                // `vcpu` or `guest` until `Vcpu::recycle` runs `teardown_shared` (and
                // `PinnedDrop::drop` runs `VmxVcpu::clear_vmcs` while `guest` remains alive);
                // `vcpu_ptr` is `vcpu`'s root `UniquePtr` pointer (non-null, aligned for `Vcpu`,
                // pointing to the start of `*vcpu`); `VmxVcpu::init` allocated and stamped
                // `vmcs_page`; by `Guest`'s `# Safety-usable invariant`, `vmx_guest` keeps VMXON
                // active on all online CPUs with `VmxInfo::vmx_controls` verified;
                // `extended_register_state` is zeroed with exclusive access during creation;
                // `thread` is the live current thread matching `common.thread`; and caller
                // guarantees normal thread context after `LK_INIT_LEVEL_KERNEL` (CPL 0,
                // `%gs.base`, `extended_register_init` on every online CPU, `thread_lists_init`,
                // no spinlocks, `queue_lock_`, or active `ChainLockTransaction` held).
                unsafe {
                    VmxVcpu::finish_create(
                        vcpu.as_ref().get_ref(),
                        vcpu_ptr,
                        vmx_guest,
                        entry,
                        thread,
                    )
                }?;
            }
            GuestBackend::Svm(svm_guest) => {
                // SAFETY: `vcpu` is pinned at its final address, not yet published to any other
                // thread, and `finish_create` is called once here with exclusive write access to
                // `vcpu.svm()` (`vmcb_page` and `svm_state`) and zeroed `extended_register_state`;
                // no `&mut` references to `vcpu` or `guest` exist until `Vcpu::recycle` runs
                // `teardown_shared`; `vcpu_ptr` is `vcpu`'s root `UniquePtr` pointer (non-null,
                // aligned for `Vcpu`, pointing to the start of `*vcpu`); `SvmVcpu::init`
                // allocated `vmcb_page`; by `Guest`'s `# Safety-usable invariant`, `svm_guest`
                // keeps SVM enabled on all online CPUs with allocated IOPM and MSRPM pages;
                // `thread` is the live current thread matching `common.thread`; and caller
                // guarantees normal thread context after `LK_INIT_LEVEL_KERNEL` (CPL 0,
                // `%gs.base`, `extended_register_init` on every online CPU, `thread_lists_init`,
                // no spinlocks, `queue_lock_`, or active `ChainLockTransaction` held).
                unsafe {
                    SvmVcpu::finish_create(
                        vcpu.as_ref().get_ref(),
                        vcpu_ptr,
                        svm_guest,
                        entry,
                        thread,
                    )
                }?;
            }
        }
        Ok(vcpu)
    }

    /// Enters the guest, returning once the guest traps, faults, or is kicked.
    #[inline]
    pub fn enter(&self, packet: &mut zx_port_packet_t) -> Result<(), Status> {
        match self.common.kind() {
            VcpuKind::Vmx => {
                // SAFETY: `Vcpu` is only constructed by `Vcpu::create`, which runs
                // `VmxVcpu::finish_create` to completion (initializing the VMCS, XSAVE image, and
                // thread callbacks) before returning `self`; kernel execution runs at CPL 0 with
                // `CR0.EM == 0`, `CR0.TS == 0`, host `XCR0`, `extended_register_init` completed on
                // every online CPU, `%gs.base`, and local APIC initialized (and `VmxVcpu::enter`
                // enforces `!ints_disabled()`, `!blocking_disallowed()`, and
                // `num_spinlocks_held() == 0` via `common.enter_our_thread()`).
                unsafe { VmxVcpu::enter(self, packet) }
            }
            VcpuKind::Svm => {
                // SAFETY: `Vcpu` is only constructed by `Vcpu::create`, which runs
                // `SvmVcpu::finish_create` to completion (initializing the VMCB, XSAVE image, and
                // migrate callback) before returning `self`; by `Guest`'s `# Safety-usable
                // invariant`, SVM and per-CPU HSAVE/host VMCB pages remain active on all online
                // CPUs while `self` is alive; and normal kernel thread execution runs at CPL 0
                // with `GIF == 1`, `current_thread` in `THREAD_RUNNING` state with rescheduling
                // permitted, `CR0.EM == 0`, `CR0.TS == 0`, host `XCR0`, `DR7.GD == 0`
                // (`validate_debug_state` masks out `DR7.GD`, and `debug_context_switch` keeps
                // hardware `DR7` disabled whenever `!track_debug_state` and restores validated
                // `debug_state` when `track_debug_state`), `extended_register_init` completed on
                // every online CPU, `%gs.base`, host IDT, and local APIC initialized (and
                // `SvmVcpu::enter` enforces `!ints_disabled()`, `!blocking_disallowed()`, and
                // `num_spinlocks_held() == 0` via `common.enter_our_thread()`).
                unsafe { SvmVcpu::enter(self, packet) }
            }
        }
    }

    /// Kicks the VCPU out of the guest, causing a pending or future `enter` to return.
    #[inline]
    pub fn kick(&self) {
        self.common.kick(&self.local_apic_state);
    }

    /// Raises an interrupt on the VCPU.
    #[inline]
    pub fn interrupt(&self, vector: u32) -> Result<(), Status> {
        self.common.interrupt(&self.local_apic_state, vector)
    }

    /// Reads the VCPU's register state.
    #[inline]
    pub fn read_state(&self) -> Result<zx_vcpu_state_t, Status> {
        match self.common.kind() {
            VcpuKind::Vmx => {
                // SAFETY: `Vcpu::create` ran `VmxVcpu::finish_create` to completion before
                // returning `self`, and `VmxVcpu::read_state` enforces `!ints_disabled()`,
                // `!blocking_disallowed()`, and `num_spinlocks_held() == 0` via
                // `common.enter_our_thread()`.
                unsafe { VmxVcpu::read_state(self) }
            }
            VcpuKind::Svm => SvmVcpu::read_state(self),
        }
    }

    /// Writes the VCPU's register state.
    #[inline]
    pub fn write_state(&self, vcpu_state: &zx_vcpu_state_t) -> Result<(), Status> {
        match self.common.kind() {
            VcpuKind::Vmx => {
                // SAFETY: `Vcpu::create` ran `VmxVcpu::finish_create` to completion before
                // returning `self`, and `VmxVcpu::write_state` enforces `!ints_disabled()`,
                // `!blocking_disallowed()`, and `num_spinlocks_held() == 0` via
                // `common.enter_our_thread()`.
                unsafe { VmxVcpu::write_state(self, vcpu_state) }
            }
            VcpuKind::Svm => SvmVcpu::write_state(self, vcpu_state),
        }
    }

    /// Writes the VCPU's pending I/O state.
    #[inline]
    pub fn write_io_state(&self, io_state: &zx_vcpu_io_t) -> Result<(), Status> {
        match self.common.kind() {
            VcpuKind::Vmx => VmxVcpu::write_io_state(self, io_state),
            VcpuKind::Svm => SvmVcpu::write_io_state(self, io_state),
        }
    }

    /// Returns information about the VCPU.
    #[inline]
    pub fn get_info(&self) -> zx_info_vcpu_t {
        self.common.get_info()
    }
}

#[pinned_drop]
impl PinnedDrop for Vcpu {
    fn drop(self: Pin<&mut Self>) {
        // `Vcpu::create` converts every initialized `kalloc::Box<Vcpu>` unconditionally to
        // `UniquePtr<Vcpu>` with no fallible step in between, so `PinnedDrop::drop` is always
        // reached through `Vcpu::recycle` after `teardown_shared` has unregistered callbacks and
        // canceled `local_apic_state.timer`.
        let this = self.project();
        let kind = this.common.kind();
        let last_cpu = this.common.take_last_cpu();
        match kind {
            VcpuKind::Vmx => {
                // Clear the VMCS before freeing the VPID so another VCPU cannot reuse the VPID
                // while this VMCS is still loaded on its last CPU.
                // SAFETY: `kind == VcpuKind::Vmx`, so `this.storage.vmx` is the active variant;
                // `Vcpu::recycle` ran `teardown_shared` before dropping `Vcpu` (unregistering
                // callbacks so `last_cpu` is quiescent and no live `AutoVmcs` holds `vmcs_page`);
                // `VmxVcpu::init` allocated and stamped `vmcs_page`; `Vcpu::create`'s `# Safety`
                // guarantees `guest` (keeping VMXON / `VmxGuestState` active by `Guest`'s
                // `# Safety-usable invariant`) outlives `self`; and `this.storage.vmx` is never
                // accessed again after `ManuallyDrop::drop`.
                unsafe {
                    this.storage.vmx.clear_vmcs(last_cpu);
                    ManuallyDrop::drop(&mut this.storage.vmx);
                }
            }
            VcpuKind::Svm => {
                // An SVM VMCB is plain wired RAM with no per-CPU hardware residency, so no
                // cross-CPU IPI is required before dropping `SvmVcpu` and freeing the VCPU ID.
                let _ = last_cpu;
                // SAFETY: `kind == VcpuKind::Svm`, so `this.storage.svm` is the active variant,
                // and `this.storage.svm` is never accessed again after this drop.
                unsafe { ManuallyDrop::drop(&mut this.storage.svm) };
            }
        }
        let result = this.common.guest().free_vpid(this.common.vcpu_id());
        debug_assert!(result.is_ok());
    }
}
