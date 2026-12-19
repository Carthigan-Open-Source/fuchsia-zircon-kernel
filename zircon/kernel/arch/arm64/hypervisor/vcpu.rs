// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor virtual CPU (`Vcpu`), `GichState`, and `AutoGich` implementation.

use core::cell::UnsafeCell;
use core::convert::Infallible;
use core::marker::PhantomData;
use core::mem::{align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use debug::dprintf;
use fbl::{Recyclable, UniquePtr};
use kalloc::prelude::*;
use ksync::KCell;
use libarch::arm64::HypervisorConfigurationRegister;
use pin_init::{PinInit, Zeroable, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ZX_INFO_VCPU_FLAG_KICKED, zx_info_vcpu_t, zx_port_packet_t, zx_vaddr_t, zx_vcpu_io_t,
    zx_vcpu_state_t,
};

use super::NUM_INTERRUPTS;
use super::el2_state::{El2State, IS_MAX_LRS, IchState};
use super::guest::Guest;
use super::vmexit::{timer_maybe_interrupt, vmexit_handler};
use crate::arch_rs::arm64::MAX_CACHE_LINE;
use crate::arch_rs::arm64::mmu::arm64_vttbr;
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{
    InterruptSavedState, arch_interrupt_restore, arch_interrupt_save, blocking_disallowed,
    ints_disabled, set_blocking_disallowed,
};
use crate::gic_common::{
    GIC_BASE_SPI, InterruptState, gic_default_gich_vmcr, gic_get_lr_from_vector, gic_get_num_lrs,
    gic_get_num_pres, gic_get_vector_from_lr, gic_read_gich_state, gic_write_gich_state,
};
use crate::hypervisor::interrupt_tracker::InterruptTracker;
use crate::hypervisor::ktrace::{VcpuExit, ktrace_vcpu_enter, ktrace_vcpu_exit};
use crate::kconcurrent::{
    ChainLockProof, ChainLockTransaction, ChainLocked, NO_IRQ_SAVE_OPTION, clt_tag,
    single_chain_lock_guard_owned,
};
use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
use crate::kernel::deferred_deleter::drain_current;
use crate::kernel::mp::{MpIpiTarget, cpu_num_to_mask, interrupt as mp_interrupt};
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::stats::guest_stats_inc;
use crate::kernel::thread::{
    MigrateFn, MigrateStage, Thread, current_get, eager_resched_disable_count,
    preempt_disable_count,
};
use crate::kernel::types::{INVALID_CPU, cpu_num_t};
use crate::ksync_kernel::IrqSavePolicy;
use crate::platform_rs::timer::InstantMono;

const LR_TRACKER_WORDS: usize = NUM_INTERRUPTS.div_ceil(u64::BITS as usize);

static_assert!(LR_TRACKER_WORDS == 4);
static_assert!(IS_MAX_LRS == u64::BITS as usize);

unsafe extern "C" {
    /// Enters the EL2 guest using `vttbr`, `state`, and `hcr` (`arm64_el2_enter` in `el2.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `El2CpuState` is active on the calling CPU with `VTCR_EL2` configured (as guaranteed by a
    ///   live [`Guest`] created via [`Guest::create`]).
    /// - The calling CPU is executing in the normal Zircon EL2h kernel environment with `FEAT_VHE`
    ///   enabled, interrupts and preemption disabled, `SP_EL0` safe to zero on exit, and `HCR_EL2`
    ///   expected to restore to `HCR_EL2_RW | HCR_EL2_E2H | HCR_EL2_TGE`. Host `VBAR_EL2`,
    ///   `CNTHCTL_EL2`, `PAN`, and `DAIF` are preserved across the call.
    /// - `TPIDR_EL1` points to the live calling thread's 16-byte-aligned, wired
    ///   `ArchThread::sp`, and no other code concurrently accesses
    ///   `current_thread->arch.fpstate` during the call (upheld while `AutoGich` keeps interrupts
    ///   and preemption disabled and `arm64_el2_enter` masks `DAIF = 0xf`, since context switches
    ///   cannot run and debugger accesses require the thread to be suspended or in an exception).
    ///   On a guest FP trap, `el2.S` temporarily reuses `current_thread->arch.fpstate`'s `regs`,
    ///   `fpcr`, and `fpsr` fields (never `p_regs` or `ffr`) and restores hardware FP registers
    ///   before returning.
    /// - `state` is non-null, `align_of::<El2State>()`-aligned (at least 16-byte aligned for
    ///   `ldp`/`stp q0, q1` in `el2.S`), points to `size_of::<El2State>()` bytes within a single
    ///   live allocation valid for reads and writes containing a valid, initialized [`El2State`]
    ///   with exclusive access, and no Rust references to `*state` are live across the call.
    /// - `(*state).guest_state.system_state.spsr_el2` encodes a valid lower AArch64 exception level
    ///   (`EL0t`, `EL1t`, or `EL1h`, never `EL2`, as maintained by `Vcpu::create`,
    ///   `Vcpu::write_state`, and `vmexit_handler`).
    /// - `vttbr` encodes a valid stage-2 translation table root and live VMID for the guest, and
    ///   `hcr` is a valid `HCR_EL2` configuration (`E2H == 1`, `TGE == 0`, `RW == 1`, `VM == 1`).
    fn arm64_el2_enter(vttbr: u64, state: *mut El2State, hcr: u64) -> Result<(), Status>;
}

const GICH_HCR_EN: u32 = 1 << 0;
const GICH_HCR_UIE: u32 = 1 << 1;
const GICH_MISR_U: u32 = 1 << 1;
const SPSR_DAIF: u64 = 0b1111 << 6;
const SPSR_EL1H: u64 = 0b0101;
const SPSR_NZCV: u64 = 0b1111 << 28;

const INITIAL_HCR: u64 = {
    let mut hcr = HypervisorConfigurationRegister::new();
    hcr.set_vm(true)
        .set_ptw(true)
        .set_fmo(true)
        .set_imo(true)
        .set_amo(true)
        .set_twi(true)
        .set_twe(true)
        .set_tid3(true)
        .set_tsc(true)
        .set_tsw(true)
        .set_tvm(true)
        .set_rw(true)
        .set_e2h(true)
        .set_dc(true);
    hcr.bits()
};

fn vmpidr_of(vpid: u16) -> u64 {
    const RES1: u64 = 1 << 31;
    u64::from(vpid) | RES1
}

#[inline(always)]
fn occupied_lrs(ich_state: &IchState) -> impl Iterator<Item = (usize, InterruptState, u32)> + '_ {
    let lrs = &ich_state.lr[..usize::from(ich_state.num_lrs).min(IS_MAX_LRS)];
    lrs.iter().enumerate().filter_map(|(i, &lr)| {
        if (ich_state.elrsr & (1u64 << (i & 63))) != 0 {
            return None;
        }
        let (vector, state) = gic_get_vector_from_lr(lr);
        Some((i, state, vector))
    })
}

/// Populates `ich_state` list registers from pending interrupts in `gich_state`.
///
/// # Panics
///
/// Panics if no GIC hardware interface has been registered via `arm_gic_hw_interface_register`.
///
/// # Safety
///
/// The caller must ensure exclusive, non-concurrent access to `gich_state`'s list-register
/// tracking, ordered by a `happens-before` edge after any prior list-register tracking access
/// (such as [`GichState::track_all_list_registers`]).
unsafe fn gich_maybe_interrupt(gich_state: &GichState, ich_state: &mut IchState) {
    // From ARM GIC v3/v4, Section 4.8: If, on a particular CPU interface,
    // multiple pending interrupts have the same priority, and have sufficient
    // priority for the interface to signal them to the PE, it is IMPLEMENTATION
    // DEFINED how the interface selects which interrupt to signal.
    //
    // If interrupts are of the same priority, we can choose whatever ordering
    // we prefer when populating the LRs.
    let mut elrsr = ich_state.elrsr;
    while elrsr != 0 {
        let Some(vector) = gich_state.pop() else {
            // There are no more pending interrupts.
            break;
        };
        let mut lr_index = elrsr.trailing_zeros();
        // From ARM GIC v3/v4, Section 4.8: If the GIC implements fewer than 256
        // priority levels, the low-order bits of the priority fields are
        // RAZ/WI.
        // ...
        // In the GIC prioritization scheme, lower numbers have higher priority.
        //
        // We may have as few as 16 priority levels, so step by 16 to the next
        // lowest priority in order to prioritize SGIs and PPIs over SPIs.
        let prio: u8 = if vector < GIC_BASE_SPI { 0 } else { 0x10 };
        let mut state = InterruptState::Pending;

        // SAFETY: The caller guarantees exclusive, non-concurrent access ordered by a
        // `happens-before` edge after any prior list-register tracking access.
        if unsafe { gich_state.in_list_register(vector) } {
            core::hint::cold_path();
            let mut active_lr = None;
            for (i, s, v) in occupied_lrs(ich_state) {
                if v == vector && s == InterruptState::Active {
                    active_lr = Some(i);
                    break;
                }
            }
            let Some(i) = active_lr else {
                // Skip an interrupt if it is in an LR, and its state is not changing.
                continue;
            };
            // If the interrupt is active, change its state to pending and active.
            state = InterruptState::PendingAndActive;
            lr_index = (i as u32) & (IS_MAX_LRS as u32 - 1);
        }

        ich_state.lr[lr_index as usize] = gic_get_lr_from_vector(prio, state, vector);
        elrsr &= !(1u64 << lr_index);
        // SAFETY: The caller guarantees exclusive, non-concurrent access to `gich_state`'s
        // list-register tracking, ordered by a `happens-before` edge after prior accesses.
        unsafe { gich_state.track_list_register(vector) };
    }
}

/// Fixed-size bitset tracking which interrupt vectors (`0..NUM_INTERRUPTS`) are currently
/// present in GICH list registers.
///
/// Uses `[u64; LR_TRACKER_WORDS]` instead of `bitmap::RawBitmapGeneric` so `clear`, `set`,
/// `contains`, and `any` compile inline without slice/iterator or `memset` call overhead on the
/// VM-entry/VM-exit hot path.
struct LrTracker([u64; LR_TRACKER_WORDS]);

impl LrTracker {
    #[inline]
    const fn new() -> Self {
        Self([0; LR_TRACKER_WORDS])
    }

    #[inline]
    fn clear(&mut self) {
        self.0 = [0; LR_TRACKER_WORDS];
    }

    #[inline]
    fn set(&mut self, vector: u32) {
        let idx = vector as usize;
        if idx < NUM_INTERRUPTS {
            self.0[idx >> 6] |= 1u64 << (idx & 63);
        }
    }

    #[inline]
    fn contains(&self, vector: u32) -> bool {
        let idx = vector as usize;
        idx < NUM_INTERRUPTS && ((self.0[idx >> 6] >> (idx & 63)) & 1) != 0
    }

    #[inline]
    fn any(&self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3]) != 0
    }
}

/// Stores the state of the GICH across VM exits.
#[pin_data]
pub struct GichState {
    /// Tracks pending interrupts.
    #[pin]
    interrupt_tracker: InterruptTracker<NUM_INTERRUPTS>,

    /// Tracks interrupts in list registers.
    // Safety invariant: All accesses must be non-concurrent with any mutation
    // (`track_list_register`, `track_all_list_registers`) and ordered by a `happens-before` edge
    // across threads/CPUs (established in `Vcpu` via `VcpuInUseGuard`'s `Release`/`Acquire` on
    // `in_use`).
    lr_tracker: UnsafeCell<LrTracker>,
}

