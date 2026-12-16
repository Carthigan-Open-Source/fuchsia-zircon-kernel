// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic virtual x2APIC state, timer, IPI, and MSR emulation.

use core::ffi::c_void;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, Ordering};
use debug::dprintf;
use pin_init::{PinInit, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ZX_TIME_INFINITE, zx_gpaddr_t, zx_packet_guest_vcpu_interrupt_t,
    zx_packet_guest_vcpu_startup_t, zx_packet_guest_vcpu_t, zx_packet_guest_vcpu_type_t,
    zx_packet_guest_vcpu_union_t, zx_packet_type_t, zx_port_packet_t,
};

use super::super::guest::MAX_GUEST_VCPUS;
use super::trap::set_packet;
use crate::arch_rs::x86::interrupts::{
    X86_INT_GP_FAULT, X86_INT_NMI, X86_INT_PLATFORM_BASE, X86_INT_VIRT, X86InterruptVector,
};
use crate::arch_rs::x86::lapic::{
    APIC_PHYS_BASE, IA32_APIC_BASE_X2APIC_ENABLE, IA32_APIC_BASE_XAPIC_ENABLE, LVT_MASKED,
    LVT_TIMER_MODE_MASK, LVT_TIMER_MODE_ONESHOT, LVT_TIMER_MODE_PERIODIC, LVT_TIMER_MODE_RESERVED,
    LVT_TIMER_VECTOR_MASK,
};
use crate::hypervisor::interrupt_tracker::{InterruptTracker, LockedInterruptBitmap};
use crate::kernel::bits::{bit_shift, bits, bits_shift};
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::platform_pc::timer::convert_raw_tsc_duration_to_nanoseconds;
use crate::platform_rs::timer::{InstantMono, current_mono_time};

/// Base value reported for `IA32_APIC_BASE` (xAPIC and x2APIC enabled).
pub(super) const LOCAL_APIC_PHYS_BASE: u64 =
    APIC_PHYS_BASE as u64 | IA32_APIC_BASE_XAPIC_ENABLE | IA32_APIC_BASE_X2APIC_ENABLE;

/// First x2APIC MSR address.
pub(super) const X2APIC_MSR_BASE: u32 = 0x800;
/// Last x2APIC MSR address.
pub(super) const X2APIC_MSR_MAX: u32 = 0x83f;

/// The interrupt command destination that broadcasts to all VCPUs.
const IPI_BROADCAST_DESTINATION: u32 = 0xffff_ffff;

// `zx_packet_guest_vcpu_interrupt_t::mask` and `ipi_target_mask` represent VCPU targets as a
// 64-bit bitmask.
static_assert!(MAX_GUEST_VCPUS <= u64::BITS as usize);

/// Tracks the pending interrupts of a VCPU.
pub(in super::super) type VcpuInterruptTracker = InterruptTracker<
    { X86InterruptVector::COUNT },
    { X86InterruptVector::COUNT.div_ceil(usize::BITS as usize) },
>;

/// Locked bitmap handle yielded by [`VcpuInterruptTracker::with_lock`].
pub(in super::super) type LockedVcpuInterruptBitmap<'a> = LockedInterruptBitmap<
    'a,
    { X86InterruptVector::COUNT },
    { X86InterruptVector::COUNT.div_ceil(usize::BITS as usize) },
>;

/// Stores the local APIC state for a virtual CPU.
///
/// The APIC timer callback accesses this concurrently with the VCPU thread, so it is only accessed
/// through shared references and the LVT registers are atomics. Relaxed accesses suffice: each LVT
/// register is an independent word through which no other memory is published, and the ordering
/// between the VCPU thread and the timer callback comes from `Timer::cancel` and
/// `Timer::set_oneshot`.
#[pin_data]
pub(in super::super) struct LocalApicState {
    /// Timer for APIC timer.
    #[pin]
    pub(in super::super) timer: Timer,
    /// Tracks pending interrupts.
    #[pin]
    pub(in super::super) interrupt_tracker: VcpuInterruptTracker,
    /// LVT timer configuration. Initial state is masked (Vol 3 Section 10.12.5.1).
    pub(super) lvt_timer: AtomicU32,
    /// LVT timer initial count.
    lvt_initial_count: AtomicU32,
    /// LVT timer divide configuration.
    lvt_divide_config: AtomicU32,
}

#[cold]
#[inline(never)]
fn log_invalid_interrupt_vector(vector: u32) {
    dprintf!(INFO, "Invalid interrupt vector: {}\n", vector);
}

impl LocalApicState {
    /// Creates an in-place initializer for the local APIC state of a new VCPU.
    pub(in super::super) fn init() -> impl PinInit<Self> {
        pin_init!(Self {
            timer <- Timer::init(ZX_CLOCK_MONOTONIC),
            interrupt_tracker <- VcpuInterruptTracker::init(),
            // Initial state is masked (Vol 3 Section 10.12.5.1).
            lvt_timer: AtomicU32::new(LVT_MASKED),
            lvt_initial_count: AtomicU32::new(0),
            lvt_divide_config: AtomicU32::new(0),
        })
    }

