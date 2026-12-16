// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic per-VCPU state and thread-ownership lifecycle shared across x86 hypervisor
//! backends (`VmxVcpu` and `SvmVcpu`).

use boot_options::BootOptions;
use core::marker::PhantomData;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use pin_init::{Init, init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{ZX_INFO_VCPU_FLAG_KICKED, zx_info_vcpu_t, zx_vaddr_t};

use super::super::guest::{Guest, MAX_GUEST_VCPUS};
use super::local_apic::LocalApicState;
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::x86::feature::{x86_cpu_has_ibpb, x86_cpu_ibpb};
use crate::arch_rs::x86::x86::x86_ras_fill;
use crate::arch_rs::{blocking_disallowed, ints_disabled};
use crate::kconcurrent::{
    ChainLockProof, NO_IRQ_SAVE_OPTION, clt_tag, single_chain_lock_guard_owned,
};
use crate::kernel::mp::{self, INVALID_CPU, MpIpiTarget, cpu_num_to_mask};
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::thread::{Thread, current_get};

/// The 1-based VCPU ID of the bootstrap processor (BSP).
const BASE_PROCESSOR_VCPU_ID: u16 = 1;

static_assert!(MAX_GUEST_VCPUS <= u8::MAX as usize);

/// Hardware virtualization backend active for a [`Vcpu`](super::super::vcpu::Vcpu).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum VcpuKind {
    Vmx,
    Svm,
}

/// Guard claiming non-reentrant access to a VCPU's thread-owned state while running on its thread.
///
/// Holds `PhantomData<*mut ()>` so it is `!Send + !Sync` and remains bound to the thread that
/// acquired it.
pub(in super::super) struct VcpuInUseGuard<'a>(&'a VcpuCommon, PhantomData<*mut ()>);

impl Drop for VcpuInUseGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.in_use.store(false, Ordering::Release);
    }
}

/// Compact, backend-agnostic per-VCPU header stored at offset 0 of
/// [`Vcpu`](super::super::vcpu::Vcpu).
///
/// Packing 1-byte `vcpu_id` (`1..=MAX_GUEST_VCPUS`, i.e. `1..=64`), 1-byte `kind`, `kicked`,
/// `in_use`, and 4-byte `last_cpu` keeps this header at 24 bytes (keeping `kind`, `last_cpu`, and
/// `thread` together in cache line 0) while isolating `Vcpu::local_apic_state` outside cache
/// line 0.
#[repr(C)]
pub(in super::super) struct VcpuCommon {
    // Safety invariant: Points to an initialized `Guest` that outlives this `VcpuCommon` and is
    // never accessed via `&mut` while this `VcpuCommon` exists; only `&Guest` is derived from it.
    guest: NonNull<Guest>,
    // Safety invariant: Immutable 1-based VCPU ID in
    // `BASE_PROCESSOR_VCPU_ID..=(MAX_GUEST_VCPUS as u16)`.
    vcpu_id: u8,
    // Safety invariant: Immutable backend tag matching the active `Vcpu::storage` variant.
    kind: VcpuKind,
    kicked: AtomicBool,
    in_use: AtomicBool,
    /// `last_cpu` contains the CPU dedicated to holding the guest's hardware VCPU state (e.g.
    /// VMCS on VMX), or `INVALID_CPU` if there is no such CPU. If this VCPU is actively running,
    /// then `last_cpu` will point to that CPU.
    ///
    /// Backend state (such as a VMCS) must not be loaded prior to `last_cpu` being set, nor must
    /// `last_cpu` be modified prior to the backend state being cleared.
    ///
    /// Guarded by the lock of `thread`. It is an atomic only so that it can be accessed through a
    /// shared reference; relaxed accesses suffice, as the lock orders them.
    last_cpu: AtomicU32,
    /// `thread` will be set to null when the thread exits during the Exiting
    /// stage of our migration function callback (or in `unregister_thread_callbacks`).
    ///
    /// Guarded by `Thread::get_list_lock()`. See `thread_is_our_thread` for why it is an atomic.
    // Safety invariant: Either null or points to the live `Thread` that created this VCPU; nulled
    // under `Thread::get_list_lock()` during `MigrateStage::Exiting` or
    // `unregister_thread_callbacks`, so any non-null load observed under that lock points to a
    // live, non-erased `Thread`.
    thread: AtomicPtr<Thread>,
}

static_assert!(size_of::<VcpuCommon>() == 24);
static_assert!(align_of::<VcpuCommon>() == 8);
static_assert!(offset_of!(VcpuCommon, kind) == 9);
static_assert!(offset_of!(VcpuCommon, last_cpu) == 12);
static_assert!(offset_of!(VcpuCommon, thread) == 16);