impl GichState {
    /// Creates an in-place pinned initializer for `GichState`.
    fn init() -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            interrupt_tracker <- InterruptTracker::init(),
            lr_tracker: UnsafeCell::new(LrTracker::new()),
        })
    }

    /// Returns whether there are pending interrupts.
    #[inline]
    fn pending(&self) -> bool {
        self.interrupt_tracker.pending()
    }

    /// Pops the highest-priority pending interrupt.
    #[inline]
    fn pop(&self) -> Option<u32> {
        self.interrupt_tracker.pop()
    }

    /// Marks compile-time validated interrupt `VECTOR` as pending in the VCPU's interrupt tracker.
    #[inline]
    pub(super) fn track_const<const VECTOR: u32>(&self) {
        self.interrupt_tracker.track_const::<VECTOR>();
    }

    /// Tracks the given interrupt vector, and signals any waiters.
    #[inline]
    fn interrupt(&self, vector: u32) -> Result<(), Status> {
        self.interrupt_tracker.interrupt(vector)
    }

    /// Cancels a wait for an interrupt.
    #[inline]
    fn cancel(&self) {
        self.interrupt_tracker.cancel();
    }

    /// Waits for an interrupt until `deadline`.
    #[inline]
    pub(super) fn wait(&self, deadline: InstantMono) -> Result<(), Status> {
        self.interrupt_tracker.wait(deadline, None)
    }

    /// Returns whether any interrupt is currently tracked as active/pending in a list register.
    ///
    /// # Safety
    ///
    /// The caller must ensure this method is called non-concurrently with
    /// [`Self::track_list_register`] and [`Self::track_all_list_registers`], and ordered by a
    /// `happens-before` edge after any prior mutation.
    #[inline]
    pub(super) unsafe fn is_using_list_register(&self) -> bool {
        // SAFETY: The caller guarantees non-concurrent access ordered by a `happens-before` edge
        // after any prior `lr_tracker` mutation.
        let lr_tracker = unsafe { &*self.lr_tracker.get() };
        lr_tracker.any()
    }

    /// Returns whether `vector` is currently in a list register.
    ///
    /// # Safety
    ///
    /// The caller must ensure this method is called non-concurrently with
    /// [`Self::track_list_register`] and [`Self::track_all_list_registers`], and ordered by a
    /// `happens-before` edge after any prior mutation.
    #[inline]
    unsafe fn in_list_register(&self, vector: u32) -> bool {
        // SAFETY: The caller guarantees non-concurrent access ordered by a `happens-before` edge
        // after any prior `lr_tracker` mutation.
        let lr_tracker = unsafe { &*self.lr_tracker.get() };
        lr_tracker.contains(vector)
    }

    /// Marks `vector` as present in a list register.
    ///
    /// # Safety
    ///
    /// The caller must ensure exclusive, non-concurrent access to list-register tracking, ordered
    /// by a `happens-before` edge after any prior access via [`Self::is_using_list_register`],
    /// [`Self::in_list_register`], [`Self::track_list_register`], or
    /// [`Self::track_all_list_registers`].
    #[inline]
    unsafe fn track_list_register(&self, vector: u32) {
        // SAFETY: The caller guarantees exclusive non-concurrent access ordered by a
        // `happens-before` edge after all prior `lr_tracker` accesses.
        let lr_tracker = unsafe { &mut *self.lr_tracker.get() };
        lr_tracker.set(vector);
    }

    /// Rebuilds the list-register bitmap from all occupied list registers in `ich_state`.
    ///
    /// # Safety
    ///
    /// The caller must ensure exclusive, non-concurrent access to list-register tracking, ordered
    /// by a `happens-before` edge after any prior access via [`Self::is_using_list_register`],
    /// [`Self::in_list_register`], [`Self::track_list_register`], or
    /// [`Self::track_all_list_registers`].
    #[inline]
    unsafe fn track_all_list_registers(&self, ich_state: &IchState) {
        // SAFETY: The caller guarantees exclusive non-concurrent access ordered by a
        // `happens-before` edge after all prior `lr_tracker` accesses.
        let lr_tracker = unsafe { &mut *self.lr_tracker.get() };
        lr_tracker.clear();
        for (_, _, v) in occupied_lrs(ich_state) {
            lr_tracker.set(v);
        }
    }
}

#[cold]
#[inline(never)]
fn log_vcpu_enter_failure(err: Status, elr_el2: u64) {
    ktrace_vcpu_exit(VcpuExit::Failure, elr_el2);
    dprintf!(INFO, "hypervisor: VCPU enter failed: {}\n", err.into_raw());
}

fn vmexit_interrupt_ktrace_meta(misr: u32) -> VcpuExit {
    if (misr & GICH_MISR_U) != 0 {
        VcpuExit::UnderflowMaintenanceInterrupt
    } else {
        VcpuExit::PhysicalInterrupt
    }
}

/// A guard-like object that loads a GICH within a given scope.
#[must_use]
struct AutoGich {
    apd: AutoPreemptDisabler,
    ich_state: NonNull<IchState>,
    int_state: InterruptSavedState,
}

impl AutoGich {
    /// Constructing an `AutoGich` disables interrupts, disables preemption, and
    /// marks the calling thread as not being allowed to block (in order to catch
    /// programming errors). Destroying restores those previous states.
    ///
    /// # Panics
    ///
    /// - For GICv2: panics if `GICH` is not initialized, `ich_state.num_aprs != 1`, or
    ///   `ich_state.num_lrs > 64`.
    /// - For GICv3/v4: panics if `ich_state.num_aprs > 4` or `ich_state.num_lrs > 16`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - A GIC hardware interface has been registered with a valid virtual CPU interface on
    ///   the calling CPU (at EL2 with GICv3/v4 virtual interface system registers implemented and
    ///   `ICC_SRE_EL2.SRE == 1`, established at boot in `zircon/kernel/lib/arch/arm64/drop-el.S`,
    ///   for GICv3/v4, or mapped GICH for GICv2), and remains valid until the guard is dropped.
    /// - Interrupts must be enabled (`!ints_disabled()`) and blocking must be permitted
    ///   (`!blocking_disallowed()`) on entry, and the caller must not re-enable interrupts,
    ///   preemption, or blocking while the returned `AutoGich` is live.
    /// - `ich_state` must be properly aligned (`align_of::<IchState>()`) and point to a valid,
    ///   initialized [`IchState`] that remains valid for reads on entry, free of conflicting Rust
    ///   references while the guard is live, and valid for exclusive writes when this guard is
    ///   dropped on the same thread and CPU.
    /// - `ich_state.num_aprs` and `ich_state.num_lrs` must not exceed the CPU's
    ///   hardware-implemented counts reported by `ICH_VTR_EL2` / `GICH_VTR`
    ///   (`1 << (gic_get_num_pres() - 5)` and `gic_get_num_lrs()`) both on entry and when dropped
    ///   (they must not be mutated beyond hardware limits while the guard is live).
    unsafe fn new(ich_state: NonNull<IchState>, pending: bool) -> Self {
        // From ARM GIC v3/v4, Section 8.4.5: Underflow Interrupt Enable. Enables
        // the signaling of a maintenance interrupt when the List registers are
        // empty, or hold only one valid entry.
        //
        // We use it when there are not enough free LRs to inject all pending
        // interrupts, so when guest finishes processing most of them, a maintenance
        // interrupt will cause VM exit and will give us a chance to inject the
        // remaining interrupts. The point of this is to reduce latency when
        // processing interrupts.
        let mut gich_hcr = GICH_HCR_EN;
        // SAFETY: The caller guarantees `ich_state` is aligned and points to a valid, initialized
        // `IchState` with no concurrent mutation.
        let num_lrs = unsafe { ich_state.as_ref().num_lrs };
        if pending && num_lrs > 1 {
            gich_hcr |= GICH_HCR_UIE;
        }

        debug_assert!(!ints_disabled());
        debug_assert!(!blocking_disallowed());
        let int_state = arch_interrupt_save();
        set_blocking_disallowed(true);
        let apd = AutoPreemptDisabler::new();
        // SAFETY: By `AutoGich::new`'s safety contract, `ich_state` is properly aligned and
        // points to a valid, initialized `IchState` with no conflicting Rust references.
        let ich_state_ref = unsafe { ich_state.as_ref() };
        // SAFETY: Interrupts and preemption are disabled on this CPU, and the caller upholds the
        // GIC virtual interface and `ich_state` hardware-limit preconditions.
        unsafe {
            gic_write_gich_state(ich_state_ref, gich_hcr);
        }

        Self { apd, ich_state, int_state }
    }
}

impl Drop for AutoGich {
    fn drop(&mut self) {
        debug_assert!(ints_disabled());
        debug_assert!(blocking_disallowed());
        // SAFETY: By `AutoGich::new`'s safety contract, `self.ich_state` is properly aligned and
        // points to a valid, initialized `IchState` with no conflicting Rust references and
        // exclusive write validity on drop.
        let ich_state = unsafe { self.ich_state.as_mut() };
        // SAFETY: Interrupts and preemption remain disabled on the constructing CPU, and the GIC
        // virtual interface (`EL2`/`FEAT_VHE`, `ICC_SRE_EL2.SRE == 1` on GICv3) and
        // `num_aprs`/`num_lrs` hardware-limit preconditions still hold.
        unsafe {
            gic_read_gich_state(ich_state);
        }
        // Restore interrupts and clear `blocking_disallowed` before calling `self.apd.enable()` so
        // any pending host interrupt that caused the VM exit is dispatched and EOI'd before
        // flushing deferred local preemption.
        set_blocking_disallowed(false);
        arch_interrupt_restore(self.int_state);
        self.apd.enable();
    }
}

/// Returns the number of active priorities registers, based on the number of
/// preemption bits.
///
/// From ARM GIC v2, Section 5.3.2: In GICv2, the only valid value is 5 bits.
///
/// From ARM GIC v3/v4, Section 8.4.2: If 5 bits of preemption are implemented
/// (bits [7:3] of priority), then there are 32 preemption levels... If 6 bits of
/// preemption are implemented (bits [7:2] of priority), then there are 64
/// preemption levels... If 7 bits of preemption are implemented (bits [7:1] of
/// priority), then there are 128 preemption levels...
fn num_aprs(num_pres: u8) -> u8 {
    1u8 << (num_pres - 5)
}

/// Sendable raw pointer to a pinned [`Vcpu`] captured by `Thread`'s migrate callback.
#[derive(Clone, Copy)]
struct VcpuCallbackPtr(*const Vcpu);

// SAFETY: `Vcpu` is `Send + Sync`, and `VcpuCallbackPtr` is only used in `Vcpu::migrate` to
// project disjoint field references (`thread` and `last_cpu`) without forming `&Vcpu`, while
// `Vcpu` remains pinned and alive (before `Vcpu::teardown_shared` clears `thread`'s migrate
// callback under `Thread::get_list_lock()` and `thread`'s lock).
unsafe impl Send for VcpuCallbackPtr {}

/// Cache-line-aligned wrapper around [`El2State`] stored inline in [`Vcpu`].
///
/// Aligning `El2State` to [`MAX_CACHE_LINE`] (64 bytes) prevents false sharing with cross-CPU
/// writes to `Vcpu::kicked` and `Vcpu::gich_state`, while exceeding the 16-byte alignment required
/// by `ldp`/`stp q0, q1` in `el2.S`.
#[repr(C, align(64))]
#[derive(Zeroable)]
struct AlignedEl2State(El2State);

static_assert!(align_of::<AlignedEl2State>() == MAX_CACHE_LINE);
static_assert!(align_of::<AlignedEl2State>() >= align_of::<El2State>());
static_assert!(offset_of!(AlignedEl2State, 0) == 0);
static_assert!(
    size_of::<AlignedEl2State>() == size_of::<El2State>().next_multiple_of(MAX_CACHE_LINE)
);