    /// Pops the highest-priority pending interrupt/exception vector (priority: 1) NMIs,
    /// 2) external interrupts, 3) generated exceptions) and validates that it is not in the
    /// reserved range `(X86_INT_VIRT, X86_INT_PLATFORM_BASE)`.
    #[inline]
    pub(in super::super) fn pop_next_interrupt(&self) -> Result<Option<u32>, Status> {
        const NMI: u32 = X86_INT_NMI.0 as u32;
        const VIRT: u32 = X86_INT_VIRT.0 as u32;
        const PLATFORM_BASE: u32 = X86_INT_PLATFORM_BASE.0 as u32;

        // Since hardware generated exceptions are delivered to the guest directly,
        // the only exceptions we see here are those we generate in the VMM, e.g. GP
        // faults in vmexit handlers. Therefore we simplify interrupt priority to 1)
        // NMIs, 2) interrupts, and 3) generated exceptions. See Volume 3, Section
        // 6.9, Table 6-2.
        let Some(vector) = self.interrupt_tracker.with_lock(|bm| {
            if bm.try_pop(NMI) {
                Some(NMI)
            } else {
                // Pop scans vectors from highest to lowest, which will correctly pop
                // interrupts before exceptions. All vectors <= X86_INT_VIRT except the NMI
                // vector are exceptions.
                bm.pop()
            }
        }) else {
            return Ok(None);
        };
        debug_assert!(vector != X86InterruptVector::COUNT as u32);

        if vector > VIRT && vector < PLATFORM_BASE {
            core::hint::cold_path();
            log_invalid_interrupt_vector(vector);
            return Err(Status::NOT_SUPPORTED);
        }

        Ok(Some(vector))
    }

    /// Discards any lower-priority pending exceptions while already holding the interrupt tracker
    /// lock (Intel SDM Vol. 3, Section 6.9).
    #[inline]
    pub(in super::super) fn clear_lower_priority_exceptions_locked(
        bm: &mut LockedVcpuInterruptBitmap<'_>,
    ) {
        const NMI: u32 = X86_INT_NMI.0 as u32;
        const VIRT: u32 = X86_INT_VIRT.0 as u32;
        bm.clear(0, NMI);
        bm.clear(NMI + 1, VIRT + 1);
    }

    /// Discards any lower-priority pending exceptions after injecting an NMI, interrupt, or
    /// exception (Intel SDM Vol. 3, Section 6.9).
    #[inline]
    pub(in super::super) fn clear_lower_priority_exceptions(&self) {
        self.interrupt_tracker.with_lock(Self::clear_lower_priority_exceptions_locked);
    }

    /// Queues a `#GP(0)` exception for delivery to the guest.
    #[inline]
    pub(in super::super) fn inject_gp_fault(&self) {
        self.interrupt_tracker.interrupt_const::<{ X86_INT_GP_FAULT.0 as u32 }>();
    }

    /// Blocks waiting for an interrupt or kick (used when handling `HLT`).
    #[inline]
    pub(in super::super) fn wait_for_interrupt(&self) -> Result<(), Status> {
        self.interrupt_tracker.wait(InstantMono(ZX_TIME_INFINITE), None)
    }
}

/// X2APIC MSR addresses from Volume 3, Section 10.12.1.2.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct X2ApicMsr(u32);

impl X2ApicMsr {
    const ID: Self = Self(0x802);
    const VERSION: Self = Self(0x803);
    const EOI: Self = Self(0x80b);
    const TPR: Self = Self(0x808);
    const LDR: Self = Self(0x80d);
    const SVR: Self = Self(0x80f);
    const ISR_31_0: Self = Self(0x810);
    const ISR_63_32: Self = Self(0x811);
    const ISR_95_64: Self = Self(0x812);
    const ISR_127_96: Self = Self(0x813);
    const ISR_159_128: Self = Self(0x814);
    const ISR_191_160: Self = Self(0x815);
    const ISR_223_192: Self = Self(0x816);
    const ISR_255_224: Self = Self(0x817);
    const TMR_31_0: Self = Self(0x818);
    const TMR_63_32: Self = Self(0x819);
    const TMR_95_64: Self = Self(0x81a);
    const TMR_127_96: Self = Self(0x81b);
    const TMR_159_128: Self = Self(0x81c);
    const TMR_191_160: Self = Self(0x81d);
    const TMR_223_192: Self = Self(0x81e);
    const TMR_255_224: Self = Self(0x81f);
    const IRR_31_0: Self = Self(0x820);
    const IRR_63_32: Self = Self(0x821);
    const IRR_95_64: Self = Self(0x822);
    const IRR_127_96: Self = Self(0x823);
    const IRR_159_128: Self = Self(0x824);
    const IRR_191_160: Self = Self(0x825);
    const IRR_223_192: Self = Self(0x826);
    const IRR_255_224: Self = Self(0x827);
    const ESR: Self = Self(0x828);
    const LVT_CMCI: Self = Self(0x82f);
    const ICR: Self = Self(0x830);
    const LVT_TIMER: Self = Self(0x832);
    const LVT_THERMAL_SENSOR: Self = Self(0x833);
    const LVT_MONITOR: Self = Self(0x834);
    const LVT_LINT0: Self = Self(0x835);
    const LVT_LINT1: Self = Self(0x836);
    const LVT_ERROR: Self = Self(0x837);
    const INITIAL_COUNT: Self = Self(0x838);
    const DCR: Self = Self(0x83e);
    const SELF_IPI: Self = Self(0x83f);
}