// SAFETY: `guest` outlives the VCPU (see `VcpuCommon::init` / `Vcpu::create`), and only shared
// references to `Guest` are created from it (whose fields are `Sync` except MI `TrapMap`, which
// synchronizes its internal `WavlTree`s with `KSpinlock`; `Guest: Sync` awaits the standalone
// `trap_map.rs` `Send`/`Sync` follow-up). `vcpu_id` and `kind` are immutable after initialization,
// `kicked`/`in_use`/`last_cpu`/`thread` are atomics (`last_cpu` is synchronized via `thread`'s
// lock and `thread` via `Thread::get_list_lock()`), and `VcpuCommon` has no `Drop` impl.
unsafe impl Send for VcpuCommon {}
// SAFETY: See `Send` above.
unsafe impl Sync for VcpuCommon {}

impl VcpuCommon {
    /// Byte offset of `kind` within `VcpuCommon` (used to verify cache-line-0 placement in
    /// `Vcpu`).
    pub(in super::super) const KIND_OFFSET: usize = offset_of!(Self, kind);

    /// Byte offset of `last_cpu` within `VcpuCommon` (used to verify cache-line-0 placement in
    /// `Vcpu`).
    pub(in super::super) const LAST_CPU_OFFSET: usize = offset_of!(Self, last_cpu);

    /// Byte offset of `thread` within `VcpuCommon` (used to verify cache-line-0 placement in
    /// `Vcpu`).
    pub(in super::super) const THREAD_OFFSET: usize = offset_of!(Self, thread);

    /// Validates common preconditions for `Vcpu::create` and returns the live current thread
    /// pointer.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(thread)`:
    ///
    /// - `thread` is the non-null, live current thread (`current_get()`), which cannot exit while
    ///   executing the caller's `Vcpu::create` call.
    /// - `thread.vcpu()` was `false` (no other VCPU is currently bound to `thread`).
    pub(in super::super) fn validate_create_args(
        guest: &Guest,
        entry: zx_vaddr_t,
    ) -> Result<NonNull<Thread>, Status> {
        debug_assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let root_vmar = guest.root_vmar();
        if entry < root_vmar.base().0 || entry >= root_vmar.base().0 + root_vmar.size() {
            return Err(Status::INVALID_ARGS);
        }

        let thread = NonNull::new(current_get()).ok_or(Status::BAD_STATE)?;
        // SAFETY: `current_get()` returned non-null, so `thread` points to the live currently
        // executing `Thread`, which cannot exit or be destroyed during this call; this temporary
        // `&Thread` is dropped immediately after `vcpu()`.
        if unsafe { thread.as_ref() }.vcpu() {
            return Err(Status::BAD_STATE);
        }

        Ok(thread)
    }

    /// Creates an in-place initializer for a `VcpuCommon` belonging to `guest` with 1-based
    /// `vcpu_id` and backend `kind`, running on `thread`.
    ///
    /// # Safety
    ///
    /// - `guest` must outlive the initialized `VcpuCommon`, and no `&mut Guest` reference may be
    ///   created while this `VcpuCommon` exists.
    /// - `thread` must be the live current thread (`current_get()`), and the caller must ensure
    ///   `self.thread` is nulled under `Thread::get_list_lock()` before `thread` exits (by
    ///   registering a `MigrateFn` on `thread` that calls [`Self::clear_thread_on_exit`] during
    ///   `MigrateStage::Exiting` and never clearing or replacing it while `self.thread` is
    ///   non-null except via [`Self::unregister_thread_callbacks`], or by calling
    ///   [`Self::unregister_thread_callbacks`] before `thread` exits).
    /// - Before dropping the owning `Vcpu`, any migrate/context-switch callbacks registered on
    ///   `thread` must be cleared via [`Self::unregister_thread_callbacks`] (e.g. from
    ///   `Vcpu::teardown_shared` / `Vcpu::recycle`).
    /// - `vcpu_id` must satisfy `vcpu_id >= BASE_PROCESSOR_VCPU_ID` (`1..=MAX_GUEST_VCPUS`).
    pub(in super::super) unsafe fn init(
        guest: &Guest,
        vcpu_id: u16,
        kind: VcpuKind,
        thread: NonNull<Thread>,
    ) -> impl Init<Self> {
        assert!(vcpu_id >= BASE_PROCESSOR_VCPU_ID && usize::from(vcpu_id) <= MAX_GUEST_VCPUS);
        init!(Self {
            guest: NonNull::from(guest),
            vcpu_id: vcpu_id as u8,
            kind,
            kicked: AtomicBool::new(false),
            in_use: AtomicBool::new(false),
            last_cpu: AtomicU32::new(INVALID_CPU),
            thread: AtomicPtr::new(thread.as_ptr()),
        })
    }

