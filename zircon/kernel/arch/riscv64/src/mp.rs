// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Multi-Processing (MP) and CPU topology support for RISC-V 64.

use crate::kernel::mp::{MpIpi, MpIpiTarget, MpUnplugEvent, SMP_MAX_CPUS};
use crate::kernel::thread::{Thread, current_get, secondary_cpu_init_early};
use crate::kernel::types::{PAddr, cpu_mask_t, cpu_num_t};
use crate::pdev_power::power_cpu_on;
use crate::top::init::lk_init_level;
use crate::top::main::lk_secondary_cpu_entry;
use crate::vm::kstack::KernelStack;
use crate::vm::vm::kernel_physical_address_of;
use crate::vm::vm_aspace::VmAspace;
use core::cell::UnsafeCell;
use core::fmt::Write as _;
use core::mem::offset_of;
use core::ptr::with_exposed_provenance_mut;
use core::sync::atomic::{AtomicU32, Ordering};
use debug::{dprintf, kernel_oops, ltracef};
use fbl::StringBuffer;
use init::{LK_INIT_LEVEL_EARLIEST, LK_INIT_LEVEL_THREADING, LkInitFlags, LkInitLevel};
use zx_status::Status;
use zx_types::ZX_MAX_NAME_LEN;

const LOCAL_TRACE: u32 = 0;

/// A physical RISC-V hart id, as opposed to a logical `cpu_num_t`.
#[allow(non_camel_case_types)]
type hart_id_t = u32;

/// Total number of detected CPUs, accessed via [`arch_max_num_cpus`].
///
/// [`arch_set_num_cpus`] sets it during topology discovery on the boot CPU, before `arch_init`
/// and before any secondary hart starts. It is atomic so that the safe setter cannot race with
/// readers.
static RISCV64_NUM_CPUS: AtomicU32 = AtomicU32::new(1);

/// Per-CPU structure, pointed to by the fixed register `s11` while in kernel mode.
///
/// Aligned on the maximum architectural cache line (64 bytes) to avoid cache line sharing between
/// CPUs. Offsets shared with assembly and C++ live in `<arch/riscv64/mp.h>`.
#[repr(C, align(64))]
pub(super) struct Riscv64Percpu {
    /// CPU number.
    pub cpu_num: cpu_num_t,

    /// The hart id is used by other components (SBI/PLIC etc.).
    pub hart_id: u32,

    /// Whether blocking is disallowed.
    pub blocking_disallowed: u32,

    /// Number of spinlocks currently held.
    pub num_spinlocks: u32,

    /// A pointer providing fast access to the high-level arch-agnostic per-CPU struct.
    pub high_level_percpu: *mut crate::kernel::percpu::PerCpu,

    /// Flag to track that we're in restricted mode.
    pub in_restricted_mode: u32,

    _ipi_align: super::CpuAlignMarker,

    /// A bitmask of queued IPIs for this CPU on its own cache line to avoid aliasing with the rest
    /// of the percpu data since this is frequently accessed from external CPUs.
    pub ipi_data: AtomicU32,
}

zr::static_assert!(core::mem::size_of::<Riscv64Percpu>() == 2 * super::MAX_CACHE_LINE);
zr::static_assert!(core::mem::align_of::<Riscv64Percpu>() == super::MAX_CACHE_LINE);
zr::static_assert!(
    offset_of!(Riscv64Percpu, cpu_num) == riscv64_asm_bindings::PERCPU_CPU_NUM_OFFSET as usize
);
zr::static_assert!(
    offset_of!(Riscv64Percpu, high_level_percpu)
        == riscv64_asm_bindings::PERCPU_HIGH_LEVEL_PERCPU_OFFSET as usize
);
zr::static_assert!(
    offset_of!(Riscv64Percpu, in_restricted_mode)
        == riscv64_asm_bindings::PERCPU_IN_RESTRICTED_MODE as usize
);
zr::static_assert!(offset_of!(Riscv64Percpu, ipi_data) == super::MAX_CACHE_LINE);

const CPU_NUM_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, cpu_num);
const HART_ID_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, hart_id);
const NUM_SPINLOCKS_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, num_spinlocks);
const BLOCKING_DISALLOWED_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, blocking_disallowed);
const IN_RESTRICTED_MODE_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, in_restricted_mode);
const HIGH_LEVEL_PERCPU_OFFSET: usize = core::mem::offset_of!(Riscv64Percpu, high_level_percpu);

/// Sentinel value in `CPU_TO_HART_MAP` for CPUs whose hart ID has not been registered.
pub const INVALID_HART_ID: hart_id_t = u32::MAX;

/// Mapping from logical CPU number to physical Hart ID.
///
/// Kept separate from the percpu array for speed purposes.
static CPU_TO_HART_MAP: [AtomicU32; SMP_MAX_CPUS] =
    [const { AtomicU32::new(INVALID_HART_ID) }; SMP_MAX_CPUS];

/// Global array of per-CPU structures.
///
/// Each CPU points to its own entry using the fixed register (`s11`).
pub(super) static mut RISCV64_PERCPU_ARRAY: [Riscv64Percpu; SMP_MAX_CPUS] = [const {
    Riscv64Percpu {
        cpu_num: 0,
        hart_id: 0,
        blocking_disallowed: 0,
        num_spinlocks: 0,
        high_level_percpu: core::ptr::null_mut(),
        in_restricted_mode: 0,
        _ipi_align: super::CpuAlignMarker,
        ipi_data: AtomicU32::new(0),
    }
}; SMP_MAX_CPUS];

/// Set the per-CPU pointer register (s11 / x27).
#[inline(always)]
fn riscv64_set_percpu(ptr: *mut Riscv64Percpu) {
    // SAFETY: Assembly instruction mv sets s11 to the percpu pointer.
    // Omit `nomem` so prior stores to initialize percpu are ordered before s11 publication.
    unsafe {
        core::arch::asm!("mv s11, {}", in(reg) ptr, options(nostack, preserves_flags));
    }
}