/// The delivery mode of an interrupt command.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InterruptDeliveryMode(u8);

impl InterruptDeliveryMode {
    const FIXED: Self = Self(0);
    const SMI: Self = Self(2);
    const NMI: Self = Self(4);
    const INIT: Self = Self(5);
    const STARTUP: Self = Self(6);
}

/// The destination mode of an interrupt command.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InterruptDestinationMode(bool);

impl InterruptDestinationMode {
    const PHYSICAL: Self = Self(false);
    const LOGICAL: Self = Self(true);
}

/// The destination shorthand of an interrupt command.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InterruptDestinationShorthand(u8);

impl InterruptDestinationShorthand {
    const NO_SHORTHAND: Self = Self(0);
    const SELF: Self = Self(1);
    const ALL_INCLUDING_SELF: Self = Self(2);
    const ALL_EXCLUDING_SELF: Self = Self(3);
}

/// Interrupt command register.
struct InterruptCommandRegister {
    destination: u32,
    destination_mode: InterruptDestinationMode,
    delivery_mode: InterruptDeliveryMode,
    destination_shorthand: InterruptDestinationShorthand,
    vector: u8,
}

impl InterruptCommandRegister {
    /// Decodes the interrupt command register `hi`:`lo`.
    fn new(hi: u32, lo: u32) -> Self {
        let lo = u64::from(lo);
        Self {
            destination: hi,
            destination_mode: InterruptDestinationMode(bit_shift(lo, 11) != 0),
            delivery_mode: InterruptDeliveryMode(bits_shift(lo, 10, 8) as u8),
            destination_shorthand: InterruptDestinationShorthand(bits_shift(lo, 19, 18) as u8),
            vector: bits(lo, 7, 0) as u8,
        }
    }
}

/// Computes the next monotonic deadline for the virtual APIC timer in one-shot or periodic mode.
fn lvt_deadline(local_apic_state: &LocalApicState, lvt_timer: u32) -> InstantMono {
    if (lvt_timer & LVT_TIMER_MODE_MASK) != LVT_TIMER_MODE_ONESHOT
        && (lvt_timer & LVT_TIMER_MODE_MASK) != LVT_TIMER_MODE_PERIODIC
    {
        return InstantMono(0);
    }
    let lvt_divide_config = u64::from(local_apic_state.lvt_divide_config.load(Ordering::Relaxed));
    let shift =
        (bits_shift(lvt_divide_config, 1, 0) | (bit_shift(lvt_divide_config, 3) << 2)) as u32;
    let divisor_shift = (shift + 1) & 7;
    let duration_tsc_ticks =
        (local_apic_state.lvt_initial_count.load(Ordering::Relaxed) << divisor_shift) as i64;
    let duration = convert_raw_tsc_duration_to_nanoseconds(duration_tsc_ticks);
    current_mono_time() + duration
}

/// Timer callback invoked when `LocalApicState::timer` expires.
///
/// # Safety
///
/// - `arg` must be non-null, properly aligned, and point to an initialized [`LocalApicState`] that
///   remains pinned in memory until it is dropped, with its `timer` canceled before drop and
///   currently firing on the calling CPU (not queued in a timer list or executing on another CPU).
/// - That `LocalApicState` must never be accessed via `&mut` or non-atomic writes while its
///   `timer` is armed or firing, and nothing outside `deadline_callback` may call `set_oneshot` or
///   `set_deadline` on `timer` while it is armed or firing without first calling `cancel()`
///   (`cancel()` may run concurrently with `deadline_callback`).
unsafe extern "C" fn deadline_callback(_timer: *mut Timer, _now: i64, arg: *mut c_void) {
    // SAFETY: By `# Safety`, `arg` is non-null, aligned, and points to an initialized
    // `LocalApicState` that outlives this callback and is never mutably aliased or modified via
    // non-atomic writes while the timer is armed or firing.
    let local_apic_state = unsafe { &*arg.cast::<LocalApicState>() };
    let lvt_timer = local_apic_state.lvt_timer.load(Ordering::Relaxed);
    if lvt_timer & LVT_MASKED != 0 {
        return;
    }
    if (lvt_timer & LVT_TIMER_MODE_MASK) == LVT_TIMER_MODE_PERIODIC {
        // SAFETY: Discharged by `# Safety`: `local_apic_state` is initialized, remains pinned
        // until dropped after `timer.cancel()`, is never accessed via `&mut` or non-atomic writes
        // while armed or firing, its `timer` is currently firing on this CPU (not queued or firing
        // elsewhere), and nothing outside `deadline_callback` calls `set_oneshot` or `set_deadline`
        // while armed or firing without first calling `cancel()`.
        unsafe { set_timer(local_apic_state, lvt_deadline(local_apic_state, lvt_timer)) };
    }
    let vector = (lvt_timer & LVT_TIMER_VECTOR_MASK) as u8;
    let result = local_apic_state.interrupt_tracker.interrupt(u32::from(vector));
    assert!(result.is_ok());
}