/// Represents a virtual CPU within a guest.
///
/// `#[repr(C)]` keeps the compact header (`guest`, `vpid`, `last_cpu`, `thread`, `kicked`,
/// `in_use`), `gich_state`, and `hcr` ahead of the 64-byte-aligned inline `el2_state` at the tail
/// so cross-CPU `kick()` and `interrupt()` writes cannot false-share a 64-byte cache line with
/// guest/host EL2 save-restore traffic. Structurally `!Unpin` via `#[pin] gich_state`.
#[pin_data]
#[repr(C)]
pub struct Vcpu {
    // Safety invariant: `guest` is non-null, aligned, and points to a live `Guest` that outlives
    // `self` with no conflicting `&mut Guest` references (`Vcpu::create` safety contract).
    guest: NonNull<Guest>,
    vpid: u16,
    // Safety invariant: Guarded by `self.thread`'s `ChainLock`, which must be held exclusively
    // when accessing via `KCell::get` or `KCell::get_mut`.
    last_cpu: KCell<cpu_num_t, <Thread as ChainLocked>::Class>,
    /// `thread` will be set to null when the thread exits during the `Exiting`
    /// stage of our migration function callback.
    // Safety & atomic ordering invariant: Guarded by `Thread::get_list_lock()` for all mutations
    // (initialized before sharing in `Vcpu::create`, cleared once to null in
    // `MigrateStage::Exiting` while `Thread::Exit` holds `Thread::get_list_lock()`) and for all
    // cross-thread dereferences (`interrupt_cpu`, `teardown_shared`), so `Ordering::Relaxed`
    // suffices under the spinlock. In `thread_is_our_thread`, `Ordering::Relaxed` also suffices
    // without the lock because a non-bound calling thread `A` (`!= null`) can never match either
    // initial bound thread `B` or `null`, while `B` itself cannot concurrently exit while running
    // `thread_is_our_thread`.
    thread: AtomicPtr<Thread>,
    kicked: AtomicBool,
    // Safety & atomic ordering invariant: Prevents re-entrant access to thread-owned state
    // (`el2_state`, `hcr`, and `gich_state.lr_tracker`) on `self.thread`. `enter_our_thread`
    // acquires `in_use` with `Ordering::Acquire` and `VcpuInUseGuard::drop` releases it with
    // `Ordering::Release`, establishing a happens-before edge between consecutive uses of the
    // guarded state (including across CPU migrations); `Ordering::Relaxed` suffices on CAS failure
    // because the caller returns `Err(Status::BAD_STATE)` without touching any guarded state.
    in_use: AtomicBool,
    #[pin]
    gich_state: GichState,
    // Safety invariant: Initialized during `Vcpu::create` and thereafter accessed only on
    // `self.thread` inside `Vcpu::enter` while holding `in_use`.
    hcr: UnsafeCell<u64>,
    /// Inline 64-byte-aligned EL2 guest/host/GICH register save area.
    // Safety invariant: Stored inline in this wired, kernel-heap-resident `Vcpu`, zeroed in place
    // via `pin_init::init_zeroed()` and populated during `Vcpu::create` before the `Vcpu` is
    // shared or returned, and thereafter accessed only on `self.thread` (verified via
    // `enter_our_thread`) without re-entrancy (`in_use`). `ich_state.num_aprs` and
    // `ich_state.num_lrs` are initialized on the creating CPU from `gic_get_num_pres()` (`5..=7`,
    // yielding `1 << (num_pres - 5) <= 4`) and `gic_get_num_lrs()` (`<= IS_MAX_LRS`) in
    // `Vcpu::create` and never mutated afterwards; under the platform invariant of symmetric
    // `ICH_VTR_EL2` / `GICH_VTR` virtual-interface capabilities across all CPUs, they remain
    // within every CPU's hardware-implemented limits for later `AutoGich` use on any CPU.
    el2_state: UnsafeCell<AlignedEl2State>,
}

static_assert!(align_of::<Vcpu>() == MAX_CACHE_LINE);
static_assert!(offset_of!(Vcpu, el2_state).is_multiple_of(MAX_CACHE_LINE));
// Isolate `el2_state` on separate cache lines from cross-CPU `kick()`/`interrupt()` state.
static_assert!(
    offset_of!(Vcpu, el2_state)
        >= (offset_of!(Vcpu, kicked) + size_of::<AtomicBool>()).next_multiple_of(MAX_CACHE_LINE)
);
static_assert!(
    offset_of!(Vcpu, el2_state)
        >= (offset_of!(Vcpu, gich_state) + size_of::<GichState>()).next_multiple_of(MAX_CACHE_LINE)
);

// SAFETY: `guest: NonNull<Guest>` outlives `self` (`Vcpu::create` safety contract) and is accessed
// only via `Sync` subobjects (`GuestPhysicalAspace`, `TrapMap`, `VpidAllocator`), and `vpid: u16`
// is immutable `Copy` data. Cross-thread operations (`kick`, `interrupt`, `get_info`, `migrate`,
// `teardown_shared`) synchronize via `Thread::get_list_lock()`, `thread`'s `ChainLock`,
// `last_cpu`'s `KCell`, atomics (`kicked`, `thread`, `in_use`), and `InterruptTracker`'s internal
// spinlock; thread-local state (`el2_state`, `gich_state`'s `lr_tracker`, `hcr`) is restricted to
// non-reentrant execution on `self.thread` via `enter_our_thread`. On drop (`Vcpu::recycle`),
// `teardown_shared` unregisters `thread`'s migrate callback before exclusively dropping
// `GichState`, `hcr`, and the inline `UnsafeCell<AlignedEl2State>`, and freeing the `kalloc::Box`
// on any thread via `kalloc::DefaultAllocator`. All underlying field types satisfy the required
// `Send`/`Sync` bounds verified below.
unsafe impl Send for Vcpu {}
// SAFETY: See `Send` safety comment above.
unsafe impl Sync for Vcpu {}

const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}
    assert_sync::<Guest>();
    assert_send::<InterruptTracker<NUM_INTERRUPTS>>();
    assert_sync::<InterruptTracker<NUM_INTERRUPTS>>();
    assert_send::<LrTracker>();
    assert_send::<El2State>();
    assert_send::<AlignedEl2State>();
};

// SAFETY: Every `Vcpu` is allocated via `kalloc::Box` in `Vcpu::create` and torn down here via a
// shared reference before `Box::from_non_null` forms an exclusive reference, avoiding any aliasing
// conflict with a concurrent scheduler migration callback on another CPU prior to lock acquisition.
unsafe impl Recyclable for Vcpu {
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `ptr` is a valid, uniquely owned `Vcpu` pointer allocated via `kalloc::Box` in
    ///   [`Vcpu::create`] (whose `guest` outlives it), and is not accessed after this call.
    ///
    /// # Panics
    ///
    /// Panics if called when interrupts are disabled, blocking is disallowed, any spinlock is held,
    /// or `current_get()` is null (`!ints_disabled() && !blocking_disallowed() &&
    /// num_spinlocks_held() == 0 && !current_get().is_null()`).
    unsafe fn recycle(ptr: NonNull<Self>) {
        // Enforce drop-context preconditions at runtime (`!ints_disabled()` also rules out active
        // `ChainLockTransaction`s, and `Vcpu::create` ran after `thread_lists_init`).
        assert!(
            !ints_disabled()
                && !blocking_disallowed()
                && num_spinlocks_held() == 0
                && !current_get().is_null()
        );
        // SAFETY: `ptr` points to a valid, initialized `Vcpu` whose `UniquePtr` is being dropped;
        // we use a shared `&Self` reference while unregistering the migrate callback so a
        // concurrent migration callback prior to acquiring `thread`'s lock never aliases an
        // exclusive `&mut`.
        let vcpu = unsafe { ptr.as_ref() };
        // SAFETY: The `assert!` above guarantees interrupts are enabled (so no active
        // `ChainLockTransaction`, `Thread` lock, spinlock, `Thread::get_list_lock()`, or
        // scheduler `queue_lock_` is held) on an initialized thread, `Vcpu::create` ran after
        // `thread_lists_init`, and `Vcpu::create`'s safety contract ensures a non-null
        // `vcpu.thread` remains a live, non-erased `Thread` while `Thread::get_list_lock()` is
        // held.
        unsafe { vcpu.teardown_shared() };

        let result = vcpu.guest().free_vpid(vcpu.vpid);
        assert!(result.is_ok());

        // SAFETY: The migrate callback has been unregistered under `Thread::get_list_lock()` and
        // `thread`'s lock, and the caller surrendered the sole `UniquePtr<Vcpu>`, so `ptr` is now
        // exclusively owned and was allocated via `kalloc::Box`.
        drop(unsafe { kalloc::Box::from_non_null(ptr) });
    }
}

/// Guard claiming non-reentrant access to a VCPU's thread-owned state while running on its thread.
///
/// Holds `PhantomData<*mut ()>` so it is `!Send + !Sync` and remains bound to the thread that
/// acquired it.
struct VcpuInUseGuard<'a>(&'a Vcpu, PhantomData<*mut ()>);

impl Drop for VcpuInUseGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // Synchronizes with `Ordering::Acquire` in `enter_our_thread` for any subsequent access
        // to `el2_state`, `hcr`, and `gich_state.lr_tracker`.
        self.0.in_use.store(false, Ordering::Release);
    }
}