/// Read the per-CPU pointer register (s11 / x27).
#[inline(always)]
pub(super) fn riscv64_read_percpu_ptr() -> *mut Riscv64Percpu {
    let ptr: *mut Riscv64Percpu;
    // SAFETY: Assembly instruction mv reads s11 into register.
    unsafe {
        core::arch::asm!("mv {}, s11", out(reg) ptr, options(nostack, preserves_flags));
    }
    ptr
}

// Mark as volatile to force a read of the field to make sure the compiler
// always emits a read when asked and does not cache a copy between.  For the
// same reason, this can't by done via `riscv64_read_percpu_ptr()`, since
// the compiler could copy s11 into another register and access it after a
// reschedule.
//
// In Rust, none of the `asm!` blocks below is `pure`, `nomem` or `readonly`, which is what
// `__asm__ volatile` gives the C++ accessors, and each accesses the field relative to `s11`
// itself rather than through a copy of the pointer.

/// Reads a 32-bit field directly from the `s11` per-CPU pointer register.
///
/// # Safety
///
/// `s11` must point to the calling hart's initialized `riscv64_percpu` (after
/// `riscv64_mp_early_init_percpu`), and `OFFSET` must be the 4-byte aligned offset of a `u32`
/// field in it.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
unsafe fn read_percpu_u32<const OFFSET: usize>() -> u32 {
    let val: u32;
    // SAFETY: Single-instruction lwu relative to s11 percpu pointer, which the caller guarantees
    // points to this hart's `riscv64_percpu` with a `u32` field at `OFFSET`.
    unsafe {
        core::arch::asm!(
            "lwu {val}, {offset}(s11)",
            val = out(reg) val,
            offset = const OFFSET,
            options(nostack, preserves_flags),
        );
    }
    val
}

/// Writes a 32-bit field directly to the `s11` per-CPU pointer register.
///
/// # Safety
///
/// As for [`read_percpu_u32`]. Also, `val` must be valid for the field: C++ and assembly read
/// these fields and rely on what they hold.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
unsafe fn write_percpu_u32<const OFFSET: usize>(val: u32) {
    // SAFETY: Single-instruction sw relative to s11 percpu pointer, which the caller guarantees
    // points to this hart's `riscv64_percpu` with a `u32` field at `OFFSET` for which `val` is
    // valid.
    unsafe {
        core::arch::asm!(
            "sw {val}, {offset}(s11)",
            val = in(reg) val,
            offset = const OFFSET,
            options(nostack, preserves_flags),
        );
    }
}

/// Reads a pointer field directly from the `s11` per-CPU pointer register.
///
/// # Safety
///
/// `s11` must point to the calling hart's `riscv64_percpu` (after `riscv64_mp_early_init_percpu`),
/// and `OFFSET` must be the 8-byte aligned offset of a field of type `*mut T` in it.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
unsafe fn read_percpu_ptr<T, const OFFSET: usize>() -> *mut T {
    let val: *mut T;
    // SAFETY: Single-instruction ld relative to s11 percpu pointer. The load is a read of the
    // pointer the field holds, so `val` has the provenance stored there.
    unsafe {
        core::arch::asm!(
            "ld {val}, {offset}(s11)",
            val = out(reg) val,
            offset = const OFFSET,
            options(nostack, preserves_flags),
        );
    }
    val
}

/// Return a pointer to the high-level percpu struct for the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_get_curr_percpu() -> *mut crate::kernel::percpu::PerCpu {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, and `HIGH_LEVEL_PERCPU_OFFSET` is the 8-byte aligned offset of
    // its `high_level_percpu` pointer field, where `arch_setup_percpu` stores a `PerCpu` pointer.
    unsafe { read_percpu_ptr::<_, HIGH_LEVEL_PERCPU_OFFSET>() }
}

/// Returns whether blocking is disallowed on the current CPU. See
/// `crate::arch_rs::blocking_disallowed`.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_blocking_disallowed() -> bool {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu` from its
    // `riscv64_mp_early_init_percpu` on, which runs before any thread does, and
    // `BLOCKING_DISALLOWED_OFFSET` is the 4-byte aligned offset of its `blocking_disallowed` field.
    unsafe { read_percpu_u32::<BLOCKING_DISALLOWED_OFFSET>() != 0 }
}

/// Sets whether blocking is disallowed on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_set_blocking_disallowed(value: bool) {
    // SAFETY: As in `arch_blocking_disallowed`; any value is valid for the `u32` field.
    unsafe { write_percpu_u32::<BLOCKING_DISALLOWED_OFFSET>(u32::from(value)) }
}

/// Returns the number of detected CPUs.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_max_num_cpus() -> u32 {
    // Relaxed suffices: this count orders no other memory, and secondary harts start only after
    // boot-time topology discovery finishes storing it.
    RISCV64_NUM_CPUS.load(Ordering::Relaxed)
}

/// Set the number of active/detected CPUs. This needs to be set very early (before `arch_init`).
///
/// # Panics
///
/// Panics if `cpu_count as usize > SMP_MAX_CPUS`.
#[inline(always)]
pub fn arch_set_num_cpus(cpu_count: u32) {
    assert!((cpu_count as usize) <= SMP_MAX_CPUS);
    // Relaxed suffices: this store orders no other memory, and secondary harts start only after
    // boot-time topology discovery finishes.
    RISCV64_NUM_CPUS.store(cpu_count, Ordering::Relaxed);
}

/// Registers the physical Hart ID for logical CPU `cpu_num`.
pub fn arch_register_hart(cpu_num: cpu_num_t, hart_id: hart_id_t) {
    let cpu_idx = cpu_num as usize;
    assert!(cpu_idx < SMP_MAX_CPUS);
    CPU_TO_HART_MAP[cpu_idx].store(hart_id, Ordering::Release);
}