    /// Returns a shared reference to the owning `Guest`.
    #[inline]
    pub(in super::super) fn guest(&self) -> &Guest {
        // SAFETY: The guest outlives the VCPU and has no `&mut` aliases, as `VcpuCommon::init` /
        // `Vcpu::create` requires.
        unsafe { self.guest.as_ref() }
    }

    /// Returns the hardware virtualization backend active for this VCPU.
    #[inline]
    pub(in super::super) fn kind(&self) -> VcpuKind {
        self.kind
    }

    /// Returns the 1-based VCPU ID (`1..=MAX_GUEST_VCPUS`).
    #[inline]
    pub(in super::super) fn vcpu_id(&self) -> u16 {
        u16::from(self.vcpu_id)
    }

    /// Returns the 0-based APIC ID of this VCPU (`vcpu_id - 1`).
    #[inline]
    pub(in super::super) fn apic_id(&self) -> u16 {
        let vcpu_id = self.vcpu_id();
        debug_assert!(vcpu_id >= BASE_PROCESSOR_VCPU_ID);
        vcpu_id - 1
    }

    /// Returns whether this VCPU is the bootstrap processor (BSP).
    #[inline]
    pub(in super::super) fn is_bsp(&self) -> bool {
        self.vcpu_id() == BASE_PROCESSOR_VCPU_ID
    }

    /// Returns the atomic tracking the last CPU holding this VCPU's hardware state.
    #[inline]
    pub(in super::super) fn last_cpu(&self) -> &AtomicU32 {
        &self.last_cpu
    }

    /// Replaces `last_cpu` with `INVALID_CPU` non-atomically and returns the previous value.
    ///
    /// Used during VCPU teardown after [`Self::unregister_thread_callbacks`] has made `last_cpu`
    /// quiescent and `&mut self` provides exclusive access.
    #[inline]
    pub(in super::super) fn take_last_cpu(&mut self) -> u32 {
        core::mem::replace(self.last_cpu.get_mut(), INVALID_CPU)
    }

    /// Some explanation is required for why we use a relaxed atomic load here.
    /// `thread` is initially set during our construction in a context where the
    /// caller guarantees that `thread`'s instance cannot exit.  After this, there
    /// will only ever be one more assignment made to this variable, when the thread
    /// exits and calls the registered migration function.  This happens with the
    /// global Thread list_lock held, and is what is used to make sure that the
    /// thread cannot exit out from under us during operations like Kick and
    /// Interrupt.
    ///
    /// There are many other places in the code, however, where the code simply
    /// wants to check to see the calling thread is the same as `thread`.  There
    /// are only two options here.
    ///
    /// 1) The calling thread (A) is not the same thread as our thread.  If our
    ///    initial thread was B, then thread can only ever have two values; either B
    ///    or nullptr.  A will never match, regardless of whether or not B has
    ///    exited or not yet.  We need the `thread` member to be atomic in order
    ///    to avoid a formal data race, but nothing more.
    /// 2) The calling thread (A) *is* the same as our thread.  This means that our
    ///    thread is currently running, and cannot exit out from under us.  We
    ///    don't even need the atomic load in this case, since it is A who will
    ///    eventually perform the mutation setting thread to nullptr, so no
    ///    concurrent write is possible.
    ///
    /// In either case, we don't actually need to hold the Thread::get_list_lock() in
    /// order to simply check to see if a calling thread is our thread.  All we
    /// need is a relaxed atomic load to deal with case 1 (above).
    #[inline]
    pub(in super::super) fn thread_is_our_thread(&self, thread: *const Thread) -> bool {
        core::ptr::eq(thread, self.thread.load(Ordering::Relaxed))
    }