impl Vcpu {
    /// Returns an in-place pinned initializer for a [`Vcpu`].
    ///
    /// Note that `el2_state` is zero-initialized in place via `pin_init::init_zeroed()` (avoiding
    /// staging `El2State` on the kernel stack) and does not yet hold valid guest or GICH fields.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `guest` points to a live [`Guest`] created via [`Guest::create`] that outlives the
    ///   initialized `Vcpu`, with no conflicting `&mut Guest` references while the `Vcpu` exists.
    /// - `vpid` is a valid VPID allocated from `guest` and uniquely owned by this `Vcpu` until
    ///   freed (or released on initialization failure).
    /// - `thread` is the live current kernel thread (`current_get()`), and before publishing the
    ///   `Vcpu` or letting `thread` exit, the caller ensures `self.thread` is cleared to null
    ///   under `Thread::get_list_lock()` on exit (via a registered `MigrateFn` handling
    ///   [`MigrateStage::Exiting`]) and remains a valid, non-erased `Thread` whenever non-null
    ///   under `Thread::get_list_lock()`.
    /// - Before publishing or exposing the initialized `Vcpu` to [`Vcpu::enter`] or other methods,
    ///   the caller populates `el2_state` in place with valid initial values (`elr_el2`,
    ///   `spsr_el2` encoding a valid lower AArch64 exception level, `vmpidr_el2`, and
    ///   `ich_state.{num_aprs, num_lrs, vmcr, elrsr}` matching the CPU's GIC hardware limits).
    /// - Before dropping the initialized `Vcpu`, any migration callback registered on `thread` is
    ///   cleared via [`Self::teardown_shared`] (e.g. from `Vcpu::recycle`).
    ///
    /// # Safety-usable invariant
    ///
    /// Upon successful initialization, `el2_state` is zero-initialized in place with valid
    /// all-zeroes bit patterns for [`AlignedEl2State`] / [`El2State`].
    unsafe fn init(
        guest: NonNull<Guest>,
        vpid: u16,
        thread: *mut Thread,
    ) -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            guest,
            vpid,
            last_cpu: KCell::new(INVALID_CPU),
            thread: AtomicPtr::new(thread),
            kicked: AtomicBool::new(false),
            in_use: AtomicBool::new(false),
            gich_state <- GichState::init(),
            hcr: UnsafeCell::new(INITIAL_HCR),
            el2_state <- pin_init::init_zeroed(),
        })
    }

    /// Returns a raw mutable pointer to this VCPU's inline, `MAX_CACHE_LINE`-aligned [`El2State`].
    ///
    /// # Safety-usable invariant
    ///
    /// The returned pointer is guaranteed to be:
    ///
    /// - Non-null and aligned to [`MAX_CACHE_LINE`] (64 bytes, `>= align_of::<El2State>()`).
    /// - Pointing to the start of `self.el2_state`'s live, initialized [`El2State`]
    ///   (`size_of::<El2State>()` readable and writable bytes within `self`'s single allocation;
    ///   when `self` resides on the wired kernel heap as returned by [`Vcpu::create`], those bytes
    ///   are wired kernel memory).
    /// - Derived directly from `self.el2_state.get()`, carrying `UnsafeCell` read/write provenance
    ///   covering `self.el2_state` and valid for the lifetime of `&self` (callers must still
    ///   uphold Rust aliasing and synchronization rules, e.g. via `enter_our_thread`).
    #[inline]
    fn el2_state_ptr(&self) -> *mut El2State {
        // `AlignedEl2State` is `#[repr(C, align(64))]` (`align == MAX_CACHE_LINE`) with `El2State`
        // at offset 0 (asserted above), so casting `*mut AlignedEl2State` to `*mut El2State`
        // preserves address, `MAX_CACHE_LINE` alignment, and `UnsafeCell` provenance covering
        // `El2State`.
        self.el2_state.get().cast::<El2State>()
    }

    #[inline]
    fn guest(&self) -> &Guest {
        // SAFETY: `Vcpu::create`'s safety contract guarantees `self.guest` points to a live
        // `Guest` that outlives `self`, with no conflicting `&mut Guest` references.
        unsafe { self.guest.as_ref() }
    }

    /// Unregisters `self.thread`'s migration callback and clears its `vcpu` flag via `&self`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `thread_lists_init` has completed.
    /// - The caller does not currently hold `Thread::get_list_lock()` or any scheduler
    ///   `queue_lock_`, has no active `ChainLockTransaction`, and does not already hold
    ///   `self.thread`'s lock.
    /// - If `self.thread` is non-null while `Thread::get_list_lock()` is held, it remains a
    ///   valid, live, non-erased `Thread` for the duration of that lock.
    unsafe fn teardown_shared(&self) {
        let old_migrate = {
            // Taking the Thread list lock guarantees that our thread cannot be in the
            // Exiting stage of our migration function as Thread::Exit holds the list
            // lock during the migration callback.  `thread` is only ever mutated
            // during this callback as the thread exits, so we are guaranteed to see
            // either our thread, or null if the thread has already exited.
            ksync::lock!(
                let mut list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>()
            );
            let thread_ptr = self.thread.load(Ordering::Relaxed);
            if !thread_ptr.is_null() {
                // SAFETY: By `Self::teardown_shared`'s safety contract and
                // `Thread::get_list_lock()`, `thread_ptr` is non-null, properly aligned, and points
                // to a live `Thread` initialized in `Vcpu::create`, with no conflicting
                // `&mut Thread` aliases.
                let thread = unsafe { &*thread_ptr };
                single_chain_lock_guard_owned!(
                    thread_guard,
                    thread,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Vcpu::~Vcpu")
                );
                thread.set_vcpu(false);
                // Clear the migration function, so that `thread` does not reference
                // `self` after destruction of the VCPU.
                // SAFETY: The caller guarantees `thread_lists_init` has completed, no scheduler
                // `queue_lock_` is held, and `thread` remains a live, non-erased `Thread` while
                // `Thread::get_list_lock()` is held.
                unsafe {
                    thread_guard
                        .proof()
                        .set_migrate_fn_locked(None, list_guard.as_mut().token_mut())
                }
            } else {
                None
            }
        };
        drop(old_migrate);
    }

    /// Creates a new `Vcpu` within `guest`, which begins execution at `entry`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `guest` was created via [`Guest::create`] (ensuring EL2 with `FEAT_VHE`, `El2CpuState`,
    ///   and a registered GIC hardware interface via `arm_gic_hw_interface_register`), its pointee
    ///   outlives the returned `Vcpu`, and no conflicting `&mut Guest` references exist while the
    ///   returned `Vcpu` is alive.
    /// - No exclusive `&mut Vcpu` reference (e.g. via `Pin::as_mut()` / `DerefMut`) is created
    ///   to the returned `Vcpu` until it is dropped via `Vcpu::recycle`.
    /// - This function is called after `thread_lists_init` has completed, in a normal running
    ///   kernel thread context (`!ints_disabled()`, `!blocking_disallowed()`, and no spinlocks or
    ///   active `ChainLockTransaction` held on the calling thread).
    /// - Either the calling thread is detached, or the returned `Vcpu` is dropped before the
    ///   calling thread exits.
    ///
    /// # Panics
    ///
    /// Dropping the returned `Pin<UniquePtr<Self>>` (via `Vcpu::recycle`) panics if called when
    /// interrupts are disabled, blocking is disallowed, any spinlock is held, or `current_get()`
    /// is null (`!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0 &&
    /// !current_get().is_null()`).
    pub unsafe fn create(guest: &Guest, entry: zx_vaddr_t) -> Result<Pin<UniquePtr<Self>>, Status> {
        debug_assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let gpa = guest.address_space();
        if entry >= gpa.size() {
            return Err(Status::INVALID_ARGS);
        }

        let thread_ptr = current_get();
        // SAFETY: The caller guarantees we are executing on an initialized running kernel thread,
        // and this temporary `&Thread` is dropped before any call that can block, reschedule, or
        // migrate `thread_ptr`.
        if unsafe { &*thread_ptr }.vcpu() {
            return Err(Status::BAD_STATE);
        }

        // SAFETY: `guest` was created via `Guest::create` (whose `# Safety-usable invariant`
        // guarantees EL2 with `FEAT_VHE` and a registered GIC hardware interface via
        // `arm_gic_hw_interface_register`; on GICv3, `gicv3_hw_interface_register` and
        // `zircon/kernel/lib/arch/arm64/drop-el.S` ensure `ICH_VTR_EL2` and `ICC_SRE_EL2.SRE == 1`,
        // and on GICv2 `GICH` is mapped). `num_lrs` and `num_pres` are sampled under the platform
        // invariant of symmetric `ICH_VTR_EL2` / `GICH_VTR` capabilities across CPUs.
        let (num_lrs, num_pres) = unsafe { (gic_get_num_lrs(), gic_get_num_pres()) };
        if !(5..=7).contains(&num_pres) || usize::from(num_lrs) > IS_MAX_LRS {
            return Err(Status::NOT_SUPPORTED);
        }

        let guest_ptr = NonNull::from_ref(guest);
        let vpid = guest.try_alloc_vpid()?;
        let mut vpid_cleanup = zr::defer(|| {
            let result = guest.free_vpid(vpid);
            assert!(result.is_ok());
        });

        // SAFETY: By `Vcpu::create`'s safety contract, `guest_ptr` points to a live `Guest`
        // created via `Guest::create` that outlives the `Vcpu` with no conflicting `&mut Guest`
        // references, and `thread_ptr` is the live current kernel thread (either detached or
        // outliving the `Vcpu`). `vpid` was allocated from `guest` above and is freed by
        // `vpid_cleanup` on failure. Below, before exposing or returning `vcpu`, we populate
        // `el2_state` (`elr_el2`, `spsr_el2 = SPSR_DAIF | SPSR_EL1H`, `vmpidr_el2`, and validated
        // `ich_state.{num_aprs, num_lrs, vmcr, elrsr}`) in place and register `migrate_fn` to clear
        // `vcpu.thread` under `Thread::get_list_lock()` on `MigrateStage::Exiting`; `Vcpu::recycle`
        // calls `teardown_shared` before drop.
        let init = unsafe { Self::init(guest_ptr, vpid, thread_ptr) };
        let Ok(mut vcpu_box) = kalloc::Box::try_pin_init(init) else {
            return Err(Status::NO_MEMORY);
        };
        {
            let el2_state = &mut vcpu_box.as_mut().project().el2_state.get_mut().0;
            el2_state.guest_state.system_state.elr_el2 = entry as u64;
            el2_state.guest_state.system_state.spsr_el2 = SPSR_DAIF | SPSR_EL1H;
            el2_state.guest_state.vmpidr_el2 = vmpidr_of(vpid);
            el2_state.ich_state.num_aprs = num_aprs(num_pres);
            el2_state.ich_state.num_lrs = num_lrs;
            el2_state.ich_state.vmcr.0 = gic_default_gich_vmcr();
            el2_state.ich_state.elrsr = 1u64.unbounded_shl(u32::from(num_lrs)).wrapping_sub(1);
        }
        vpid_cleanup.cancel();
        // SAFETY: Only the pointer to the VCPU moves, not the VCPU, and the `UniquePtr` is pinned
        // again below. `Recyclable for Vcpu` frees the VCPU as a `kalloc::Box`.
        let vcpu = unsafe {
            UniquePtr::from_raw(
                kalloc::Box::into_raw_with_allocator(Pin::into_inner_unchecked(vcpu_box)).0,
            )
        };
        let vcpu_cb_ptr = VcpuCallbackPtr(UniquePtr::as_ptr(&vcpu));
        // SAFETY: `UniquePtr` never moves its pointee, and the VCPU was pinned above. Wrapping it
        // in `Pin<UniquePtr<Self>>` ensures `Vcpu::recycle` runs on drop.
        let vcpu = unsafe { Pin::new_unchecked(vcpu) };

        let migrate_fn = MigrateFn::new(move |thread: &Thread, stage: MigrateStage| {
            let vcpu_ptr = vcpu_cb_ptr;
            // SAFETY: `vcpu_ptr.0` was obtained from `UniquePtr::as_ptr` on the `kalloc::Box`
            // allocation in `Vcpu::create`, so it is non-null, properly aligned for `Vcpu`, and
            // points to the start of a live, initialized, pinned `Vcpu`. By `Vcpu::create`'s
            // fourth precondition, either `thread` is detached or `Vcpu` is dropped before
            // `thread` exits, and `Vcpu::teardown_shared` clears `thread`'s migrate callback under
            // `Thread::get_list_lock()` and `thread`'s lock before `Vcpu::recycle` calls
            // `kalloc::Box::from_non_null` (which, given `Vcpu::create`'s second precondition
            // forbidding `&mut Vcpu` via `Pin::as_mut()` / `DerefMut` until `Vcpu::recycle`, is
            // the only code that forms `&mut Vcpu`). `Self::migrate` projects only `thread` and
            // `last_cpu` without forming `&Vcpu`, staying byte-disjoint from any live `&mut`
            // borrows of `hcr` or `el2_state` on the VCPU thread (sound under both Stacked Borrows
            // and Tree Borrows). `Thread` invokes its migrate callback for the bound `thread`
            // (`(*vcpu_ptr.0).thread`, with `MigrateStage::Exiting` clearing it while
            // `Thread::Exit` holds `Thread::get_list_lock()`) with an active
            // `ChainLockTransaction`, `thread.lock()` continuously held exclusively, and
            // `Thread::get_list_lock()` held with interrupts disabled for `MigrateStage::Exiting`.
            unsafe {
                Self::migrate(vcpu_ptr.0, thread, stage);
            }
        });

        let old_migrate = {
            ksync::lock!(
                let mut list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>()
            );
            // SAFETY: `thread_ptr` is the live current thread, and `list_guard` keeps interrupts
            // disabled so no context switch or migration can race while `thread` is live.
            let thread = unsafe { &*thread_ptr };
            single_chain_lock_guard_owned!(
                thread_guard,
                thread,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Vcpu::Create")
            );
            let mut proof = thread_guard.proof();
            let last_cpu = proof.scheduler_state().last_cpu();
            // SAFETY: `proof` proves `thread`'s lock is held exclusively.
            unsafe {
                *vcpu.last_cpu.get_mut(proof.token_mut()) = last_cpu;
            }
            thread.set_vcpu(true);
            // SAFETY: By `Vcpu::create`'s safety contract, we are running after thread
            // initialization (`thread_lists_init` has completed) with no scheduler `queue_lock_`
            // held, and `thread` is the live current thread (not erased from thread lists).
            unsafe {
                proof.set_migrate_fn_locked(Some(migrate_fn), list_guard.as_mut().token_mut())
            }
        };
        drop(old_migrate);

        Ok(vcpu)
    }

    /// Updates `last_cpu` across thread migrations and clears `thread` during
    /// [`MigrateStage::Exiting`].
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and points to the start of a live,
    ///   initialized, pinned [`Vcpu`] that remains live for this call with no conflicting `&mut`
    ///   aliases covering `thread` or `last_cpu`. (Disjoint `&mut` borrows of `hcr` or `el2_state`
    ///   on the VCPU thread are permitted because this function projects only
    ///   `&raw const (*vcpu_ptr).thread` and `&raw const (*vcpu_ptr).last_cpu` without forming
    ///   `&Vcpu`, making it sound under both Stacked Borrows and Tree Borrows.)
    /// - `thread` is the thread of the VCPU (`(*vcpu_ptr).thread`), and the caller is its migrate
    ///   function invoked with an active `ChainLockTransaction` and `thread.lock()` continuously
    ///   held exclusively for the entire call without releasing it or accessing protected state via
    ///   another `ChainLockProof` or guard.
    /// - When `stage` is [`MigrateStage::Exiting`], `Thread::get_list_lock()` is also held with
    ///   interrupts disabled.
    unsafe fn migrate(vcpu_ptr: *const Vcpu, thread: &Thread, stage: MigrateStage) {
        // SAFETY: By `Self::migrate`'s safety contract, `vcpu_ptr` is non-null, properly aligned
        // for `Vcpu`, and points to the start of a live, initialized `Vcpu` with no conflicting
        // `&mut` aliases on `thread` or `last_cpu`; projecting via `&raw const` avoids forming
        // `&Vcpu` over `hcr` and `el2_state`.
        let (vcpu_thread, last_cpu) = unsafe {
            let thread_ptr = &raw const (*vcpu_ptr).thread;
            let last_cpu_ptr = &raw const (*vcpu_ptr).last_cpu;
            (&*thread_ptr, &*last_cpu_ptr)
        };

        // The thread being passed to us must be _our_ thread, and its lock must
        // currently be held (a requirement for calling a Migration function). Assert
        // this to make the lock analysis happy.
        debug_assert!(ptr::eq(thread, vcpu_thread.load(Ordering::Relaxed)));
        // SAFETY: By `Self::migrate`'s safety contract, an active `ChainLockTransaction` is
        // registered on this CPU, and `clt_token` is stack-local and does not outlive that active
        // transaction.
        let clt_token = unsafe { ChainLockTransaction::assert_active() };
        // SAFETY: `ChainLockProof::assume_held` verifies unconditionally that `thread`'s lock is
        // held in `clt_token`, and by `Self::migrate`'s safety contract `thread.lock()` remains
        // continuously held for the entire call without being released or accessed via another
        // `ChainLockProof` or guard.
        let mut proof = unsafe { ChainLockProof::assume_held(thread, &clt_token) };

        match stage {
            MigrateStage::Save => {
                // SAFETY: `last_cpu` is guarded by `vcpu_thread`'s lock, which `proof` proves is
                // held exclusively.
                unsafe {
                    *last_cpu.get_mut(proof.token_mut()) = INVALID_CPU;
                }
            }
            MigrateStage::Restore => {
                // After thread migration, update the `last_cpu` for `Vcpu::interrupt()`.
                // SAFETY: `last_cpu` is guarded by `vcpu_thread`'s lock (`proof`).
                debug_assert!(unsafe { *last_cpu.get(proof.token()) } == INVALID_CPU);
                let new_cpu = proof.scheduler_state().last_cpu();
                // SAFETY: `last_cpu` is guarded by `vcpu_thread`'s lock (`proof`).
                unsafe {
                    *last_cpu.get_mut(proof.token_mut()) = new_cpu;
                }
            }
            MigrateStage::Exiting => {
                // The `thread` is exiting and so we must clear our reference to it.
                // SAFETY: By `Self::migrate`'s safety contract, `Thread::get_list_lock()` is held
                // across `MigrateStage::Exiting` with interrupts disabled, and no conflicting
                // borrows of the list lock exist (the returned token is dropped immediately).
                let _ = unsafe { Thread::get_list_lock().assert_held() };
                vcpu_thread.store(ptr::null_mut(), Ordering::Relaxed);
            }
        }
    }

    /// See the comment in `arch/x86/hypervisor/common/vcpu_common.rs`
    /// (`VcpuCommon::thread_is_our_thread`) for why it is OK to use a relaxed atomic load here.
    #[inline]
    fn thread_is_our_thread(&self, thread: *const Thread) -> bool {
        !thread.is_null() && core::ptr::eq(thread, self.thread.load(Ordering::Relaxed))
    }

    /// Verifies that `current_thread` is `self.thread` in a normal, non-reentrant thread context,
    /// and claims exclusive access to the VCPU's thread-owned state for the lifetime of the
    /// returned guard.
    #[inline]
    fn enter_our_thread(
        &self,
        current_thread: *const Thread,
    ) -> Result<VcpuInUseGuard<'_>, Status> {
        // Soundness requires checking these conditions in release builds (not just debug builds):
        // `AutoGich::new`, `vmexit_handler`, and non-aliasing access to `el2_state`,
        // `gich_state.lr_tracker`, and `hcr` require a blockable thread context with interrupts
        // enabled, no `AutoPreemptDisabler` / `AutoEagerReschedDisabler` active
        // (`preempt_disable_count() == 0 && eager_resched_disable_count() == 0`, while still
        // permitting a thread timeslice extension), no spinlocks held, and no active
        // `ChainLockTransaction` (which is already implied by `!ints_disabled()`).
        assert!(
            !ints_disabled()
                && !blocking_disallowed()
                && preempt_disable_count() == 0
                && eager_resched_disable_count() == 0
                && num_spinlocks_held() == 0
        );
        if !self.thread_is_our_thread(current_thread) {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        // Synchronizes with `VcpuInUseGuard::drop`'s `Ordering::Release` store before accessing
        // `el2_state`, `hcr`, or `gich_state.lr_tracker`; `Ordering::Relaxed` suffices on failure
        // because no guarded state is accessed on the error path.
        if self.in_use.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err()
        {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        Ok(VcpuInUseGuard(self, PhantomData))
    }

    fn interrupt_cpu(&self) {
        // Enter the global thread list lock, allowing us to see if our thread still exists.
        ksync::lock!(let _guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>());
        let thread_ptr = self.thread.load(Ordering::Relaxed);
        if !thread_ptr.is_null() {
            // If our thread is still around, grab its lock to prevent our `last_cpu`
            // bookkeeping from changing.
            //
            // TODO(johngro): Do we need any of this? Can we just use the Thread's
            // last_cpu member instead?
            // SAFETY: `thread_ptr` is non-null, properly aligned, and initialized from a live
            // `Thread` in `Vcpu::create`; holding `Thread::get_list_lock()` prevents the thread
            // from exiting while we inspect it, and no `&mut Thread` aliases exist.
            let thread = unsafe { &*thread_ptr };
            single_chain_lock_guard_owned!(
                thread_guard,
                thread,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Vcpu::InterruptCpu")
            );
            let proof = thread_guard.proof();

            // If the VCPU thread is still running, and we have a valid `last_cpu`, send
            // the thread's CPU an IPI.
            // SAFETY: `self.last_cpu` is guarded by `self.thread`'s lock (`proof`).
            let last_cpu = unsafe { *self.last_cpu.get(proof.token()) };
            if proof.state() == ThreadStateKind::Running && last_cpu != INVALID_CPU {
                mp_interrupt(MpIpiTarget::Mask, cpu_num_to_mask(last_cpu));
            }
        }
    }

    /// Enters the guest, returning once the guest traps, faults, or is kicked.
    ///
    /// # Panics
    ///
    /// Panics if called with interrupts, blocking, preemption, or eager rescheduling disabled, or
    /// while holding any spinlock.
    pub fn enter(&self, packet: &mut zx_port_packet_t) -> Result<(), Status> {
        let current_thread_ptr = current_get();
        let _in_use = self.enter_our_thread(current_thread_ptr)?;

        let gpa = self.guest().address_space();
        let traps = self.guest().traps();
        let arch_aspace = gpa.arch_aspace();
        let vttbr = arm64_vttbr(arch_aspace.arch_asid(), arch_aspace.arch_table_phys().0 as u64);
        // `self.el2_state` is stored inline inside this wired, kernel-heap-resident `Vcpu`,
        // initialized in `Vcpu::create`, and `MAX_CACHE_LINE`-aligned. We keep raw pointers to
        // `el2_state` and `ich_state` (and re-project `guest_state` from `el2_state` inside the
        // loop) so no Rust reference aliases assembly mutations across `arm64_el2_enter`.
        let el2_state = self.el2_state_ptr();
        // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is non-null,
        // `MAX_CACHE_LINE`-aligned (`>= align_of::<El2State>()`), and points to `self.el2_state`'s
        // live, initialized `El2State` (`size_of::<El2State>()` bytes within `self`'s single
        // allocation) with `UnsafeCell` read/write provenance valid for `&self`, so
        // `&raw mut (*el2_state).ich_state` lies in bounds without address-space wraparound.
        let ich_state = NonNull::new(unsafe { &raw mut (*el2_state).ich_state })
            .expect("ich_state pointer within inline El2State must be non-null");

        let mut status;
        loop {
            // If the thread was killed or suspended, then we should exit with an error.
            // SAFETY: `current_thread_ptr` is the live current thread, and this temporary `&Thread`
            // is dropped before `AutoGich::drop` or `vmexit_handler` can block, reschedule, or
            // migrate `current_thread_ptr`.
            if let Err(err) = unsafe { &*current_thread_ptr }.check_kill_or_suspend_signal() {
                core::hint::cold_path();
                return Err(err);
            }
            // Drain any deferred deletions queued before entry or during a prior `vmexit_handler`
            // iteration before re-entering the guest indefinitely or blocking in `handle_wfi`.
            lockdep::assert_no_locks_held();
            // SAFETY: `enter_our_thread` verified an initialized `Thread` in blockable thread
            // context (`!blocking_disallowed()`) with interrupts enabled and no spinlocks or
            // `ChainLockTransaction` held (and any prior iteration's `_auto_gich` has dropped);
            // `lockdep::assert_no_locks_held()` above checks no lockdep-tracked locks are held
            // (when lockdep is enabled), and `Vcpu::enter` is a top-level guest-entry loop called
            // without locks conflicting with queued destructors; any active `DeferredDeleteScope`
            // has no aliasing Rust references (the temporary `&Thread` above has already ended).
            unsafe { drain_current() };

            // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` points
            // to `self.el2_state`'s live, initialized, `MAX_CACHE_LINE`-aligned `El2State` with
            // `UnsafeCell` provenance valid for `&self`. `_in_use` guarantees non-reentrant
            // execution on `self.thread` with exclusive access, so `guest_state` is a valid,
            // 16-byte-aligned `GuestState` with no conflicting mutable borrow.
            timer_maybe_interrupt(unsafe { &(*el2_state).guest_state }, &self.gich_state);
            // SAFETY: `ich_state` was projected from `el2_state` (satisfying
            // `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`), and `_in_use` guarantees
            // non-reentrant execution on `self.thread` with exclusive access to the valid,
            // 8-byte-aligned `IchState`.
            let ich_state_ref = unsafe { &mut *ich_state.as_ptr() };
            // SAFETY: `_in_use` (`Acquire` paired with prior `Release` in `VcpuInUseGuard::drop`)
            // enforces exclusive, non-concurrent `happens-before`-ordered access to
            // `GichState::lr_tracker`.
            unsafe { gich_maybe_interrupt(&self.gich_state, ich_state_ref) };
            {
                // SAFETY: `self.guest` was created via `Guest::create` (whose `# Safety-usable
                // invariant` guarantees EL2 with `FEAT_VHE` and a registered GIC hardware interface
                // via `arm_gic_hw_interface_register`; on GICv3, `gicv3_hw_interface_register` and
                // `zircon/kernel/lib/arch/arm64/drop-el.S` ensure `ICH_VTR_EL2` and
                // `ICC_SRE_EL2.SRE == 1`, and on GICv2 `GICH` is mapped), remaining valid until
                // `_auto_gich` drops; `!ints_disabled() && !blocking_disallowed()` was verified in
                // `enter_our_thread` and is preserved while `_auto_gich` is live; `ich_state` is
                // aligned and valid without conflicting borrows; and `Vcpu::el2_state`'s invariant
                // (with symmetric `ICH_VTR_EL2` / `GICH_VTR` capabilities) keeps `num_aprs` and
                // `num_lrs` unchanged and within every CPU's hardware limits from entry through
                // drop.
                let _auto_gich = unsafe { AutoGich::new(ich_state, self.gich_state.pending()) };

                // We check whether a kick was requested before entering the guest so that:
                // 1. When we enter the syscall, we can return immediately without entering
                //    the guest.
                // 2. If we have already exited the guest to handle a packet, it allows us
                //    to return and gives user-space a chance to handle that packet, without
                //    the request to kick interfering with the packet in-flight.
                //
                // We also do this after we have disabled interrupts, so if an interrupt was
                // fired before we disabled interrupts, we have the opportunity to check
                // whether a kick was requested, but the interrupt was lost. If an interrupt
                // is fired after we have disabled interrupts, when we enter the guest we
                // will exit due to the interrupt, and run this check again.
                if self.kicked.swap(false, Ordering::SeqCst) {
                    core::hint::cold_path();
                    return Err(Status::CANCELED);
                }

                ktrace_vcpu_enter();

                guest_stats_inc!(vm_entries);
                // SAFETY: `_in_use` guarantees exclusive access to `self.hcr` on `self.thread`,
                // and `UnsafeCell::get()` returns a valid, aligned pointer.
                let hcr = unsafe { *self.hcr.get() };
                // SAFETY: `self.guest` was created via `Guest::create` (whose `# Safety-usable
                // invariant` guarantees `El2CpuState` is active with `VTCR_EL2` configured and
                // EL2 with `FEAT_VHE`), we are in the normal Zircon EL2h kernel environment
                // with interrupts and preemption disabled via `_auto_gich` (so `TPIDR_EL1` points
                // to the live current thread's wired `arch_thread`, and no context switch or
                // debugger access can concurrently touch `current_thread->arch.fpstate`), `vttbr`
                // is valid for the live `guest`, `hcr` starts at `INITIAL_HCR` and preserves
                // `HCR_EL2.{E2H,TGE,RW,VM}` across `vmexit_handler` (per `vmexit_handler`'s
                // safety postconditions), `spsr_el2` encodes a valid lower AArch64 exception
                // level (`EL0t`, `EL1t`, or `EL1h`, initialized in `Vcpu::create` and preserved
                // by `Vcpu::write_state`, `el2.S`, and `vmexit_handler`), and by
                // `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is non-null,
                // `MAX_CACHE_LINE`-aligned (`>= align_of::<El2State>()`), and points to the live,
                // initialized, wired kernel-heap `El2State` (`size_of::<El2State>()` bytes with
                // `UnsafeCell` read/write provenance valid for `&self`), accessed exclusively
                // under `_in_use` with no live Rust references.
                status = unsafe { arm64_el2_enter(vttbr, el2_state, hcr) };
                guest_stats_inc!(vm_exits);
            }
            // SAFETY: `_auto_gich` has dropped and synced `ich_state`, and `_in_use` guarantees
            // exclusive access to the valid, aligned `IchState` on `self.thread`.
            let ich_state_ref = unsafe { ich_state.as_ref() };
            // SAFETY: `_in_use` guarantees exclusive `happens-before`-ordered access to
            // list-register tracking on `self.thread`.
            unsafe {
                self.gich_state.track_all_list_registers(ich_state_ref);
            }
            // Re-project `guest_state` from `el2_state` after `arm64_el2_enter` returns so its
            // provenance is fresh after assembly writes through `el2_state`, and materialize it
            // once for the remainder of this loop iteration (no `arm64_el2_enter` or `AutoGich`
            // runs until the next iteration).
            // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is
            // non-null, `MAX_CACHE_LINE`-aligned, and points to `self.el2_state`'s live,
            // initialized `El2State` with `UnsafeCell` read/write provenance valid for `&self`.
            // `_in_use` guarantees exclusive access on `self.thread`, `(*el2_state).guest_state`
            // projects a non-null, `align_of::<GuestState>()` (16-byte) aligned place with fresh
            // provenance, and `guest_state` is disjoint from `ich_state_ref` (`&IchState`) with no
            // other live Rust references.
            let guest_state = unsafe { &mut (*el2_state).guest_state };
            match status {
                Err(Status::NEXT) => {
                    // We received a physical interrupt. Continue execution of the guest.
                    ktrace_vcpu_exit(
                        vmexit_interrupt_ktrace_meta(ich_state_ref.misr.0),
                        guest_state.system_state.elr_el2,
                    );
                    guest_stats_inc!(arch.interrupts);
                    status = Ok(());
                }
                Ok(()) => {
                    // SAFETY: `_in_use` guarantees exclusive access to `self.hcr` on `self.thread`,
                    // and `UnsafeCell::get()` returns a valid, aligned pointer.
                    let hcr = unsafe { &mut *self.hcr.get() };
                    // SAFETY: `self.gich_state` remains live and pinned with non-concurrent
                    // `happens-before`-ordered list-register tracking access under `_in_use`, and
                    // `enter_our_thread` verified a blockable thread context (`!ints_disabled()`,
                    // `!blocking_disallowed()`, `preempt_disable_count() == 0 &&
                    // eager_resched_disable_count() == 0`, `num_spinlocks_held() == 0`, no active
                    // `ChainLockTransaction`), which dropping `_auto_gich` restored.
                    status = unsafe {
                        vmexit_handler(hcr, guest_state, &self.gich_state, gpa, traps, packet)
                    };
                }
                Err(err) => {
                    core::hint::cold_path();
                    log_vcpu_enter_failure(err, guest_state.system_state.elr_el2);
                }
            }

            if status.is_err() {
                core::hint::cold_path();
                break;
            }
        }
        if status == Err(Status::NEXT) { Ok(()) } else { status }
    }

    /// Kicks the VCPU out of the guest, causing a pending or future `enter` to return.
    pub fn kick(&self) {
        self.kicked.store(true, Ordering::SeqCst);
        // Cancel any pending or upcoming wait-for-interrupts.
        self.gich_state.cancel();
        self.interrupt_cpu();
    }

    /// Raises an interrupt on the VCPU.
    pub fn interrupt(&self, vector: u32) -> Result<(), Status> {
        let result = self.gich_state.interrupt(vector);
        if result.is_ok() {
            self.interrupt_cpu();
        }
        result
    }

    /// Reads the VCPU's register state.
    ///
    /// # Panics
    ///
    /// Panics if called with interrupts, blocking, preemption, or eager rescheduling disabled, or
    /// while holding any spinlock.
    #[inline]
    pub fn read_state(&self) -> Result<zx_vcpu_state_t, Status> {
        let _in_use = self.enter_our_thread(current_get())?;

        // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, the returned pointer is
        // non-null, `MAX_CACHE_LINE`-aligned (`>= align_of::<El2State>()`), and points to
        // `self.el2_state`'s live, initialized `El2State` with `UnsafeCell` provenance valid for
        // `&self`. `_in_use` guarantees non-reentrant execution on `self.thread`, so no concurrent
        // call can execute `enter`, `read_state`, or `write_state`, giving shared access to
        // `guest_state`.
        let guest_state = unsafe { &(*self.el2_state_ptr()).guest_state };
        let mut state = zx_vcpu_state_t::default();
        state.x = guest_state.x;
        state.sp = guest_state.system_state.sp_el1;
        state.cpsr = (guest_state.system_state.spsr_el2 & SPSR_NZCV) as u32;
        Ok(state)
    }

    /// Writes the VCPU's register state.
    ///
    /// # Panics
    ///
    /// Panics if called with interrupts, blocking, preemption, or eager rescheduling disabled, or
    /// while holding any spinlock.
    #[inline]
    pub fn write_state(&self, state: &zx_vcpu_state_t) -> Result<(), Status> {
        let _in_use = self.enter_our_thread(current_get())?;

        // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, the returned pointer is
        // non-null, `MAX_CACHE_LINE`-aligned (`>= align_of::<El2State>()`), and points to
        // `self.el2_state`'s live, initialized `El2State` with `UnsafeCell` read/write provenance
        // valid for `&self`. `_in_use` guarantees non-reentrant execution on `self.thread`, so no
        // concurrent call can execute `enter`, `read_state`, or `write_state`, giving exclusive
        // access to `guest_state`.
        let guest_state = unsafe { &mut (*self.el2_state_ptr()).guest_state };
        guest_state.x = state.x;
        guest_state.system_state.sp_el1 = state.sp;
        guest_state.system_state.spsr_el2 =
            (guest_state.system_state.spsr_el2 & !SPSR_NZCV) | (u64::from(state.cpsr) & SPSR_NZCV);
        Ok(())
    }

    /// Writes the VCPU's pending I/O state (unsupported on ARM64).
    pub fn write_io_state(&self, _io_state: &zx_vcpu_io_t) -> Result<(), Status> {
        Err(Status::INVALID_ARGS)
    }

    /// Returns information about the VCPU.
    pub fn get_info(&self) -> zx_info_vcpu_t {
        if self.kicked.load(Ordering::SeqCst) {
            zx_info_vcpu_t { flags: ZX_INFO_VCPU_FLAG_KICKED }
        } else {
            zx_info_vcpu_t::default()
        }
    }
}