/// Translate a logical CPU number to its physical Hart ID, or [`INVALID_HART_ID`] if unregistered
/// or out of range.
pub fn arch_cpu_num_to_hart_id(cpu_num: cpu_num_t) -> hart_id_t {
    if (cpu_num as usize) < SMP_MAX_CPUS {
        CPU_TO_HART_MAP[cpu_num as usize].load(Ordering::Acquire)
    } else {
        INVALID_HART_ID
    }
}

/// Get the boot CPU's physical Hart ID.
pub fn riscv64_boot_hart_id() -> hart_id_t {
    // SAFETY: Accesses the statically allocated, globally valid RISCV64_PERCPU_ARRAY.
    unsafe { RISCV64_PERCPU_ARRAY[0].hart_id }
}

/// Get the current logical CPU number from s11 percpu pointer.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_curr_cpu_num() -> cpu_num_t {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, and `CPU_NUM_OFFSET` is the offset of its `u32` `cpu_num`.
    unsafe { read_percpu_u32::<CPU_NUM_OFFSET>() }
}

/// Get the current CPU's physical Hart ID.
pub fn riscv64_curr_hart_id() -> hart_id_t {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, and `HART_ID_OFFSET` is the offset of its `u32` `hart_id`.
    unsafe { read_percpu_u32::<HART_ID_OFFSET>() }
}

/// Increments the count of spinlocks held on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn percpu_inc_num_spinlocks() {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, `NUM_SPINLOCKS_OFFSET` is the offset of its `u32`
    // `num_spinlocks`, and any count is valid for it.
    unsafe {
        write_percpu_u32::<NUM_SPINLOCKS_OFFSET>(
            read_percpu_u32::<NUM_SPINLOCKS_OFFSET>().wrapping_add(1),
        )
    }
}

/// Decrements the count of spinlocks held on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn percpu_dec_num_spinlocks() {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, `NUM_SPINLOCKS_OFFSET` is the offset of its `u32`
    // `num_spinlocks`, and any count is valid for it.
    unsafe {
        write_percpu_u32::<NUM_SPINLOCKS_OFFSET>(
            read_percpu_u32::<NUM_SPINLOCKS_OFFSET>().wrapping_sub(1),
        )
    }
}

/// Returns the number of spinlocks held on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn num_spinlocks_held() -> u32 {
    // SAFETY: `s11` points to the calling hart's `riscv64_percpu`, as in
    // `arch_blocking_disallowed`, and `NUM_SPINLOCKS_OFFSET` is the offset of its `u32`
    // `num_spinlocks`.
    unsafe { read_percpu_u32::<NUM_SPINLOCKS_OFFSET>() }
}

/// Returns the calling CPU's flag that tracks whether it is in restricted mode.
///
/// Call with interrupts or preemption disabled so the calling thread cannot migrate across CPUs
/// and observe a stale flag.
///
/// # Safety
///
/// `s11` must already point to the calling hart's initialized `riscv64_percpu` (after
/// `riscv64_mp_early_init_percpu`).
#[inline(always)]
pub unsafe fn arch_get_restricted_flag() -> bool {
    // SAFETY: Caller guarantees `s11` points to this hart's initialized `riscv64_percpu`, and
    // `IN_RESTRICTED_MODE_OFFSET` is the 4-byte aligned offset of its `in_restricted_mode` field.
    unsafe { read_percpu_u32::<IN_RESTRICTED_MODE_OFFSET>() != 0 }
}

/// Sets the calling CPU's flag that tracks whether it is in restricted mode.
///
/// # Safety
///
/// The caller must ensure that:
/// - `s11` already points to the calling hart's initialized `riscv64_percpu` (after
///   `riscv64_mp_early_init_percpu`).
/// - Either `restricted` matches the current (or incoming, during context switch) thread's
///   restricted-mode state (setting `true` causes exception/syscall entry assembly to dispatch to
///   restricted-mode handling, which requires a valid bound `RestrictedState`), or the caller runs
///   pinned on the current CPU with interrupts disabled and restores the original flag before
///   unmasking interrupts/exceptions or returning to user mode.
#[inline(always)]
pub unsafe fn arch_set_restricted_flag(restricted: bool) {
    // SAFETY: Caller guarantees `s11` points to this hart's initialized `riscv64_percpu` and that
    // `restricted` upholds the restricted-mode assembly dispatch invariant.
    // `IN_RESTRICTED_MODE_OFFSET` is the 4-byte aligned offset of its `in_restricted_mode` field,
    // which assembly reads as zero or nonzero.
    unsafe { write_percpu_u32::<IN_RESTRICTED_MODE_OFFSET>(if restricted { 1 } else { 0 }) }
}

/// Early initialization for a CPU's per-CPU structure and hart tracking.
///
/// Called once per cpu, sets up the percpu structure and tracks cpu number to
/// hart id.
pub(super) fn riscv64_mp_early_init_percpu(hart_id: hart_id_t, cpu_num: cpu_num_t) {
    let cpu_idx = cpu_num as usize;
    if cpu_idx < SMP_MAX_CPUS {
        // SAFETY: Only written during early CPU init sequentially, array bounds guaranteed by SMP_MAX_CPUS check.
        // `riscv64_set_percpu` receives a valid pointer derived from the static array.
        unsafe {
            RISCV64_PERCPU_ARRAY[cpu_idx].cpu_num = cpu_num;
            RISCV64_PERCPU_ARRAY[cpu_idx].hart_id = hart_id;
            riscv64_set_percpu(&raw mut RISCV64_PERCPU_ARRAY[cpu_idx]);
        }
        CPU_TO_HART_MAP[cpu_idx].store(hart_id, Ordering::Release);
        core::sync::atomic::fence(Ordering::Release);
    }
}