/// If `deadline.0 > 0`, arms an unqueued `local_apic_state.timer` to fire [`deadline_callback`] at
/// `deadline`.
///
/// # Safety
///
/// - `local_apic_state` must be initialized and remain pinned in memory until it is dropped, and
///   `local_apic_state.timer.cancel()` must be called before `local_apic_state` is dropped.
/// - `local_apic_state` must never be accessed via `&mut` or non-atomic writes while its `timer`
///   is armed or firing.
/// - `local_apic_state.timer` must not currently be queued in a timer list or executing its
///   callback on another CPU; nothing outside [`deadline_callback`] may call `set_oneshot` or
///   `set_deadline` on it concurrently or while it remains armed or firing without first calling
///   `cancel()`; and unless `set_timer` is called from `deadline_callback` itself, no other thread
///   may call `cancel()` on it concurrently.
unsafe fn set_timer(local_apic_state: &LocalApicState, deadline: InstantMono) {
    if deadline.0 > 0 {
        // SAFETY: By `# Safety`, `local_apic_state` (and structurally `#[pin] timer`) remains
        // pinned until dropped and `timer` is canceled before drop, satisfying `Pin::new_unchecked`
        // and `Timer::set_oneshot`. `arg` derives from `local_apic_state` and `# Safety` upholds
        // `deadline_callback`'s preconditions while armed or firing as well as `set_oneshot`'s
        // concurrency requirements.
        unsafe {
            Pin::new_unchecked(&local_apic_state.timer).set_oneshot(
                deadline.0,
                deadline_callback,
                core::ptr::from_ref(local_apic_state).cast_mut().cast(),
            );
        }
    }
}

/// Cancels `local_apic_state.timer` and, if `deadline.0 > 0`, arms it to fire
/// [`deadline_callback`] at `deadline`.
///
/// # Safety
///
/// - `local_apic_state` must be initialized and remain pinned in memory until it is dropped, and
///   `local_apic_state.timer.cancel()` must be called before `local_apic_state` is dropped.
/// - `local_apic_state` must never be accessed via `&mut` or non-atomic writes while its `timer`
///   is armed or firing.
/// - Must not be called from [`deadline_callback`], and nothing outside `deadline_callback` may
///   call `update_timer`, `set_oneshot`, `set_deadline`, or `cancel` on `local_apic_state.timer`
///   concurrently, nor call `set_oneshot` or `set_deadline` while it remains armed or firing
///   without first calling `cancel()` (`cancel()` below waits for any running `deadline_callback`
///   to complete before `set_timer` re-arms the timer).
pub(super) unsafe fn update_timer(local_apic_state: &LocalApicState, deadline: InstantMono) {
    local_apic_state.timer.cancel();
    // SAFETY: Discharged by `# Safety`; `cancel()` above removed the timer from any list and
    // waited for any concurrently running `deadline_callback` to finish.
    unsafe { set_timer(local_apic_state, deadline) };
}

/// Computes the target VCPU bitmask for an IPI issued by VCPU `self_`.
fn ipi_target_mask(icr: &InterruptCommandRegister, self_: u16) -> u64 {
    debug_assert!(usize::from(self_) < MAX_GUEST_VCPUS);

    match icr.destination_shorthand {
        InterruptDestinationShorthand::NO_SHORTHAND => {
            // Intel Volume 3, Section 10.12.9: A destination ID value of FFFF_FFFFH
            // is used for broadcast of interrupts in both logical destination and
            // physical destination modes.
            if icr.destination == IPI_BROADCAST_DESTINATION {
                return u64::MAX;
            }

            // If an invalid destination was provided, just return the empty mask.
            if icr.destination as usize >= MAX_GUEST_VCPUS {
                core::hint::cold_path();
                return 0;
            }

            // Otherwise, generate a mask for the target VCPU.
            return 1u64 << icr.destination;
        }
        InterruptDestinationShorthand::SELF => return 1u64 << self_,
        InterruptDestinationShorthand::ALL_INCLUDING_SELF => return u64::MAX,
        InterruptDestinationShorthand::ALL_EXCLUDING_SELF => return !(1u64 << self_),
        _ => {}
    }

    0
}

#[cold]
#[inline(never)]
fn log_unhandled_x2apic_rdmsr(msr: u64) {
    dprintf!(INFO, "hypervisor: Unhandled guest x2APIC RDMSR {:#x}\n", msr);
}

#[cold]
#[inline(never)]
fn log_unsupported_logical_ipi() {
    dprintf!(
        INFO,
        "hypervisor: Logical IPI destination mode requested by guest is not supported\n"
    );
}

#[cold]
#[inline(never)]
fn log_unsupported_ipi_delivery_mode(delivery_mode: u8) {
    dprintf!(INFO, "hypervisor: Unsupported guest IPI delivery mode {:#x}\n", delivery_mode);
}