/// Unit tests for ARM64 hypervisor `Vcpu`, `GichState`, and GICH list-register helpers.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_hypervisor_vcpu")]
mod tests {
    use core::ffi::c_void;
    use libarch::arm64::{
        CNTHCTL_EL2_VHE, CounterTimerHypervisorControlRegisterVhe, ExceptionClass,
        ExceptionSyndromeRegister, VBAR_EL1, VectorBaseAddressRegister, isb,
    };
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_ne, expect_ok, expect_true,
        unwrap_ok, unwrap_some,
    };

    use super::super::el2_state::GS_NUM_REGS;
    use crate::arch_rs::arm64::arch::{
        arm64_el1_exception, arm64_el1_exception_smccc11_workaround,
    };
    use crate::hypervisor::hypervisor_unittest::{MMU_FLAGS, commit_vmo, create_vmo};
    use crate::kernel::thread::{DEFAULT_PRIORITY, create_with_priority};
    use crate::platform_rs::timer::InstantMono;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_address_region::flag as vmar_flag;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;

    /// Verifies `vmpidr_of`, `num_aprs`, and `vmexit_interrupt_ktrace_meta` invariants.
    #[test]
    fn helpers_vmpidr_aprs_and_ktrace_meta() {
        expect_eq!(vmpidr_of(0), 1 << 31);
        expect_eq!(vmpidr_of(7), (1 << 31) | 7);
        expect_eq!(vmpidr_of(u16::MAX), (1 << 31) | 0xffff);

        expect_eq!(num_aprs(5), 1);
        expect_eq!(num_aprs(6), 2);
        expect_eq!(num_aprs(7), 4);

        expect_eq!(vmexit_interrupt_ktrace_meta(0), VcpuExit::PhysicalInterrupt);
        expect_eq!(
            vmexit_interrupt_ktrace_meta(GICH_MISR_U),
            VcpuExit::UnderflowMaintenanceInterrupt
        );
    }

    /// Verifies `GichState` list-register bitmap tracking invariants.
    #[test]
    fn gich_state_lr_tracking() {
        stack_pin_init!(let gich_state = GichState::init());
        let uninit_ich = unwrap_ok!(kalloc::Box::<IchState>::try_new_zeroed());
        // SAFETY: `IchState` implements `Zeroable`, so zeroed bytes are a valid `IchState`.
        let mut ich_state = unsafe { uninit_ich.assume_init() };

        // SAFETY: Single-threaded access to stack-pinned `gich_state` in this test, with no
        // concurrent mutations to list-register tracking.
        expect_false!(unsafe { gich_state.is_using_list_register() });
        // SAFETY: Single-threaded access to stack-pinned `gich_state` in this test.
        expect_false!(unsafe { gich_state.in_list_register(27) });

        ich_state.num_lrs = 6;
        // Mark LRs 0, 1, 2, 4, and 5 occupied (bits clear in `elrsr`), LR 3 empty, spanning
        // `LrTracker` words 0..4 plus an out-of-range vector (`>= NUM_INTERRUPTS`).
        ich_state.elrsr = !0b11_0111u64;
        ich_state.lr[0] = gic_get_lr_from_vector(0, InterruptState::Pending, 27);
        ich_state.lr[1] = gic_get_lr_from_vector(0x10, InterruptState::Active, 64);
        ich_state.lr[2] = gic_get_lr_from_vector(0x10, InterruptState::Pending, 128);
        ich_state.lr[4] = gic_get_lr_from_vector(0x10, InterruptState::Active, 255);
        ich_state.lr[5] =
            gic_get_lr_from_vector(0x10, InterruptState::Pending, NUM_INTERRUPTS as u32);
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };

        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.is_using_list_register() });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(27) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(64) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(128) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(255) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(25) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(NUM_INTERRUPTS as u32) });

        // Mark all LRs empty and verify `track_all_list_registers` clears the bitmap.
        ich_state.elrsr = 0b11_1111;
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.is_using_list_register() });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(27) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(64) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(128) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_false!(unsafe { gich_state.in_list_register(255) });
    }

    /// Verifies `gich_maybe_interrupt` priority assignment and duplicate/active LR handling.
    #[test]
    fn gich_maybe_interrupt_populates_and_merges_lrs() {
        stack_pin_init!(let gich_state = GichState::init());
        let uninit_ich = unwrap_ok!(kalloc::Box::<IchState>::try_new_zeroed());
        // SAFETY: `IchState` implements `Zeroable`, so zeroed bytes are a valid `IchState`.
        let mut ich_state = unsafe { uninit_ich.assume_init() };
        ich_state.num_lrs = 4;
        ich_state.elrsr = 0b1111;

        // Track PPI 27 (< GIC_BASE_SPI -> prio 0) and SPI 32 (>= GIC_BASE_SPI -> prio 0x10).
        expect_ok!(gich_state.interrupt_tracker.track(27));
        expect_ok!(gich_state.interrupt_tracker.track(32));

        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_maybe_interrupt(&gich_state, &mut ich_state) };
        expect_false!(gich_state.pending());
        expect_eq!(ich_state.lr[0], gic_get_lr_from_vector(0, InterruptState::Pending, 27));
        expect_eq!(ich_state.lr[1], gic_get_lr_from_vector(0x10, InterruptState::Pending, 32));
        // SAFETY: Single-threaded test access after `gich_maybe_interrupt`.
        expect_true!(unsafe { gich_state.in_list_register(27) });
        // SAFETY: Single-threaded test access after `gich_maybe_interrupt`.
        expect_true!(unsafe { gich_state.in_list_register(32) });

        // If vector 27 is already Pending in LR 0, re-queuing 27 must be skipped rather than
        // consuming another free LR.
        ich_state.elrsr = 0b1110;
        ich_state.lr[1] = 0;
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };
        expect_ok!(gich_state.interrupt_tracker.track(27));
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_maybe_interrupt(&gich_state, &mut ich_state) };
        expect_eq!(ich_state.lr[0], gic_get_lr_from_vector(0, InterruptState::Pending, 27));
        expect_eq!(ich_state.lr[1], 0);

        // If vector 40 is Active in LR 2, re-queuing 40 must upgrade LR 2 in place to
        // `PendingAndActive` without touching free LR 0.
        ich_state.lr = [0; IS_MAX_LRS];
        ich_state.elrsr = 0b1011;
        ich_state.lr[2] = gic_get_lr_from_vector(0x10, InterruptState::Active, 40);
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };
        expect_ok!(gich_state.interrupt_tracker.track(40));
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_maybe_interrupt(&gich_state, &mut ich_state) };
        expect_eq!(ich_state.lr[0], 0);
        expect_eq!(
            ich_state.lr[2],
            gic_get_lr_from_vector(0x10, InterruptState::PendingAndActive, 40)
        );

        // Verify high list register indices (`lr_index >= 32`) use 64-bit `elrsr` bitmasks across
        // multiple iterations.
        ich_state.num_lrs = IS_MAX_LRS as u8;
        ich_state.lr = [0; IS_MAX_LRS];
        ich_state.elrsr = (1u64 << 40) | (1u64 << 41);
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };
        expect_ok!(gich_state.interrupt_tracker.track(50));
        expect_ok!(gich_state.interrupt_tracker.track(51));
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_maybe_interrupt(&gich_state, &mut ich_state) };
        expect_eq!(ich_state.lr[40], gic_get_lr_from_vector(0x10, InterruptState::Pending, 50));
        expect_eq!(ich_state.lr[41], gic_get_lr_from_vector(0x10, InterruptState::Pending, 51));
        // SAFETY: Single-threaded test access after `gich_maybe_interrupt`.
        expect_true!(unsafe { gich_state.in_list_register(50) });
        // SAFETY: Single-threaded test access after `gich_maybe_interrupt`.
        expect_true!(unsafe { gich_state.in_list_register(51) });
        ich_state.elrsr = !((1u64 << 40) | (1u64 << 41));
        // SAFETY: `gich_state` is stack-local to this single-threaded test with exclusive,
        // non-concurrent access to list-register tracking.
        unsafe { gich_state.track_all_list_registers(&ich_state) };
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(50) });
        // SAFETY: Single-threaded test access after `track_all_list_registers`.
        expect_true!(unsafe { gich_state.in_list_register(51) });
    }

    /// Verifies `Vcpu` creation error checks, state read/write masking, kick/info, and teardown.
    #[test]
    fn vcpu_create_state_and_info() {
        let guest = match Guest::create() {
            Err(Status::NOT_SUPPORTED) => return true,
            guest => unwrap_ok!(guest, "Failed to create Guest"),
        };

        // Entry address at or past `gpa.size()` must fail with `INVALID_ARGS`.
        // SAFETY: `guest` was created via `Guest::create` with no conflicting `&mut Guest`
        // references and outlives the call (and any temporary `Pin<UniquePtr<Vcpu>>` if `Ok` were
        // returned would drop immediately without forming `&mut Vcpu` before `guest` and before
        // this test thread exits); `thread::init_early()` / `thread_lists_init()` completed during
        // early boot before kernel unit tests run, and this test runs in a normal running kernel
        // thread context (`!ints_disabled()`, `!blocking_disallowed()`, and no spinlocks or active
        // `ChainLockTransaction`).
        expect_err!(
            unsafe { Vcpu::create(&guest, guest.address_space().size()) },
            Status::INVALID_ARGS
        );

        {
            // SAFETY: `guest` was created via `Guest::create` with no conflicting `&mut Guest`
            // references, no `&mut Vcpu` reference is created while `vcpu` is alive until
            // `Vcpu::recycle` at the end of this inner block, and `vcpu` is dropped before `guest`
            // and before this bound test thread exits; `thread::init_early()` /
            // `thread_lists_init()` completed during early boot before kernel unit tests run, and
            // this test runs in a normal running kernel thread context (`!ints_disabled()`,
            // `!blocking_disallowed()`, and no spinlocks or active `ChainLockTransaction`).
            let vcpu = unwrap_ok!(unsafe { Vcpu::create(&guest, 0) }, "Failed to create Vcpu");

            // Creating a second VCPU on the same thread must fail with `BAD_STATE`.
            // SAFETY: `guest` was created via `Guest::create` with no conflicting `&mut Guest`
            // references and outlives the call (and any temporary `Pin<UniquePtr<Vcpu>>` if `Ok`
            // were returned would drop immediately without forming `&mut Vcpu` before `guest` and
            // before this test thread exits); `thread::init_early()` / `thread_lists_init()`
            // completed during early boot before kernel unit tests run, and this test runs in a
            // normal running kernel thread context (`!ints_disabled()`, `!blocking_disallowed()`,
            // and no spinlocks or active `ChainLockTransaction`).
            expect_err!(unsafe { Vcpu::create(&guest, 0) }, Status::BAD_STATE);

            // I/O port state is unsupported on ARM64.
            expect_err!(vcpu.write_io_state(&zx_vcpu_io_t::default()), Status::INVALID_ARGS);

            // `interrupt` accepts valid vectors and rejects out-of-range vectors.
            expect_ok!(vcpu.interrupt(32));
            expect_err!(vcpu.interrupt(NUM_INTERRUPTS as u32), Status::OUT_OF_RANGE);

            // `get_info` reflects `kick`, and pre-kicked `enter` returns `CANCELED` and clears the
            // kicked flag without entering the guest.
            expect_eq!(vcpu.get_info().flags, 0);
            vcpu.kick();
            expect_eq!(vcpu.get_info().flags, ZX_INFO_VCPU_FLAG_KICKED);
            let mut packet = zx_port_packet_t::default();
            expect_err!(vcpu.enter(&mut packet), Status::CANCELED);
            expect_eq!(vcpu.get_info().flags, 0);
            // Pre-kicked `enter` still populates LRs in `gich_maybe_interrupt` and loads/unloads
            // GICH, so queued vector `32` is now tracked in an LR.
            // SAFETY: Single-threaded sequential test execution on `vcpu`'s bound thread after
            // `vcpu.enter` returned (ordered by `Release`/`Acquire` on `in_use`).
            expect_true!(unsafe { vcpu.gich_state.is_using_list_register() });
            // SAFETY: Single-threaded sequential test execution on `vcpu`'s bound thread after
            // `vcpu.enter` returned.
            expect_true!(unsafe { vcpu.gich_state.in_list_register(32) });

            // Re-entrant `enter`, `read_state`, or `write_state` on the bound thread while
            // `VcpuInUseGuard` is held must fail with `BAD_STATE`.
            {
                let _reentrancy_guard = unwrap_ok!(vcpu.enter_our_thread(current_get()));
                let mut reentrant_packet = zx_port_packet_t::default();
                expect_err!(vcpu.enter(&mut reentrant_packet), Status::BAD_STATE);
                expect_err!(vcpu.read_state(), Status::BAD_STATE);
                expect_err!(vcpu.write_state(&zx_vcpu_state_t::default()), Status::BAD_STATE);
            }

            // Verify initial register state and NZCV masking on `write_state` / `read_state`.
            let initial = unwrap_ok!(vcpu.read_state());
            expect_true!(initial.x == [0; GS_NUM_REGS]);
            expect_eq!(initial.sp, 0);
            expect_eq!(initial.cpsr, 0);

            let mut written = zx_vcpu_state_t::default();
            for (i, reg) in written.x.iter_mut().enumerate() {
                *reg = 0x1000 + (i as u64);
            }
            written.sp = 0xdead_beef_cafe_0000;
            // Include low non-NZCV bits (`0x0fff`) that `write_state` must mask out.
            written.cpsr = 0xa000_0fff;
            expect_ok!(vcpu.write_state(&written));

            let read_back = unwrap_ok!(vcpu.read_state());
            expect_true!(read_back.x == written.x);
            expect_eq!(read_back.sp, written.sp);
            expect_eq!(read_back.cpsr, 0xa000_0000);
            // Inline `El2State` must be `MAX_CACHE_LINE`-aligned on the kernel heap (exceeding the
            // 16-byte alignment required by `ldp`/`stp q0, q1` in `el2.S`).
            expect_true!(vcpu.el2_state_ptr().addr().is_multiple_of(MAX_CACHE_LINE));
            // Internal EL1h + DAIF mode bits in `spsr_el2` must remain intact.
            // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, the returned pointer
            // is non-null, `MAX_CACHE_LINE`-aligned, and points to `vcpu.el2_state`'s live,
            // initialized `El2State` with `UnsafeCell` provenance valid for `&vcpu`; this test
            // executes sequentially on `vcpu`'s bound thread with no concurrent mutable borrow of
            // `vcpu.el2_state`.
            let spsr_el2 = unsafe { (*vcpu.el2_state_ptr()).guest_state.system_state.spsr_el2 };
            expect_eq!(spsr_el2, 0xa000_0000 | SPSR_DAIF | SPSR_EL1H);

            // Calling `enter`, `read_state`, or `write_state` from another thread must return
            // `BAD_STATE`.
            extern "C" fn other_thread_check(arg: *mut c_void) -> i32 {
                // SAFETY: `arg` was obtained from `UniquePtr::as_ptr` on `vcpu`, so it is non-null,
                // properly aligned for `Vcpu`, and points to a live, initialized `Vcpu` with no
                // conflicting `&mut Vcpu` or drop until `worker.join` completes.
                let vcpu = unsafe { &*arg.cast::<Vcpu>() };
                let mut packet = zx_port_packet_t::default();
                if vcpu.enter(&mut packet) != Err(Status::BAD_STATE) {
                    return Status::INTERNAL.into_raw();
                }
                if vcpu.read_state() != Err(Status::BAD_STATE) {
                    return Status::INTERNAL.into_raw();
                }
                if vcpu.write_state(&zx_vcpu_state_t::default()) != Err(Status::BAD_STATE) {
                    return Status::INTERNAL.into_raw();
                }
                0
            }

            // SAFETY: `Pin<UniquePtr<Vcpu>>` is `#[repr(transparent)]` over `UniquePtr<Vcpu>`, so
            // `core::ptr::from_ref(&vcpu).cast::<UniquePtr<Vcpu>>()` is non-null, properly aligned,
            // and points to the live, initialized `UniquePtr<Vcpu>` inside `vcpu` with no
            // conflicting `&mut UniquePtr<Vcpu>`; `UniquePtr::as_ptr` only reads its stored
            // `NonNull<Vcpu>` without moving it or materializing `&Vcpu`.
            let vcpu_ptr = UniquePtr::as_ptr(unsafe {
                &*core::ptr::from_ref(&vcpu).cast::<UniquePtr<Vcpu>>()
            })
            .cast_mut()
            .cast();
            // SAFETY: `c"vcpu_cross_thread_test".as_ptr()` is a valid static NUL-terminated `CStr`
            // name; `other_thread_check` only borrows `vcpu` via `&Vcpu` and the worker thread is
            // joined below before `vcpu` is dropped (keeping `vcpu` as `Pin<UniquePtr<Vcpu>>`
            // ensures `vcpu` still drops if `create_with_priority` fails); and this test runs in a
            // normal kernel thread context with blocking permitted, `num_spinlocks_held() == 0`,
            // and no active `ChainLockTransaction`.
            let worker = unwrap_ok!(unsafe {
                create_with_priority(
                    c"vcpu_cross_thread_test".as_ptr(),
                    other_thread_check,
                    vcpu_ptr,
                    DEFAULT_PRIORITY,
                )
            });
            // SAFETY: `worker` is a newly created, non-idle, non-detached thread in
            // `ThreadStateKind::Initial` that has not been resumed, joined, or destroyed (with no
            // concurrent start or free), and `num_spinlocks_held() == 0` with no active
            // `ChainLockTransaction`.
            unsafe { worker.resume() };
            // SAFETY: `worker` is valid, non-detached, not yet joined or forgotten (with no
            // concurrent join/detach/forget), and not the current thread; no `&Thread` references
            // to `worker` remain live across `join` and `worker` is consumed here; neither
            // `worker`'s lock nor `Thread::get_list_lock()` is held; blocking is permitted with
            // `num_spinlocks_held() == 0` and no active `ChainLockTransaction`. Panic via `expect`
            // rather than returning early on `Err` so `vcpu` and `guest` cannot be dropped while
            // `worker` might still be dereferencing `arg`.
            let retcode =
                unsafe { worker.join(InstantMono::INFINITE) }.expect("worker.join failed");
            expect_eq!(retcode, 0);
        }

        // Dropping `vcpu` above cleared `thread.vcpu()`, so creating another `Vcpu` on this thread
        // must succeed.
        // SAFETY: `guest` was created via `Guest::create` with no conflicting `&mut Guest`
        // references, no `&mut Vcpu` reference is created while `vcpu2` is alive until
        // `Vcpu::recycle`, and `vcpu2` is dropped immediately before `guest` and before this bound
        // test thread exits; `thread::init_early()` / `thread_lists_init()` completed during early
        // boot before kernel unit tests run, and this test runs in a normal running kernel thread
        // context (`!ints_disabled()`, `!blocking_disallowed()`, and no spinlocks or active
        // `ChainLockTransaction`).
        let vcpu2 = unwrap_ok!(unsafe { Vcpu::create(&guest, 0) });
        drop(vcpu2);
    }

    /// Verifies `arm64_el2_enter` preserves host `VBAR_EL2` and `CNTHCTL_EL2` across guest exit.
    #[test]
    fn el2_enter_preserves_host_vbar_and_cnthctl() {
        let guest = match Guest::create() {
            Err(Status::NOT_SUPPORTED) => return true,
            guest => unwrap_ok!(guest, "Failed to create Guest"),
        };

        // Map one page at GPA 0x0 containing `hvc #0` (`0xd4000002`), which synchronously traps
        // from guest EL1 back to host EL2 (`ExceptionClass::Hvc64`) with `ZX_OK`.
        const ENTRY_ADDR: zx_vaddr_t = 0;
        const HVC_0_INSN: [u8; 4] = 0xd400_0002u32.to_ne_bytes();

        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        assert_ok!(commit_vmo(&vmo), "Failed to commit VMO");
        assert_ok!(vmo.write(0, &HVC_0_INSN), "Failed to write guest code to VMO");
        let mapping = unwrap_ok!(guest.root_vmar().create_vm_mapping_no_overwrite(
            ENTRY_ADDR,
            page::SIZE,
            /* align_pow2 */ 0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(vmo),
            /* vmo_offset */ 0,
            MMU_FLAGS,
        ));
        let _scanner_disable = AutoVmScannerDisable::new();
        assert_ok!(mapping.mapping.map_range(0, page::SIZE, true, false));

        // SAFETY: `guest` was created via `Guest::create` with no conflicting `&mut Guest`
        // references, no `&mut Vcpu` reference is created while `vcpu` is alive until
        // `Vcpu::recycle`, and `vcpu` is dropped before `guest` and before this bound test thread
        // exits; `thread::init_early()` / `thread_lists_init()` completed during early boot, and
        // this test runs in a normal kernel thread context (`!ints_disabled()`,
        // `!blocking_disallowed()`, and no spinlocks or active `ChainLockTransaction`).
        let vcpu = match unsafe { Vcpu::create(&guest, ENTRY_ADDR) } {
            Err(Status::NOT_SUPPORTED) => return true,
            vcpu => unwrap_ok!(vcpu, "Failed to create Vcpu"),
        };

        let alt_vbar = VectorBaseAddressRegister::from(
            (&raw const arm64_el1_exception_smccc11_workaround).addr() as u64,
        );
        let default_vbar = (&raw const arm64_el1_exception).addr() as u64;
        expect_ne!(alt_vbar.bits(), default_vbar);

        // Configure a valid host `CNTHCTL_EL2` (`E2H=1`) value that differs from the old
        // hard-coded exit constant (event stream enabled, `EL0PCTEN` cleared).
        let mut expected_cnthctl = CounterTimerHypervisorControlRegisterVhe::from(0);
        expected_cnthctl.set_el0vcten(true).set_evnten(true).set_evnti(7);

        let arch_aspace = guest.address_space().arch_aspace();
        let vttbr = arm64_vttbr(arch_aspace.arch_asid(), arch_aspace.arch_table_phys().0 as u64);
        let el2_state = vcpu.el2_state_ptr();
        // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is non-null,
        // `MAX_CACHE_LINE`-aligned, and points to `vcpu.el2_state`'s live, initialized `El2State`
        // with `UnsafeCell` provenance valid for `&vcpu`.
        let ich_state = unwrap_some!(
            NonNull::new(unsafe { &raw mut (*el2_state).ich_state }),
            "ich_state pointer within inline El2State must be non-null"
        );

        // Retry if a pending host physical interrupt exits with `Status::NEXT` before the guest
        // executes `hvc #0`, dropping `_auto_gich` between attempts so the host services the IRQ.
        const MAX_IRQ_RETRIES: usize = 64;
        let mut final_status = Err(Status::NEXT);
        let mut final_esr_el2 = 0u32;
        for _ in 0..MAX_IRQ_RETRIES {
            let (enter_status, vbar_after, cnthctl_after, esr_el2) = {
                let _in_use = unwrap_ok!(vcpu.enter_our_thread(current_get()));
                // SAFETY: `guest` was created via `Guest::create` (whose `# Safety-usable
                // invariant` guarantees EL2 with `FEAT_VHE` and a registered GIC hardware
                // interface remaining valid until `_auto_gich` drops); `enter_our_thread` verified
                // `!ints_disabled() && !blocking_disallowed()`, and neither interrupts,
                // preemption, nor blocking are re-enabled while `_auto_gich` is live; by
                // `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `ich_state` is properly
                // aligned and points to a valid, initialized `IchState` free of conflicting Rust
                // references while `_auto_gich` is live, with `_in_use` outliving `_auto_gich` to
                // guarantee exclusive write validity when `_auto_gich` drops on this same thread and
                // CPU; and `Vcpu::el2_state`'s field invariant (with symmetric `ICH_VTR_EL2` /
                // `GICH_VTR` capabilities) keeps `num_aprs` and `num_lrs` within hardware limits.
                let _auto_gich = unsafe { AutoGich::new(ich_state, false) };

                // Interrupts and preemption are disabled by `_auto_gich`, so no EL0 thread or host
                // IRQ can execute while the alternate host `VBAR_EL1` (alias of `VBAR_EL2` under
                // `FEAT_VHE`) and `CNTHCTL_EL2` are installed. Restore both unconditionally before
                // dropping `_auto_gich`.
                let orig_vbar = VBAR_EL1.read();
                let orig_cnthctl = CNTHCTL_EL2_VHE.read();
                let _restore_host_sysregs = zr::defer(|| {
                    VBAR_EL1.write(orig_vbar);
                    CNTHCTL_EL2_VHE.write(orig_cnthctl);
                    isb();
                });

                VBAR_EL1.write(alt_vbar);
                CNTHCTL_EL2_VHE.write(expected_cnthctl);
                isb();

                // SAFETY: `guest` was created via `Guest::create` (whose `# Safety-usable
                // invariant` guarantees `El2CpuState` is active with `VTCR_EL2` configured and
                // EL2 with `FEAT_VHE`); we are in the normal Zircon EL2h kernel environment with
                // interrupts and preemption disabled via `_auto_gich` (so `TPIDR_EL1` points to
                // the live current thread's wired `arch_thread` and no context switch or debugger
                // access can concurrently touch `current_thread->arch.fpstate`); `vttbr` and
                // `INITIAL_HCR` are valid for the live `guest`; `spsr_el2` is initialized to
                // `EL1h` by `Vcpu::create` and stays at `EL1h` across any `Status::NEXT` retries
                // because `el2.S` preserves `spsr_el2` and the guest executes only `hvc #0`; and
                // by `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is non-null,
                // `MAX_CACHE_LINE`-aligned (`>= align_of::<El2State>()`), and points to the live,
                // initialized, wired `El2State` (`size_of::<El2State>()` bytes with `UnsafeCell`
                // read/write provenance valid for `&vcpu`), accessed exclusively under `_in_use`
                // with no live Rust references.
                let status = unsafe { arm64_el2_enter(vttbr, el2_state, INITIAL_HCR) };
                let vbar_after = VBAR_EL1.read();
                let cnthctl_after = CNTHCTL_EL2_VHE.read();
                // SAFETY: By `Vcpu::el2_state_ptr`'s `# Safety-usable invariant`, `el2_state` is
                // non-null, `MAX_CACHE_LINE`-aligned, and points to `vcpu.el2_state`'s live,
                // initialized `El2State` with `UnsafeCell` provenance valid for `&vcpu`;
                // `arm64_el2_enter` has returned, `_in_use` guarantees exclusive access on this
                // thread, and `guest_state.esr_el2` is an initialized `u32` field disjoint from
                // `ich_state` while `_auto_gich` is live.
                let esr_el2 = unsafe { (*el2_state).guest_state.esr_el2.0 };
                (status, vbar_after, cnthctl_after, esr_el2)
            };

            expect_eq!(
                vbar_after.bits(),
                alt_vbar.bits(),
                "Expected host VBAR_EL2 to be preserved across guest exit"
            );
            expect_eq!(
                cnthctl_after.bits(),
                expected_cnthctl.bits(),
                "Expected host CNTHCTL_EL2 to be preserved across guest exit"
            );

            final_status = enter_status;
            final_esr_el2 = esr_el2;
            if enter_status != Err(Status::NEXT) {
                break;
            }
        }

        expect_ok!(final_status);
        expect_true!(matches!(
            ExceptionSyndromeRegister::from(u64::from(final_esr_el2)).try_ec(),
            Ok(ExceptionClass::Hvc64)
        ));
    }
}