/// Associate the high-level percpu structure with a CPU.
///
/// # Safety
///
/// - `cpu_num` must identify the calling CPU and be less than [`SMP_MAX_CPUS`].
/// - `percpu` must point to a valid, initialized `'static` [`crate::kernel::percpu::PerCpu`]
///   instance dedicated to `cpu_num`.
/// - Interrupts must be disabled on `cpu_num` so no concurrent access to
///   `RISCV64_PERCPU_ARRAY[cpu_num].high_level_percpu` occurs.
pub unsafe fn arch_setup_percpu(cpu_num: cpu_num_t, percpu: *mut crate::kernel::percpu::PerCpu) {
    let cpu_idx = cpu_num as usize;
    assert!(cpu_idx < SMP_MAX_CPUS);
    // SAFETY: `assert!` above guarantees `cpu_idx < SMP_MAX_CPUS`, the caller upholds `percpu`
    // validity and exclusive access with interrupts disabled on `cpu_num`, and `PerCpu` is
    // `#[repr(C)]` layout-verified identical to C++ `struct percpu`.
    unsafe {
        RISCV64_PERCPU_ARRAY[cpu_idx].high_level_percpu = percpu;
    }
}

/// Translate a bitmap of CPU numbers to a bitmap of Hart IDs.
pub fn riscv64_cpu_mask_to_hart_mask(mut cmask: cpu_mask_t) -> u64 {
    let mut hmask = 0u64;
    let num_cpus = arch_max_num_cpus();
    let mut cpu = 0u32;
    while cpu < num_cpus && cmask != 0 {
        if (cmask & 1) != 0 {
            let hart = arch_cpu_num_to_hart_id(cpu);
            if hart != INVALID_HART_ID {
                // set the bit in the hart mask
                hmask |= 1u64 << hart;
            }
        }
        cmask >>= 1;
        cpu += 1;
    }
    hmask
}

/// Trigger task rescheduling on the CPUs specified by `mask`.
pub fn arch_mp_reschedule(mask: cpu_mask_t) {
    arch_mp_send_ipi(MpIpiTarget::Mask, mask, MpIpi::Reschedule);
}

/// Send an inter-processor interrupt to the target CPUs.
pub fn arch_mp_send_ipi(target: MpIpiTarget, mut cpu_mask: cpu_mask_t, ipi: MpIpi) {
    // translate the high level target + mask mechanism into just a mask
    match target {
        MpIpiTarget::All => {
            cpu_mask = crate::kernel::mp::get_online_mask();
        }
        MpIpiTarget::AllButLocal => {
            let curr_cpu = arch_curr_cpu_num();
            cpu_mask = crate::kernel::mp::get_online_mask() & !(1u32 << curr_cpu);
        }
        MpIpiTarget::Mask => {}
    }

    // no need to continue if the computed mask is 0
    if cpu_mask == 0 {
        return;
    }

    // Try the pdev based interrupt method first (e.g. AIA / PLIC), otherwise fall
    // back to SBI below.
    // SAFETY: `pdev_interrupt` initializes `ACTIVE_DRIVER` to `DEFAULT_DRIVER` (whose
    // `send_ipi` returns `Err(Status::NOT_SUPPORTED)`), and any PLIC registration occurs once
    // on the boot CPU in `driver_handoff_post_vm` before secondary CPUs start, so no write
    // races with `get_driver()`.
    if unsafe { crate::pdev_interrupt::interrupt_send_ipi(cpu_mask, ipi) }.is_ok() {
        return;
    }

    // Translate the cpu mask to a list of harts: set the hart mask and set the
    // pending ipi bit in the per cpu struct.
    let mut hart_mask = 0u64;
    let mut cmask = cpu_mask;
    let num_cpus = arch_max_num_cpus();
    let mut cpu = 0u32;
    while cpu < num_cpus && cmask != 0 {
        if (cmask & 1) != 0 {
            let hart = arch_cpu_num_to_hart_id(cpu);
            if hart != INVALID_HART_ID {
                // record a pending hart to notify
                hart_mask |= 1u64 << hart;
                // mark the pending ipi in the cpu
                // SAFETY: Bounds checked by `num_cpus` loop condition which is <= SMP_MAX_CPUS.
                unsafe {
                    RISCV64_PERCPU_ARRAY[cpu as usize]
                        .ipi_data
                        .fetch_or(1u32 << (ipi as u8), Ordering::Relaxed);
                }
            }
        }
        cmask >>= 1;
        cpu += 1;
    }

    core::sync::atomic::fence(Ordering::SeqCst);
    let ret = super::sbi::sbi_send_ipi(hart_mask, 0);
    debug_assert!(ret.error == super::sbi::RiscvSbiError::Success);
}