    /// Clears `context_switch_fn` and nulls `self.thread` during `MigrateStage::Exiting`.
    ///
    /// # Safety
    ///
    /// - Must only be called during `MigrateStage::Exiting` for `self.thread` while both
    ///   `Thread::get_list_lock()` and `self.thread`'s lock are held.
    /// - `thread_proof` must be the lock proof for `self.thread`.
    pub(in super::super) unsafe fn clear_thread_on_exit(
        &self,
        thread_proof: ChainLockProof<'_, Thread>,
    ) {
        // Clear `context_switch_fn` while holding `thread`'s lock before nulling
        // `self.thread`: `Thread::current_exit` releases `Thread::get_list_lock()` after
        // `MigrateStage::Exiting` and only later performs the exiting thread's final
        // `Scheduler::context_switch`, so a concurrent `Vcpu::recycle` seeing
        // `self.thread == null` must not race with `context_switch_fn`.
        let _ = thread_proof.set_context_switch_fn_locked(None);
        // The `thread` is exiting and so we must clear our reference to it.
        // The thread list lock is held while the thread exits.
        self.thread.store(core::ptr::null_mut(), Ordering::Relaxed);
    }

    /// Verifies that the calling thread is `self.thread` in a normal, non-reentrant thread
    /// context, and claims exclusive access to the VCPU's thread-owned state for the lifetime of
    /// the returned guard.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok((guard, current_thread))`, for the lifetime of `guard` (which is
    /// `!Send + !Sync`):
    ///
    /// - `current_thread` is the non-null, live current thread (`current_get()`) and equals
    ///   `self.thread`, so it cannot exit while executing this call.
    /// - No other invocation of `enter_our_thread` on `self` can succeed concurrently, granting
    ///   exclusive, non-reentrant access to thread-owned VCPU state (`pv_clock_state`,
    ///   `extended_register_state`, and backend state not shared with callbacks).
    /// - On return, `!ints_disabled()`, `!blocking_disallowed()`, and `num_spinlocks_held() == 0`
    ///   hold on the calling thread. Because every active `ChainLockTransaction` keeps interrupts
    ///   disabled (`KernelTransactionHooks`), `!ints_disabled()` also implies no
    ///   `ChainLockTransaction` is active on this CPU.
    #[inline]
    pub(in super::super) fn enter_our_thread(
        &self,
    ) -> Result<(VcpuInUseGuard<'_>, NonNull<Thread>), Status> {
        assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let Some(current_thread) = NonNull::new(current_get()) else {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        };
        if !self.thread_is_our_thread(current_thread.as_ptr()) {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        if self.in_use.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err()
        {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        Ok((VcpuInUseGuard(self, PhantomData), current_thread))
    }

    /// Atomically reads and clears the `kicked` flag.
    #[inline]
    pub(in super::super) fn check_and_clear_kicked(&self) -> bool {
        self.kicked.swap(false, Ordering::SeqCst)
    }

    /// Sends an IPI to the CPU running this VCPU's thread if the thread is currently running and
    /// `self.last_cpu` (loaded under `thread`'s lock) is valid (not `INVALID_CPU`).
    fn interrupt_cpu(&self) {
        // Enter the global thread list lock, allowing us to see if our thread still exists.
        ksync::lock!(let _guard = Thread::get_list_lock().lock());
        let thread = self.thread.load(Ordering::Relaxed);
        if !thread.is_null() {
            // If our thread is still around, grab its lock to prevent last_cpu
            // bookkeeping from changing.
            //
            // TODO(johngro): Do we need any of this?  Can we just use the Thread's
            // last_cpu member instead?
            // SAFETY: By `self.thread`'s safety invariant, `thread` is nulled under
            // `Thread::get_list_lock()` during `MigrateStage::Exiting` or
            // `unregister_thread_callbacks`, so any non-null load observed while holding
            // `Thread::get_list_lock()` points to a live, non-erased `Thread`.
            let thread_ref = unsafe { &*thread };
            single_chain_lock_guard_owned!(
                thread_guard,
                thread_ref,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Vcpu::InterruptCpu")
            );

            // If the VCPU thread is still running, and we have a valid target CPU, send
            // the thread's CPU an IPI.
            if thread_guard.proof().state() == ThreadStateKind::Running {
                let cpu = self.last_cpu.load(Ordering::Relaxed);
                if cpu != INVALID_CPU {
                    mp::interrupt(MpIpiTarget::Mask, cpu_num_to_mask(cpu));
                }
            }
        }
    }

    /// Kicks the VCPU out of the guest, causing a pending or future `enter` to return.
    pub(in super::super) fn kick(&self, local_apic_state: &LocalApicState) {
        self.kicked.store(true, Ordering::SeqCst);
        // Cancel any pending or upcoming wait-for-interrupts.
        local_apic_state.interrupt_tracker.cancel();
        self.interrupt_cpu();
    }

    /// Raises an interrupt on the VCPU.
    pub(in super::super) fn interrupt(
        &self,
        local_apic_state: &LocalApicState,
        vector: u32,
    ) -> Result<(), Status> {
        let result = local_apic_state.interrupt_tracker.interrupt(vector);
        if result.is_ok() {
            self.interrupt_cpu();
        }
        result
    }

    /// Returns information about the VCPU.
    #[inline]
    pub(in super::super) fn get_info(&self) -> zx_info_vcpu_t {
        if self.kicked.load(Ordering::SeqCst) {
            return zx_info_vcpu_t { flags: ZX_INFO_VCPU_FLAG_KICKED };
        }
        zx_info_vcpu_t::default()
    }

    /// Unregisters `thread`'s migrate and context-switch callbacks (and clears its `vcpu` flag)
    /// through `&self`.
    ///
    /// # Safety
    ///
    /// - `thread_lists_init` must have completed.
    /// - If `self.thread` is non-null, it must not have been erased from the global thread lists.
    /// - Must be called during teardown of the owning `Vcpu` while only `thread`'s callbacks and
    ///   the VCPU's local APIC timer may hold shared references (no other external references
    ///   remain).
    ///
    /// # Panics
    ///
    /// Panics if called when interrupts are disabled, blocking is disallowed, or any spinlock is
    /// held (`!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0`, which also
    /// rules out any held `Thread::get_list_lock()`, scheduler `queue_lock_`, or active
    /// `ChainLockTransaction` via `KernelTransactionHooks`).
    pub(in super::super) unsafe fn unregister_thread_callbacks(&self) {
        assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let (old_migrate, old_context_switch) = {
            // Taking the Thread list lock guarantees that our thread cannot be in the
            // Exiting stage of our migration function as Thread::Exit holds the list
            // lock during the migration callback.  `thread` is only ever mutated
            // during this callback as the thread exits (or swapped to null here), so we
            // are guaranteed to see either our thread, or nullptr if the thread has
            // already exited.
            ksync::lock!(let mut list_guard = Thread::get_list_lock().lock());
            let thread = self.thread.swap(core::ptr::null_mut(), Ordering::Relaxed);
            if !thread.is_null() {
                // SAFETY: By `self.thread`'s safety invariant, `thread` was non-null under
                // `Thread::get_list_lock()`, so it points to a live, non-erased `Thread` that
                // cannot exit while `list_guard` is held.
                let thread_ref = unsafe { &*thread };
                single_chain_lock_guard_owned!(
                    thread_guard,
                    thread_ref,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Vcpu::~Vcpu")
                );
                thread_ref.set_vcpu(false);
                // Clear the migration function, so that `thread` does not reference
                // `self` after destruction of the VCPU.
                // SAFETY: Caller guarantees `thread_lists_init` has completed and `thread_ref`
                // has not exited (not erased from thread lists), and the release `assert!` above
                // verified `!ints_disabled()` and `num_spinlocks_held() == 0` (ruling out any
                // held scheduler `queue_lock_` or active `ChainLockTransaction`).
                let old_migrate = unsafe {
                    thread_guard
                        .proof()
                        .set_migrate_fn_locked(None, list_guard.as_mut().token_mut())
                };
                let old_context_switch = thread_guard.proof().set_context_switch_fn_locked(None);
                (old_migrate, old_context_switch)
            } else {
                (None, None)
            }
        };
        drop((old_migrate, old_context_switch));
    }
}

/// Applies Spectre V2 return-address-stack mitigation immediately after exiting a guest.
#[inline]
pub(in super::super) fn mitigate_spectre_v2_exit() {
    if !BootOptions::get().x86_disable_spec_mitigations {
        // Spectre V2: Ensure that code executed in the VM guest cannot influence
        // return address prediction in the host.
        x86_ras_fill();
    }
}

/// Applies Spectre V2 indirect-branch prediction barrier when returning from `Vcpu::enter` to host
/// userspace.
#[inline]
pub(in super::super) fn mitigate_spectre_v2_return_to_host() {
    // Spectre V2: Ensure that code executed in the VM guest cannot influence
    // indirect branch prediction in the host.
    //
    // TODO(https://fxbug.dev/42108888): We may be able to avoid the IBPB here; the kernel
    // is either built with a retpoline or has Enhanced IBRS enabled. We
    // currently execute an IBPB on context-switch to a new aspace. The IBPB is
    // currently only here to protect hypervisor user threads.
    if !BootOptions::get().x86_disable_spec_mitigations && x86_cpu_has_ibpb() {
        // SAFETY: Kernel code runs at CPL 0 and `x86_cpu_has_ibpb()` checked that the CPU
        // supports IBPB.
        unsafe { x86_cpu_ibpb() };
    }
}