#[cold]
#[inline(never)]
fn log_unhandled_x2apic_wrmsr(msr: u32) {
    dprintf!(INFO, "hypervisor: Unhandled guest x2APIC WRMSR {:#x}\n", msr);
}

/// Handles a guest `RDMSR` to an x2APIC register.
///
/// Returns `Some(value)` (32-bit x2APIC register zero-extended to `u64`) when the read succeeded
/// (the caller should advance RIP and store the value in guest `EDX:EAX`, zeroing `RDX`), or
/// `None` when `#GP(0)` was injected (the caller must not advance RIP).
#[inline]
pub(super) fn handle_apic_rdmsr(
    rcx: u64,
    apic_id: u16,
    local_apic_state: &LocalApicState,
) -> Option<u64> {
    let reg = X2ApicMsr(rcx as u32);
    match reg {
        X2ApicMsr::ID => Some(u64::from(apic_id)),
        X2ApicMsr::VERSION => {
            // We choose 15H as it causes us to be seen as a modern APIC by Linux,
            // and is the highest non-reserved value. See Volume 3 Section 10.4.8.
            const VERSION: u32 = 0x15;
            const MAX_LVT_ENTRY: u32 = 0x6; // LVT entries minus 1.
            const EOI_SUPPRESSION: u32 = 0; // Disable support for EOI-broadcast suppression.
            Some(u64::from(VERSION | (MAX_LVT_ENTRY << 16) | (EOI_SUPPRESSION << 24)))
        }
        X2ApicMsr::SVR => {
            // Spurious interrupt vector resets to 0xff. See Volume 3 Section 10.12.5.1.
            Some(0xff)
        }
        _ if matches!(
            reg,
            X2ApicMsr::TPR | X2ApicMsr::LDR | X2ApicMsr::ESR | X2ApicMsr::LVT_MONITOR
        ) || (X2ApicMsr::ISR_31_0..=X2ApicMsr::ISR_255_224).contains(&reg)
            || (X2ApicMsr::TMR_31_0..=X2ApicMsr::TMR_255_224).contains(&reg)
            || (X2ApicMsr::IRR_31_0..=X2ApicMsr::IRR_255_224).contains(&reg) =>
        {
            // These registers reset to 0. See Volume 3 Section 10.12.5.1.
            Some(0)
        }
        X2ApicMsr::LVT_LINT0
        | X2ApicMsr::LVT_LINT1
        | X2ApicMsr::LVT_THERMAL_SENSOR
        | X2ApicMsr::LVT_CMCI => {
            // LVT registers reset with the mask bit set. See Volume 3 Section 10.12.5.1.
            Some(u64::from(LVT_MASKED))
        }
        X2ApicMsr::LVT_TIMER => Some(u64::from(local_apic_state.lvt_timer.load(Ordering::Relaxed))),
        _ => {
            // Issue a general protection fault for write only and unimplemented
            // registers.
            log_unhandled_x2apic_rdmsr(rcx);
            local_apic_state.inject_gp_fault();
            None
        }
    }
}

/// Outcome of handling an x2APIC `WRMSR`.
pub(super) enum ApicWrmsrAction {
    /// Instruction succeeded; advance guest RIP and continue guest execution.
    AdvanceRip,
    /// Instruction produced a userspace VCPU packet; advance guest RIP and exit with
    /// `Status::NEXT`.
    AdvanceRipAndExit,
    /// `#GP(0)` was injected; do not advance guest RIP and continue guest execution.
    Faulted,
}

fn handle_ipi(
    edx: u32,
    eax: u32,
    apic_id: u16,
    packet: &mut zx_port_packet_t,
) -> Result<ApicWrmsrAction, Status> {
    let icr = InterruptCommandRegister::new(edx, eax);
    if icr.destination_mode == InterruptDestinationMode::LOGICAL {
        log_unsupported_logical_ipi();
        return Err(Status::NOT_SUPPORTED);
    }
    let mut vcpu_packet = zx_packet_guest_vcpu_t::default();
    match icr.delivery_mode {
        InterruptDeliveryMode::FIXED => {
            let mut interrupt = zx_packet_guest_vcpu_interrupt_t::default();
            interrupt.mask = ipi_target_mask(&icr, apic_id);
            interrupt.vector = icr.vector;
            vcpu_packet.r#type = zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT;
            vcpu_packet.union = zx_packet_guest_vcpu_union_t { interrupt };
        }
        InterruptDeliveryMode::NMI => {
            let mut interrupt = zx_packet_guest_vcpu_interrupt_t::default();
            // Intel Volume 3a, Table 10-4 specifies that NMI to self is an invalid configuration
            // and behavior is undefined for invalid configurations.
            //
            // For simplicity we'll just clear the self-bit in the mask.
            debug_assert!(usize::from(apic_id) < MAX_GUEST_VCPUS);
            interrupt.mask = ipi_target_mask(&icr, apic_id) & !(1u64 << apic_id);

            // Intel Volume 3a, Section 10.6.1 Interrupt Command Register.
            //
            // For NMI the target information is ignored since the NMI vector is already defined.
            interrupt.vector = X86_INT_NMI.0;
            vcpu_packet.r#type = zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT;
            vcpu_packet.union = zx_packet_guest_vcpu_union_t { interrupt };
        }
        InterruptDeliveryMode::INIT => {
            // Ignore INIT IPIs, we only need STARTUP to bring up a VCPU.
            return Ok(ApicWrmsrAction::AdvanceRip);
        }
        InterruptDeliveryMode::STARTUP => {
            vcpu_packet.r#type = zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_STARTUP;
            vcpu_packet.union = zx_packet_guest_vcpu_union_t {
                startup: zx_packet_guest_vcpu_startup_t {
                    target: u64::from(icr.destination),
                    entry: zx_gpaddr_t::from(icr.vector) << 12,
                    context: 0,
                },
            };
        }
        _ => {
            log_unsupported_ipi_delivery_mode(icr.delivery_mode.0);
            return Err(Status::NOT_SUPPORTED);
        }
    }
    *packet = zx_port_packet_t::default();
    packet.packet_type = zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU;
    set_packet(packet, vcpu_packet);
    Ok(ApicWrmsrAction::AdvanceRipAndExit)
}