/// Handle a software-triggered supervisor interrupt (cross-CPU IPI).
///
/// Software triggered exceptions are used for cross-cpu calls.
pub fn riscv64_software_exception() {
    // Clear the IPI by clearing the pending software IPI bit.
    // SAFETY: Clear the pending supervisor software interrupt (SSIP) in sip CSR.
    unsafe {
        core::arch::asm!(
            "csrrc zero, sip, {ssip}",
            ssip = in(reg) 1u64 << 1, // RISCV64_CSR_SIP_SSIP
            options(nostack, preserves_flags)
        );
    }
    core::sync::atomic::fence(Ordering::Acquire);

    let percpu_ptr = riscv64_read_percpu_ptr();
    let mut reason = if !percpu_ptr.is_null() {
        // SAFETY: Pointer is validated to be non-null and corresponds to the active percpu block.
        unsafe { (*percpu_ptr).ipi_data.swap(0, Ordering::AcqRel) }
    } else {
        0
    };

    if (reason & (1u32 << (crate::kernel::mp::MpIpi::Reschedule as u8))) != 0 {
        // SAFETY: Called from the supervisor software interrupt handler with interrupts disabled.
        unsafe { crate::kernel::mp::mbx_reschedule_irq() };
        reason &= !(1u32 << (crate::kernel::mp::MpIpi::Reschedule as u8));
    }
    if (reason & (1u32 << (crate::kernel::mp::MpIpi::Generic as u8))) != 0 {
        // SAFETY: Called from the supervisor software interrupt handler with interrupts disabled.
        unsafe { crate::kernel::mp::mbx_generic_irq() };
        reason &= !(1u32 << (crate::kernel::mp::MpIpi::Generic as u8));
    }
    if (reason & (1u32 << (crate::kernel::mp::MpIpi::Interrupt as u8))) != 0 {
        crate::kernel::mp::mbx_interrupt_irq();
        reason &= !(1u32 << (crate::kernel::mp::MpIpi::Interrupt as u8));
    }
    if (reason & (1u32 << (crate::kernel::mp::MpIpi::Halt as u8))) != 0 {
        super::arch::arch_disable_ints();
        core::sync::atomic::fence(Ordering::SeqCst);
        // Park this core in a WFI loop.
        loop {
            // SAFETY: `wfi` only parks the hart until an interrupt is pending. It
            // touches no memory and no registers, hence `nostack, preserves_flags`.
            unsafe { core::arch::asm!("wfi", options(nostack, preserves_flags)) };
        }
    }

    if reason != 0 {
        panic!("RISCV: unhandled ipi cause {:#x}", reason);
    }
}

/// Initialize per-CPU interrupts.
#[unsafe(no_mangle)]
pub extern "C" fn arch_mp_init_percpu() {
    // SAFETY: `pdev_interrupt` initializes `ACTIVE_DRIVER` to `DEFAULT_DRIVER` (whose
    // `init_percpu` is a no-op), and any PLIC registration occurs once on the boot CPU in
    // `driver_handoff_post_vm` before `arch_init` and before secondary CPUs start, so no write
    // races with `get_driver()`.
    unsafe { crate::pdev_interrupt::interrupt_init_percpu() };
}

/// Flush CPU state and halt execution on CPU unplug.
///
/// # Safety
///
/// Must be called in kernel mode on the unplugging CPU's idle/power thread with interrupts
/// disabled (`arch_ints_disabled()`), an initialized current `Thread`, no spinlocks or active
/// `ChainLockTransaction` held, and `flush_done` satisfying [`MpUnplugEvent::signal_raw`]'s safety
/// contract (non-null, properly aligned, pointing to a live, initialized, pinned [`MpUnplugEvent`]
/// with no `&mut` aliases that remains live until the spinlock unlock store inside
/// [`MpUnplugEvent::signal_raw`] is published).
pub unsafe fn arch_flush_state_and_halt(flush_done: *const MpUnplugEvent) -> ! {
    debug_assert!(super::arch::arch_ints_disabled());
    crate::kernel::thread::preempt_disable();
    // SAFETY: Caller guarantees `flush_done` satisfies `MpUnplugEvent::signal_raw`'s safety
    // contract (non-null, properly aligned, live, initialized, pinned, no `&mut` aliases, alive
    // until `signal_raw` publishes its spinlock unlock store) and no spinlocks or active
    // `ChainLockTransaction` are held; signaling it is the last thing this CPU does before
    // halting.
    unsafe {
        MpUnplugEvent::signal_raw(flush_done);
    }
    crate::generic_riscv64::platform::platform_halt_cpu()
}

/// Prepare for CPU unplug.
pub fn arch_mp_prep_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    // we do not allow unplugging the bootstrap processor
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Unplug a secondary CPU.
pub fn arch_mp_cpu_unplug(cpu_id: u32) -> Result<(), Status> {
    // we do not allow unplugging the bootstrap processor
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Hotplug a secondary CPU.
///
/// # Safety
///
/// The caller must invoke this from normal thread context after VM initialization with interrupts
/// enabled and blocking permitted, serialize it with every other start, hotplug, and unplug of
/// `cpu_id`, and ensure `cpu_id` is fully stopped (not still booting, not partway through halting,
/// and with any previous bootstrap `Thread` exited, off `THREAD_LIST` and wait queues, and
/// unreferenced).
pub unsafe fn arch_mp_cpu_hotplug(cpu_id: u32) -> Result<(), Status> {
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() || (cpu_id as usize) >= SMP_MAX_CPUS {
        return Err(Status::INVALID_ARGS);
    }
    if crate::kernel::mp::is_cpu_online(cpu_id) {
        return Err(Status::BAD_STATE);
    }
    let hart_id = arch_cpu_num_to_hart_id(cpu_id);
    if hart_id == INVALID_HART_ID || hart_id == riscv64_boot_hart_id() {
        return Err(Status::BAD_STATE);
    }
    // `riscv64_start_cpu` tears down the CPU's previous bootstrap `KernelStack` and `Thread`, so
    // `cpu_id` must already be stopped before we proceed.
    match crate::generic_riscv64::platform::platform_get_cpu_state(cpu_id) {
        Ok(crate::pdev_power::PowerCpuState::Off | crate::pdev_power::PowerCpuState::Stopped) => {}
        Ok(_) => return Err(Status::BAD_STATE),
        Err(status) => {
            dprintf!(
                INFO,
                "arch_mp_cpu_hotplug: cannot get cpu-{} state (status {})\n",
                cpu_id,
                status.into_raw()
            );
            return Err(status);
        }
    }
    // SAFETY: Caller guarantees normal thread context after VM initialization where blocking is
    // permitted, serialization with all starts, hotplugs, and unplugs of `cpu_id`, and that any
    // previous bootstrap `Thread` for `cpu_id` has exited (off `THREAD_LIST` and wait queues,
    // unreferenced). `0 < cpu_id < SMP_MAX_CPUS`, `!is_cpu_online(cpu_id)`, `hart_id !=
    // INVALID_HART_ID`, `hart_id != riscv64_boot_hart_id()`, and stopped hart state via
    // `platform_get_cpu_state` are all verified above.
    unsafe { riscv64_start_cpu(cpu_id, hart_id) }
}

/// Per-CPU bootstrap `Thread` and `KernelStack` for a secondary CPU.
///
/// `secondary_cpu_init_early` initializes `Thread` in place with an empty `KernelStack` without
/// tearing down any prior stack state, so the bootstrap `KernelStack` is owned here alongside the
/// heap-allocated `Thread` and torn down on the next start of the same CPU.
struct InitThreadSlot {
    thread: *mut Thread,
    stack: KernelStack,
}

impl InitThreadSlot {
    const fn new() -> Self {
        Self { thread: core::ptr::null_mut(), stack: KernelStack::new() }
    }

    /// Tears down the bootstrap stack and deletes the bootstrap `Thread` held in this slot.
    ///
    /// # Safety
    ///
    /// `self.thread` must be null or a `Thread` allocated via `Thread::create_empty_named` that is
    /// no longer executing on `self.stack`, is off all lists and wait queues, and is unreferenced.
    unsafe fn teardown(&mut self) -> Result<(), Status> {
        self.stack.teardown()?;
        let thread = core::mem::take(&mut self.thread);
        // SAFETY: Caller guarantees `thread` is null or an unreferenced `Thread` off all lists and
        // wait queues, and `self.stack` was torn down above.
        unsafe { Thread::delete(thread) };
        Ok(())
    }
}

struct InitThreadSlotArray([UnsafeCell<InitThreadSlot>; SMP_MAX_CPUS - 1]);

impl InitThreadSlotArray {
    const fn new() -> Self {
        Self([const { UnsafeCell::new(InitThreadSlot::new()) }; SMP_MAX_CPUS - 1])
    }

    /// Returns an exclusive reference to slot `idx`.
    ///
    /// # Safety
    ///
    /// `idx` must be less than `SMP_MAX_CPUS - 1`, and the caller must have exclusive access to
    /// slot `idx` for the duration of the returned borrow.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    unsafe fn slot_mut(&self, idx: usize) -> &mut InitThreadSlot {
        debug_assert!(idx < SMP_MAX_CPUS - 1);
        // SAFETY: Caller guarantees `idx < SMP_MAX_CPUS - 1` and exclusive access to slot `idx`.
        unsafe { &mut *self.0[idx].get() }
    }
}

