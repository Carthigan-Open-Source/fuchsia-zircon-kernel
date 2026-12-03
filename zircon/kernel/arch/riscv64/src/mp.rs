// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Multi-Processing (MP) and CPU topology support for RISC-V 64.

use crate::kernel::mp::{MpIpi, MpIpiTarget, MpUnplugEvent, SMP_MAX_CPUS};
use crate::kernel::types::{cpu_mask_t, cpu_num_t};
use core::mem;
use core::sync::atomic::{AtomicU32, Ordering};
use debug::dprintf;
use zx_status::Status;

/// A physical RISC-V hart id, as opposed to a logical `cpu_num_t`.
#[allow(non_camel_case_types)]
type hart_id_t = u32;

unsafe extern "C" {
    pub static mut riscv64_num_cpus: u32;
}

/// Per-CPU structure aligned on the architectural cache line boundary (64 bytes).
type Riscv64Percpu = riscv64_mp_bindings::riscv64_percpu;
// Ensure Riscv64Percpu layout matches the C++ struct layout.
const _: () = {
    assert!(core::mem::size_of::<Riscv64Percpu>() == 128);
    assert!(core::mem::align_of::<Riscv64Percpu>() == 64);
    assert!(core::mem::offset_of!(Riscv64Percpu, in_restricted_mode) == 24);
    assert!(core::mem::offset_of!(Riscv64Percpu, ipi_data) == 64);
};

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
pub static mut RISCV64_PERCPU_ARRAY: [Riscv64Percpu; SMP_MAX_CPUS] = [const {
    Riscv64Percpu {
        cpu_num: 0,
        hart_id: 0,
        blocking_disallowed: 0,
        num_spinlocks: 0,
        high_level_percpu: core::ptr::null_mut(),
        in_restricted_mode: 0,
        // SAFETY: Padding bytes are validly zero.
        __bindgen_padding_0: unsafe { mem::zeroed() },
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
pub fn riscv64_read_percpu_ptr() -> *mut Riscv64Percpu {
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

/// Get the maximum number of detected CPUs.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_max_num_cpus() -> u32 {
    // SAFETY: `riscv64_num_cpus` is the C++ global defined in mp.cc. It is written
    // once during topology discovery on the boot CPU, before any secondary hart is
    // started, and only read afterwards -- the same unsynchronized access the C++
    // `arch_max_num_cpus`/`arch_set_num_cpus` inlines perform.
    unsafe { riscv64_num_cpus }
}

/// Set the number of active/detected CPUs.
#[inline(always)]
pub fn arch_set_num_cpus(cpu_count: u32) {
    // SAFETY: `riscv64_num_cpus` is the C++ global defined in mp.cc. It is written
    // once during topology discovery on the boot CPU, before any secondary hart is
    // started, and only read afterwards -- the same unsynchronized access the C++
    // `arch_max_num_cpus`/`arch_set_num_cpus` inlines perform.
    unsafe { riscv64_num_cpus = cpu_count };
}

/// Registers the physical Hart ID for logical CPU `cpu_num`.
pub fn arch_register_hart(cpu_num: cpu_num_t, hart_id: hart_id_t) {
    let cpu_idx = cpu_num as usize;
    assert!(cpu_idx < SMP_MAX_CPUS);
    CPU_TO_HART_MAP[cpu_idx].store(hart_id, Ordering::Release);
}

/// Translate a logical CPU number to its physical Hart ID, or [`INVALID_HART_ID`] if unregistered
/// or out of range.
#[unsafe(no_mangle)]
pub extern "C" fn arch_cpu_num_to_hart_id(cpu_num: cpu_num_t) -> hart_id_t {
    if (cpu_num as usize) < SMP_MAX_CPUS {
        CPU_TO_HART_MAP[cpu_num as usize].load(Ordering::Acquire)
    } else {
        INVALID_HART_ID
    }
}

/// Get the boot CPU's physical Hart ID.
#[unsafe(no_mangle)]
pub extern "C" fn riscv64_boot_hart_id() -> hart_id_t {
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
#[unsafe(no_mangle)]
pub extern "C" fn riscv64_curr_hart_id() -> hart_id_t {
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
#[unsafe(no_mangle)]
pub extern "C" fn riscv64_mp_early_init_percpu(hart_id: hart_id_t, cpu_num: cpu_num_t) {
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
        RISCV64_PERCPU_ARRAY[cpu_idx].high_level_percpu =
            percpu.cast::<riscv64_mp_bindings::percpu>();
    }
}

/// Translate a bitmap of CPU numbers to a bitmap of Hart IDs.
#[unsafe(no_mangle)]
pub extern "C" fn riscv64_cpu_mask_to_hart_mask(mut cmask: cpu_mask_t) -> u64 {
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
#[unsafe(no_mangle)]
pub extern "C" fn arch_mp_reschedule(mask: cpu_mask_t) {
    arch_mp_send_ipi(MpIpiTarget::Mask, mask, MpIpi::Reschedule);
}

/// Send an inter-processor interrupt to the target CPUs.
#[unsafe(no_mangle)]
pub extern "C" fn arch_mp_send_ipi(target: MpIpiTarget, mut cpu_mask: cpu_mask_t, ipi: MpIpi) {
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
#[unsafe(no_mangle)]
pub extern "C" fn riscv64_software_exception() {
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
#[unsafe(no_mangle)]
pub extern "C" fn arch_mp_prep_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    // we do not allow unplugging the bootstrap processor
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Unplug a secondary CPU.
#[unsafe(no_mangle)]
pub extern "C" fn arch_mp_cpu_unplug(cpu_id: u32) -> Result<(), Status> {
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_mp_cpu_hotplug(cpu_id: u32) -> Result<(), Status> {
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

/// Start the secondary CPU `cpu_num` on hart `hart_id`: allocates its bootstrap
/// thread and stack and asks the SEE to start the hart.  Returns once the hart
/// has been asked to start, not once it is up.
///
/// # Safety
///
/// - Must be called from normal thread context after VM initialization where blocking is permitted
///   (for `KernelStack` VMAR teardown/init and heap allocation).
/// - `cpu_num` must be a valid secondary CPU index (`0 < cpu_num < SMP_MAX_CPUS`), and `hart_id`
///   must identify a stopped secondary hart (`hart_id != riscv64_boot_hart_id()`).
/// - `cpu_num` must be fully stopped (not running on its previous bootstrap `Thread` or
///   `KernelStack`), and any previous bootstrap `Thread` for `cpu_num` must have exited (off
///   `THREAD_LIST` and wait queues, unreferenced) so deleting it is sound.
/// - The caller must serialize this call with all other starts, hotplugs, and unplugs of `cpu_num`.
pub unsafe fn riscv64_start_cpu(cpu_num: cpu_num_t, hart_id: hart_id_t) -> Result<(), Status> {
    unsafe extern "C" {
        fn riscv64_start_cpu(cpu_num: cpu_num_t, hart_id: hart_id_t) -> Result<(), Status>;
    }
    // SAFETY: Caller guarantees normal thread context after VM initialization with blocking
    // permitted, valid secondary `cpu_num` and stopped secondary `hart_id`, exited unreferenced
    // previous bootstrap `Thread`, and serialization with all starts, hotplugs, and unplugs of
    // `cpu_num`.
    unsafe { riscv64_start_cpu(cpu_num, hart_id) }
}