/// Handles a guest `WRMSR` to an x2APIC register.
///
/// # Safety
///
/// The caller must uphold the safety preconditions of [`update_timer`] for `local_apic_state`.
#[inline]
pub(super) unsafe fn handle_apic_wrmsr(
    ecx: u32,
    edx: u32,
    eax: u32,
    apic_id: u16,
    local_apic_state: &LocalApicState,
    packet: &mut zx_port_packet_t,
) -> Result<ApicWrmsrAction, Status> {
    // Check for writes to reserved bits.
    //
    // From Volume 3, Section 10.12.1.2: "The upper 32-bits of all x2APIC MSRs
    // (except for the ICR) are reserved."
    let reg = X2ApicMsr(ecx);
    if edx != 0 && reg != X2ApicMsr::ICR {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(ApicWrmsrAction::Faulted);
    }

    match reg {
        X2ApicMsr::EOI | X2ApicMsr::ESR => {
            // From Volume 3, Section 10.12.1.2: "WRMSR of a non-zero value causes #GP(0)."
            if eax != 0 {
                core::hint::cold_path();
                local_apic_state.inject_gp_fault();
                return Ok(ApicWrmsrAction::Faulted);
            }
            Ok(ApicWrmsrAction::AdvanceRip)
        }
        X2ApicMsr::TPR
        | X2ApicMsr::SVR
        | X2ApicMsr::LVT_MONITOR
        | X2ApicMsr::LVT_ERROR
        | X2ApicMsr::LVT_LINT0
        | X2ApicMsr::LVT_LINT1
        | X2ApicMsr::LVT_THERMAL_SENSOR
        | X2ApicMsr::LVT_CMCI => Ok(ApicWrmsrAction::AdvanceRip),
        X2ApicMsr::LVT_TIMER => {
            let lvt_timer = eax;
            if (lvt_timer & LVT_TIMER_MODE_MASK) == LVT_TIMER_MODE_RESERVED {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            local_apic_state.lvt_timer.store(lvt_timer, Ordering::Relaxed);
            // SAFETY: Caller upholds `update_timer`'s `# Safety` contract for `local_apic_state`
            // (initialized and pinned until drop after `timer.cancel()`, no `&mut` or non-atomic
            // writes while armed or firing, not called from `deadline_callback`, and no concurrent
            // timer mutations outside `deadline_callback`).
            unsafe { update_timer(local_apic_state, lvt_deadline(local_apic_state, lvt_timer)) };
            Ok(ApicWrmsrAction::AdvanceRip)
        }
        X2ApicMsr::INITIAL_COUNT => {
            local_apic_state.lvt_initial_count.store(eax, Ordering::Relaxed);
            let lvt_timer = local_apic_state.lvt_timer.load(Ordering::Relaxed);
            // SAFETY: Caller upholds `update_timer`'s `# Safety` contract for `local_apic_state`
            // (initialized and pinned until drop after `timer.cancel()`, no `&mut` or non-atomic
            // writes while armed or firing, not called from `deadline_callback`, and no concurrent
            // timer mutations outside `deadline_callback`).
            unsafe { update_timer(local_apic_state, lvt_deadline(local_apic_state, lvt_timer)) };
            Ok(ApicWrmsrAction::AdvanceRip)
        }
        X2ApicMsr::DCR => {
            local_apic_state.lvt_divide_config.store(eax, Ordering::Relaxed);
            let lvt_timer = local_apic_state.lvt_timer.load(Ordering::Relaxed);
            // SAFETY: Caller upholds `update_timer`'s `# Safety` contract for `local_apic_state`
            // (initialized and pinned until drop after `timer.cancel()`, no `&mut` or non-atomic
            // writes while armed or firing, not called from `deadline_callback`, and no concurrent
            // timer mutations outside `deadline_callback`).
            unsafe { update_timer(local_apic_state, lvt_deadline(local_apic_state, lvt_timer)) };
            Ok(ApicWrmsrAction::AdvanceRip)
        }
        X2ApicMsr::SELF_IPI => {
            let vector = eax & u32::from(u8::MAX);
            local_apic_state.interrupt_tracker.interrupt(vector)?;
            Ok(ApicWrmsrAction::AdvanceRip)
        }
        X2ApicMsr::ICR => handle_ipi(edx, eax, apic_id, packet),
        _ => {
            // Issue a general protection fault for read only and unimplemented
            // registers.
            log_unhandled_x2apic_wrmsr(ecx);
            local_apic_state.inject_gp_fault();
            Ok(ApicWrmsrAction::Faulted)
        }
    }
}

/// Unit tests for the virtual local APIC helpers and periodic timer.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_local_apic")]
mod tests {
    use super::{
        ApicWrmsrAction, IPI_BROADCAST_DESTINATION, InterruptCommandRegister,
        InterruptDeliveryMode, InterruptDestinationMode, InterruptDestinationShorthand,
        LocalApicState, handle_ipi, ipi_target_mask, lvt_deadline, update_timer,
    };
    use crate::arch_rs::x86::hypervisor::guest::MAX_GUEST_VCPUS;
    use crate::arch_rs::x86::interrupts::{X86_INT_NMI, X86_INT_PLATFORM_BASE};
    use crate::arch_rs::x86::lapic::LVT_TIMER_MODE_PERIODIC;
    use crate::platform_rs::timer::{DurationMono, current_mono_time};
    use core::sync::atomic::Ordering;
    use pin_init::stack_pin_init;
    use unittest::{expect_eq, expect_ok, expect_true};
    use zr::defer;
    use zx_types::{zx_packet_guest_vcpu_type_t, zx_packet_type_t, zx_port_packet_t};

    /// Verifies decoding the interrupt command register.
    #[test]
    fn interrupt_command_register() {
        // STARTUP to VCPU 2 with vector 0x9a, all excluding self.
        let icr = InterruptCommandRegister::new(2, (3 << 18) | (1 << 11) | (6 << 8) | 0x9a);
        expect_eq!(2, icr.destination);
        expect_true!(icr.destination_mode == InterruptDestinationMode::LOGICAL);
        expect_true!(icr.delivery_mode == InterruptDeliveryMode::STARTUP);
        expect_true!(
            icr.destination_shorthand == InterruptDestinationShorthand::ALL_EXCLUDING_SELF
        );
        expect_eq!(0x9a, icr.vector);
    }

    /// Verifies the VCPU masks generated for IPIs.
    #[test]
    fn ipi_target_mask_values() {
        let icr = |destination, shorthand| InterruptCommandRegister {
            destination,
            destination_mode: InterruptDestinationMode::PHYSICAL,
            delivery_mode: InterruptDeliveryMode::FIXED,
            destination_shorthand: shorthand,
            vector: 0,
        };
        let no_shorthand = InterruptDestinationShorthand::NO_SHORTHAND;
        expect_eq!(u64::MAX, ipi_target_mask(&icr(IPI_BROADCAST_DESTINATION, no_shorthand), 0));
        expect_eq!(0, ipi_target_mask(&icr(MAX_GUEST_VCPUS as u32, no_shorthand), 0));
        expect_eq!(1 << 5, ipi_target_mask(&icr(5, no_shorthand), 0));
        expect_eq!(1 << 3, ipi_target_mask(&icr(0, InterruptDestinationShorthand::SELF), 3));
        expect_eq!(
            u64::MAX,
            ipi_target_mask(&icr(0, InterruptDestinationShorthand::ALL_INCLUDING_SELF), 3)
        );
        expect_eq!(
            !(1u64 << 3),
            ipi_target_mask(&icr(0, InterruptDestinationShorthand::ALL_EXCLUDING_SELF), 3)
        );

        for vcpu in [0u16, 31, 32, 63] {
            let expected = 1u64 << vcpu;
            expect_eq!(expected, ipi_target_mask(&icr(u32::from(vcpu), no_shorthand), 0));
            expect_eq!(
                expected,
                ipi_target_mask(&icr(0, InterruptDestinationShorthand::SELF), vcpu)
            );
            expect_eq!(
                u64::MAX,
                ipi_target_mask(&icr(0, InterruptDestinationShorthand::ALL_INCLUDING_SELF), vcpu)
            );
            expect_eq!(
                !expected,
                ipi_target_mask(&icr(0, InterruptDestinationShorthand::ALL_EXCLUDING_SELF), vcpu)
            );
        }
    }

    /// Verifies VCPU masks produced by `handle_ipi` for fixed and NMI delivery across all 64 VCPUs.
    #[test]
    fn handle_ipi_masks() {
        let icr_lo = |shorthand: InterruptDestinationShorthand,
                      delivery_mode: InterruptDeliveryMode,
                      vector: u8| {
            (u32::from(shorthand.0) << 18) | (u32::from(delivery_mode.0) << 8) | u32::from(vector)
        };
        macro_rules! check_packet {
            ($edx:expr, $eax:expr, $apic_id:expr, $expected_mask:expr, $expected_vector:expr) => {{
                let mut packet = zx_port_packet_t::default();
                let result = handle_ipi($edx, $eax, $apic_id, &mut packet);
                expect_true!(matches!(result, Ok(ApicWrmsrAction::AdvanceRipAndExit)));
                expect_eq!(zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU, packet.packet_type);
                let kind = u32::from_ne_bytes([
                    packet.union[0],
                    packet.union[1],
                    packet.union[2],
                    packet.union[3],
                ]);
                expect_eq!(zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT as u32, kind);
                let mask = u64::from_ne_bytes([
                    packet.union[8],
                    packet.union[9],
                    packet.union[10],
                    packet.union[11],
                    packet.union[12],
                    packet.union[13],
                    packet.union[14],
                    packet.union[15],
                ]);
                expect_eq!($expected_mask, mask);
                expect_eq!($expected_vector, packet.union[16]);
            }};
        }

        const VECTOR: u8 = 0x42;
        for apic_id in [0u16, 31, 32, 63] {
            let self_bit = 1u64 << apic_id;
            // Fixed IPIs: unicast and all-excluding-self across low and high VCPUs.
            check_packet!(
                u32::from(apic_id),
                icr_lo(
                    InterruptDestinationShorthand::NO_SHORTHAND,
                    InterruptDeliveryMode::FIXED,
                    VECTOR,
                ),
                0,
                self_bit,
                VECTOR
            );
            check_packet!(
                0,
                icr_lo(
                    InterruptDestinationShorthand::ALL_EXCLUDING_SELF,
                    InterruptDeliveryMode::FIXED,
                    VECTOR,
                ),
                apic_id,
                !self_bit,
                VECTOR
            );

            // NMI broadcasts and self-NMI must exclude only `apic_id` (bits 0..64).
            check_packet!(
                0,
                icr_lo(
                    InterruptDestinationShorthand::ALL_INCLUDING_SELF,
                    InterruptDeliveryMode::NMI,
                    0,
                ),
                apic_id,
                !self_bit,
                X86_INT_NMI.0
            );
            check_packet!(
                IPI_BROADCAST_DESTINATION,
                icr_lo(InterruptDestinationShorthand::NO_SHORTHAND, InterruptDeliveryMode::NMI, 0),
                apic_id,
                !self_bit,
                X86_INT_NMI.0
            );
            check_packet!(
                0,
                icr_lo(InterruptDestinationShorthand::SELF, InterruptDeliveryMode::NMI, 0),
                apic_id,
                0,
                X86_INT_NMI.0
            );
        }

        // Unicast NMI from VCPU 31 to VCPU 35 must not be cleared by 32-bit sign extension.
        check_packet!(
            35,
            icr_lo(InterruptDestinationShorthand::NO_SHORTHAND, InterruptDeliveryMode::NMI, 0),
            31,
            1u64 << 35,
            X86_INT_NMI.0
        );
        // Unicast NMI from VCPU 32 to VCPU 0 must not clear bit 0 via mod-32 shift wrap.
        check_packet!(
            0,
            icr_lo(InterruptDestinationShorthand::NO_SHORTHAND, InterruptDeliveryMode::NMI, 0),
            32,
            1u64 << 0,
            X86_INT_NMI.0
        );
        // Unicast NMI from VCPU 32 to itself must still be masked out.
        check_packet!(
            32,
            icr_lo(InterruptDestinationShorthand::NO_SHORTHAND, InterruptDeliveryMode::NMI, 0),
            32,
            0,
            X86_INT_NMI.0
        );
    }

    /// Verifies that a periodic local APIC timer re-arms itself across ticks.
    #[test]
    fn periodic_apic_timer() {
        // At divide-by-2 (`lvt_divide_config = 0`), 500,000 initial counts is 1,000,000 TSC ticks
        // (~0.2-1 ms on 1-5 GHz CPUs), fast enough for a unit test without starving the CPU in
        // back-to-back timer interrupts before `_cancel` runs.
        const INITIAL_COUNT: u32 = 500_000;
        const WAIT_TIMEOUT: DurationMono = DurationMono::from_seconds(10);

        stack_pin_init!(let local_apic_state = LocalApicState::init());
        let vector = u32::from(X86_INT_PLATFORM_BASE.0);
        let lvt_timer = LVT_TIMER_MODE_PERIODIC | vector;
        local_apic_state.lvt_timer.store(lvt_timer, Ordering::Relaxed);
        local_apic_state.lvt_initial_count.store(INITIAL_COUNT, Ordering::Relaxed);
        let _cancel = defer(|| {
            local_apic_state.timer.cancel();
        });

        // SAFETY: Not called from `deadline_callback`, `local_apic_state` is initialized and
        // remains stack-pinned until dropped after `_cancel` cancels its timer, it is only
        // accessed via shared references while armed, and nothing outside `deadline_callback` arms
        // or cancels its timer until `_cancel` drops.
        unsafe { update_timer(&local_apic_state, lvt_deadline(&local_apic_state, lvt_timer)) };
        for _ in 0..2 {
            expect_ok!(
                local_apic_state.interrupt_tracker.wait(current_mono_time() + WAIT_TIMEOUT, None)
            );
            expect_true!(local_apic_state.interrupt_tracker.pop() == Some(vector));
        }
    }
}