// SAFETY: `InitThreadSlotArray` is module-private and exposes no safe `&self` accessors to its
// `UnsafeCell` elements; callers synchronize all element access through its `unsafe` accessors.
unsafe impl Sync for InitThreadSlotArray {}

/// One for each secondary CPU, indexed by `(cpu_num - 1)`.
///
/// Accessed exclusively from [`riscv64_start_cpu`], whose callers serialize all starts, hotplugs,
/// and unplugs for a given `cpu_num`.
static INIT_THREAD: InitThreadSlotArray = InitThreadSlotArray::new();

/// Provides the first kernel code to run on a secondary CPU.
///
/// That code is entered from SBI with the MMU disabled and just two registers to bootstrap from:
/// `a0` holds the hart ID, and `a1` holds a "context" value. This object's physical address is
/// used as that context value.
#[repr(C)]
struct PhysicalBootstrap {
    /// Initial identity-mapping for the low half allows continuing to the next instruction after
    /// installing `satp`, while full kernel virtual space in the high half allows jumping to
    /// [`Self::virtual_entry`].
    satp: u64,
    entry: u64,
    ra: u64,
    sp: u64,
    /// Always zero if `#[cfg(not(sanitize = "shadow-call-stack"))]`.
    gp: u64,
    tp: u64,
    cpu_num: u32,
}

zr::static_assert!(core::mem::size_of::<PhysicalBootstrap>() <= page::SIZE);

impl PhysicalBootstrap {
    /// Creates the [`PhysicalBootstrap`] for a secondary CPU to bootstrap into running as the
    /// given [`Thread`] on `stack` with logical CPU number `cpu_num`.
    ///
    /// The object resides at the top of `stack`. It is never explicitly destroyed, and is
    /// implicitly consumed when the new CPU starts running: that CPU reads its values in
    /// [`Self::sbi_entry`] assembly code before clobbering the space as its own stack when it
    /// enters [`Self::virtual_entry`].
    ///
    /// # Safety
    ///
    /// `thread_ptr` must be a freshly allocated, exclusively owned [`Thread`], `stack` must be an
    /// initialized, page-aligned, exclusively owned kernel stack whose mapping is populated and
    /// pinned, and `cpu_num` must be the target secondary CPU number.
    unsafe fn create(
        thread_ptr: *mut Thread,
        stack: &KernelStack,
        cpu_num: cpu_num_t,
    ) -> *mut Self {
        let top = stack.top();
        assert!(top != 0 && page::is_aligned(top));
        let storage = with_exposed_provenance_mut::<Self>(top).wrapping_sub(1);

        // SAFETY: Caller guarantees `thread_ptr` is a live `Thread`; `&raw const` computes the
        // address of `ArchThread::sp` (the thread pointer location) without reading it, and
        // exposes the allocation's provenance for `current_get()` on the secondary hart.
        let tp = unsafe {
            let arch = super::thread::thread_arch(thread_ptr.cast());
            (&raw const (*arch).sp).expose_provenance() as u64
        };
        #[cfg(sanitize = "shadow-call-stack")]
        let gp = stack.shadow_call_base() as u64;
        #[cfg(not(sanitize = "shadow-call-stack"))]
        let gp = 0;

        let bootstrap = Self {
            satp: super::mmu::riscv64_bootstrap_satp(),
            entry: (Self::virtual_entry as *const ()).addr() as u64,
            ra: (Self::virtual_entry_failure as *const ()).addr() as u64,
            sp: top as u64,
            gp,
            tp,
            cpu_num,
        };

        // SAFETY: `top` is non-zero and page-aligned and `size_of::<Self>() <= page::SIZE`, so
        // `storage` is aligned and lies wholly within the last page of the newly mapped,
        // exclusively owned kernel stack. A volatile write prevents the compiler from eliding
        // stores that will be read by the secondary hart in `sbi_entry` with the MMU off.
        unsafe { storage.write_volatile(bootstrap) };
        storage
    }

    /// Returns the physical code address to give SBI as the entry point, while giving it the
    /// physical address of a [`PhysicalBootstrap`] object as the context (`a1`) value.
    fn sbi_entry_paddr() -> PAddr {
        // Translate the kernel code address to a physical address.
        // This part really could be done once and cached.
        // SAFETY: `sbi_entry` is code in the kernel load image inside
        // `[__executable_start, __data_end)`.
        unsafe { kernel_physical_address_of((Self::sbi_entry as *const ()).addr()) }
    }

    /// Assembly entry point whose physical address is where a secondary CPU starts from SBI.
    ///
    /// SBI passes the hart ID in `a0` and the context value in `a1` (the physical address of the
    /// [`PhysicalBootstrap`] object). While the MMU is still disabled, it loads all essential
    /// register values directly from that physical address, including the `satp` to enable the MMU
    /// and the virtual address to jump to. The effect is to call [`Self::virtual_entry`] with all
    /// ABI and argument registers in place and return address [`Self::virtual_entry_failure`].
    ///
    /// [`Self::virtual_entry`] takes the hart ID in `a0` (where SBI left it) and `cpu_num_t` in
    /// `a1`. This trampoline loads all ABI registers using `a2..a3` as scratch, sets `ra` as if by
    /// a normal call, loads `satp` with the required fence, loads `cpu_num_t` into `a1` last (as
    /// `a1` held the physical address of [`PhysicalBootstrap`]), resets `s11` (`percpu_ptr`) to
    /// zero so no incoming garbage remains before initialization, and jumps to the entry point.
    ///
    /// # Safety
    ///
    /// Must only be entered by SBI HSM hart start with the MMU and interrupts disabled, `a0` set
    /// to this hart's ID, and `a1` set to the aligned physical address of a single-page-contained,
    /// initialized [`PhysicalBootstrap`] whose fields satisfy [`Self::virtual_entry`]'s safety
    /// contract.
    // SAFETY: `#[unsafe(naked)]` emits the raw assembly trampoline with no prologue or stack use.
    #[unsafe(naked)]
    unsafe extern "C" fn sbi_entry(_hart_id: u64, _bootstrap: *const Self) -> ! {
        core::arch::naked_asm!(
            ".cfi_startproc",
            ".cfi_def_cfa zero, 0",
            ".cfi_return_column ra",
            ".cfi_undefined ra",
            "ld a2, {offsetof_satp}(a1)",
            "ld a3, {offsetof_entry}(a1)",
            "ld ra, {offsetof_ra}(a1)",
            "ld sp, {offsetof_sp}(a1)",
            "ld gp, {offsetof_gp}(a1)",
            "ld tp, {offsetof_tp}(a1)",
            "lw a1, {offsetof_cpu_num}(a1)",
            "mv s11, zero",
            "csrw satp, a2",
            "sfence.vma",
            "jr a3",
            ".cfi_endproc",
            offsetof_satp = const offset_of!(Self, satp),
            offsetof_entry = const offset_of!(Self, entry),
            offsetof_ra = const offset_of!(Self, ra),
            offsetof_sp = const offset_of!(Self, sp),
            offsetof_gp = const offset_of!(Self, gp),
            offsetof_tp = const offset_of!(Self, tp),
            offsetof_cpu_num = const offset_of!(Self, cpu_num),
        );
    }

    /// Used as the return address for calling [`Self::virtual_entry`], so it runs if that ever
    /// returns. If a secondary CPU had some problem, it just spins in place in hopes that another
    /// CPU can usefully diagnose what went wrong.
    #[cold]
    extern "C" fn virtual_entry_failure() -> ! {
        loop {
            // SAFETY: Parks this hart in place after an unexpected return from `virtual_entry`.
            unsafe { core::arch::asm!("wfi", options(nostack)) };
        }
    }

    /// First thing a secondary CPU runs with a virtual address PC, called from
    /// [`Self::sbi_entry`]. It is never expected to return, but is allowed to.
    ///
    /// # Safety
    ///
    /// Must only be entered via [`Self::sbi_entry`] on secondary hart `hart_id` (which must fit in
    /// `hart_id_t`) assigned to `cpu_num` (`0 < cpu_num < SMP_MAX_CPUS`), with interrupts
    /// disabled, `sp`/`gp`/`tp` pointing to this CPU's freshly allocated bootstrap [`Thread`] and
    /// stacks, `s11 == 0`, and after boot CPU early thread/VM/init setup has completed.
    // Takes `hart_id` as `u64` because SBI passes the 64-bit unsigned hart ID in `a0` and
    // `sbi_entry` tail-jumps directly here without sign-extending `a0` for the LP64 `u32` ABI.
    unsafe extern "C" fn virtual_entry(hart_id: u64, cpu_num: cpu_num_t) {
        let hart_id = hart_id as hart_id_t;
        super::arch::riscv64_init_percpu();
        riscv64_mp_early_init_percpu(hart_id, cpu_num);
        super::mmu::riscv64_mmu_early_init_percpu();

        // The `tp` is already set, though not all of `arch_thread` is initialized yet.
        // SAFETY: Caller guarantees `tp` points to this CPU's freshly allocated bootstrap `Thread`
        // with interrupts disabled, and early boot setup on CPU 0 has completed.
        unsafe { secondary_cpu_init_early(current_get()) };

        // Run early secondary CPU init routines up to the threading level.
        // SAFETY: This CPU's bootstrap thread is installed and threading has not started yet.
        unsafe {
            lk_init_level(
                LkInitFlags::SecondaryCpus,
                LK_INIT_LEVEL_EARLIEST,
                LkInitLevel(LK_INIT_LEVEL_THREADING.0 - 1),
            );
        }

        arch_mp_init_percpu();

        dprintf!(INFO, "RISCV: Secondary CPU {} running on hart ID {}\n", cpu_num, hart_id);

        // Should not return upon success.
        // SAFETY: This CPU runs on its bootstrap stack with interrupts disabled.
        unsafe { lk_secondary_cpu_entry() };

        // The return address just enters `virtual_entry_failure()`, defined above.
    }
}

/// Translates a kernel stack virtual address to its physical address.
///
/// The `vaddr` on a kernel thread stack is in some arbitrary virtual mapping, but that mapping is
/// fully populated and pinned and will not be changing now.
fn stack_paddr(vaddr: usize) -> PAddr {
    VmAspace::kernel_aspace()
        .arch_aspace()
        .query(vaddr)
        .unwrap_or_else(|status| {
            panic!("bad kernel stack vaddr {:#x}: error {}", vaddr, status.into_raw());
        })
        .0
}

/// Start the secondary CPU `cpu_num` on hart `hart_id`: allocates its bootstrap thread and stack
/// and asks the SEE to start the hart. Returns once the hart has been asked to start, not once it
/// is up.
///
/// # Safety
///
/// - Must be called from normal thread context after VM, MMU, `thread_lists_init`, and
///   `lk_init_secondary_cpus` initialization have completed, where blocking is permitted (for
///   `KernelStack` VMAR teardown/init and heap allocation).
/// - `cpu_num` must be a valid secondary CPU index (`0 < cpu_num < SMP_MAX_CPUS`), and `hart_id`
///   must identify a stopped secondary hart (`hart_id != riscv64_boot_hart_id()`).
/// - `cpu_num` must be fully stopped (not running on its previous bootstrap `Thread` or
///   `KernelStack`), and any previous bootstrap `Thread` for `cpu_num` must have exited (off
///   `THREAD_LIST` and wait queues, unreferenced) so deleting it is sound.
/// - The caller must serialize this call with all other starts, hotplugs, and unplugs of `cpu_num`.
pub unsafe fn riscv64_start_cpu(cpu_num: cpu_num_t, hart_id: hart_id_t) -> Result<(), Status> {
    ltracef!("cpu {}, hart {}\n", cpu_num, hart_id);

    if cpu_num == 0 || (cpu_num as usize) >= SMP_MAX_CPUS || hart_id == riscv64_boot_hart_id() {
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: `0 < cpu_num < SMP_MAX_CPUS` was checked above, so `(cpu_num as usize) - 1 <
    // SMP_MAX_CPUS - 1`, and the caller serializes all starts, hotplugs, and unplugs of `cpu_num`.
    let slot = unsafe { INIT_THREAD.slot_mut((cpu_num as usize) - 1) };

    // Tear down the bootstrap stack and thread from a previous start of this CPU, if any.
    // SAFETY: Caller guarantees `cpu_num` is fully stopped (not executing on `slot.stack`) and any
    // previous bootstrap `Thread` has exited, is off all lists and wait queues, and is
    // unreferenced.
    unsafe { slot.teardown()? };

    // Allocate the thread and its stack.
    let mut name = StringBuffer::<ZX_MAX_NAME_LEN>::new();
    let _ = write!(name, "Start CPU {} hart {}", cpu_num, hart_id);
    let thread_ptr = Thread::create_empty_named(&name).ok_or(Status::NO_MEMORY)?.as_ptr();
    let mut cleanup_thread = zr::defer(|| {
        // SAFETY: `thread_ptr` was allocated by `Thread::create_empty_named`, has not been handed
        // off to a running CPU (because `cleanup_thread.cancel()` has not run), and has not been
        // deleted.
        unsafe { Thread::delete(thread_ptr) };
    });

    let mut stack = KernelStack::new();
    stack.init()?;

    // Build the new CPU's bootstrap data structure, temporarily using the memory that will become
    // its new stack. The trampoline code in `PhysicalBootstrap::sbi_entry()` and that bit of
    // memory will be used via physical addresses to trampoline into a call to `virtual_entry` in a
    // mostly-normal kernel environment.
    // SAFETY: `thread_ptr` is freshly allocated and exclusively owned, and `stack` was just
    // initialized with pinned, page-aligned kernel stack mappings.
    let bootstrap_ptr = unsafe { PhysicalBootstrap::create(thread_ptr, &stack, cpu_num) };
    let entry_paddr = PhysicalBootstrap::sbi_entry_paddr();
    let context = stack_paddr(bootstrap_ptr.addr());

    // Issue a memory barrier before starting the new CPU, to ensure previous stores made on this
    // CPU will be visible to the new CPU's entry point code.
    core::sync::atomic::fence(Ordering::Release);

    // Tell SBI to start the secondary CPU.
    dprintf!(
        INFO,
        concat!(
            "RISCV: Start CPU {} hart ID {} ",
            "context {{{{{{data:{:#x}}}}}}} entry {{{{{{pc:{:#x}}}}}}}\n",
        ),
        cpu_num,
        hart_id,
        u64::from(context),
        u64::from(entry_paddr)
    );
    if let Err(status) =
        power_cpu_on(u64::from(hart_id), u64::from(entry_paddr), u64::from(context))
    {
        core::hint::cold_path();
        kernel_oops!(
            "RISCV: Cannot start secondary CPU {}, hart ID {}: error {}\n",
            cpu_num,
            hart_id,
            status.into_raw()
        );
        return Err(status);
    }

    cleanup_thread.cancel();
    slot.thread = thread_ptr;
    slot.stack = stack;
    Ok(())
}
