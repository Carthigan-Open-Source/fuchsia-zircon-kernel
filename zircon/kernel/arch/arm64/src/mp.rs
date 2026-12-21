// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! arm64 multiprocessor support: CPU topology, IPIs, CPU hotplug and per-CPU state (reached
//! through the fixed x20 register).

use super::feature::{MPIDR_EL1_RAW, arm64_microarch, midr_to_microarch};
use super::secondary::{arm64_create_secondary_stack, arm64_free_secondary_stack};
use crate::generic_arm::{platform_get_cpu_state, platform_start_cpu};
use crate::kernel::mp::{MpIpi, MpIpiTarget, MpUnplugEvent, SMP_MAX_CPUS};
use crate::kernel::percpu::PerCpu;
use crate::kernel::types::{INVALID_CPU, cpu_mask_t, cpu_num_t, mask_all_but_one};
use crate::pdev_power::PowerCpuState;
use arm64_asm_bindings::{
    PERCPU_CPU_NUM_OFFSET, PERCPU_HIGH_LEVEL_PERCPU_OFFSET, PERCPU_IN_RESTRICTED_MODE,
};
use core::arch::asm;
use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};
use debug::{dprintf, ltracef};
use libarch::arm64::{MIDR_EL1, MultiprocessorAffinityRegister as Mpidr};
use zx_status::Status;

const LOCAL_TRACE: u32 = 0;

/// Mask selecting the four `MPIDR_EL1` affinity fields (`Aff3..Aff0`).
pub(super) const ARM64_MPIDR_MASK: u64 =
    Mpidr::AFF3_MASK | Mpidr::AFF2_MASK | Mpidr::AFF1_MASK | Mpidr::AFF0_MASK;

/// Per-CPU structure, pointed to by the fixed `x20` register while in kernel mode.
///
/// Aligned on the maximum architectural cache line to avoid cache line sharing between CPUs.
/// Field offsets shared with assembly and C++ inline helpers are validated against
/// `<arch/arm64/mp.h>`.
#[repr(C, align(64))]
pub(super) struct Arm64Percpu {
    /// Logical CPU number.
    pub cpu_num: cpu_num_t,

    /// Whether blocking is disallowed. See [`arch_blocking_disallowed`].
    pub blocking_disallowed: u32,

    /// Number of spinlocks currently held.
    pub num_spinlocks: u32,

    /// Microarchitecture of this CPU (an [`arm64_microarch`] discriminant).
    pub microarch: u32,

    /// True if the branch predictor should be invalidated during context switch to mitigate
    /// Spectre V2 attacks.
    pub should_invalidate_bp_on_context_switch: bool,

    /// True if the branch predictor should be invalidated on suspicious entries to EL1 from EL0 to
    /// mitigate Spectre V2 attacks.
    pub should_invalidate_bp_on_el0_exception: bool,

    /// Pointer providing fast access to the high-level arch-agnostic per-CPU struct.
    pub high_level_percpu: *mut PerCpu,

    /// Flag to track that we're in restricted mode.
    pub in_restricted_mode: u32,
}

zr::static_assert!(size_of::<Arm64Percpu>() == 64);
zr::static_assert!(align_of::<Arm64Percpu>() == super::MAX_CACHE_LINE);
zr::static_assert!(offset_of!(Arm64Percpu, cpu_num) == PERCPU_CPU_NUM_OFFSET as usize);
zr::static_assert!(
    offset_of!(Arm64Percpu, high_level_percpu) == PERCPU_HIGH_LEVEL_PERCPU_OFFSET as usize
);
zr::static_assert!(
    offset_of!(Arm64Percpu, in_restricted_mode) == PERCPU_IN_RESTRICTED_MODE as usize
);

// Use the x20 register to always point at the local cpu structure for fast access.
// x20 is the first available callee-saved register that clang will allow to be marked
// as fixed (via -ffixed-x20 command line, +reserve-x20 for Rust). Since it's callee saved
// when making firmware calls to PSCI or SMCC the register will be naturally saved and restored.

/// Points x20 at `percpu`, the calling CPU's `arm64_percpu`.
///
/// # Safety
///
/// `percpu` must point at the calling CPU's element of `ARM64_PERCPU_ARRAY`. C++, assembly and
/// `read_percpu_field!` / `write_percpu_field!` dereference x20 from then on.
#[inline(always)]
unsafe fn arm64_write_percpu_ptr(percpu: *mut Arm64Percpu) {
    // SAFETY: x20 is reserved (`+reserve-x20`), so the compiler never allocates it and this write
    // clobbers nothing it tracks. The caller guarantees that `percpu` is the calling CPU's element.
    // The block is not `nomem`, so the compiler keeps it in order with the stores that set up the
    // element.
    unsafe {
        asm!("mov x20, {percpu}", percpu = in(reg) percpu, options(nostack, preserves_flags));
    }
}

/// Returns x20, the calling CPU's `arm64_percpu` once `arm64_init_percpu_early()` has run on it.
#[inline(always)]
pub(super) fn arm64_read_percpu_ptr() -> *mut Arm64Percpu {
    let percpu: *mut Arm64Percpu;
    // SAFETY: Copying the reserved x20 into an output register reads no memory and clobbers
    // nothing. The block is not `pure`, so each call reads x20 afresh.
    unsafe {
        asm!("mov {percpu}, x20", percpu = lateout(reg) percpu, options(nostack, preserves_flags));
    }
    percpu
}

/// A type that an `arm64_percpu` field has, with the load and store instruction of its width.
///
/// # Safety
///
/// `read` and `write` must each be a single load or store of `size_of::<Self>()` bytes at
/// `x20 + OFFSET`, in an `asm!` block with none of the `pure`, `nomem` or `readonly` options (see
/// below).
pub(super) unsafe trait PercpuField: Copy {
    /// Loads the field at `OFFSET` of the calling CPU's `arm64_percpu`.
    ///
    /// # Safety
    ///
    /// `OFFSET` must be the offset of a field of type `Self` in `Arm64Percpu`, and x20 must point
    /// at the calling CPU's `arm64_percpu`, as it does once `arm64_init_percpu_early()` has run on
    /// that CPU.
    unsafe fn read<const OFFSET: usize>() -> Self;

    /// Stores `value` to the field at `OFFSET` of the calling CPU's `arm64_percpu`.
    ///
    /// # Safety
    ///
    /// As for `read`. Also, `value` must be valid for the field: C++ and assembly read these fields
    /// and rely on what they hold. No Rust reference to the field may be live.
    unsafe fn write<const OFFSET: usize>(value: Self);
}

// None of the loads and stores below is `pure`, to force a read of the field to
// make sure the compiler always emits a read when asked and does not cache a copy
// between.  For the same reason, this can't be done via a copy of the percpu
// pointer, since the compiler could copy x20 into another register and access it
// after a reschedule.  None is `nomem` or `readonly` either, so the compiler treats
// each as touching memory and keeps it in order with the spinlock acquire and
// release around it, as clang does for the C++ `__asm__ volatile` accessors.

// SAFETY: Each method is one `ldr w`/`str w` at `x20 + OFFSET`, and its `asm!` options are only
// `nostack` and `preserves_flags`, so it is neither `pure`, `nomem` nor `readonly`.
unsafe impl PercpuField for u32 {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn read<const OFFSET: usize>() -> Self {
        let value: u32;
        // SAFETY: The caller guarantees that x20 points at the calling CPU's `arm64_percpu` (it is
        // reloaded on exception entry and never allocated by the compiler) and that a `u32` field
        // is at `OFFSET`.
        unsafe {
            asm!(
                "ldr {value:w}, [x20, #{offset}]",
                value = lateout(reg) value,
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
        value
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn write<const OFFSET: usize>(value: Self) {
        // SAFETY: As in `read`, the store hits the calling CPU's `u32` field at `OFFSET`. The
        // caller guarantees that `value` is valid for that field and that no Rust reference to it
        // is live.
        unsafe {
            asm!(
                "str {value:w}, [x20, #{offset}]",
                value = in(reg) value,
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
    }
}

// The `ldr` instruction is 64 bits or 32 bits depending on the register name
// used.  All the load instructions for sizes smaller than 64 bits use the
// 32-bit register form, but sizes smaller than 32 bits have their own load
// instructions: `ldrh` for 16 bits, `ldrb` for 8 bits.  These still write a
// full 32-bit register, so the output operand is u32.  Narrow the result to
// the actual value type.
//
// The `str` instruction is 64 bits or 32 bits depending on the register name
// used.  All the store instructions for sizes smaller than 64 bits use the
// 32-bit register form, but sizes smaller than 32 bits have their own store
// instructions: `strh` for 16 bits, `strb` for 8 bits.  In all cases the
// "unused" bits of the register are ignored.  But just in case, zero-extend
// the value from its actual bit width up to u32 since the asm operand
// uses u32 to reflect that the 32-bit operand register appears in asm.

// SAFETY: Each method is one `ldrb`/`strb` at `x20 + OFFSET`, and its `asm!` options are only
// `nostack` and `preserves_flags`, so it is neither `pure`, `nomem` nor `readonly`.
unsafe impl PercpuField for bool {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn read<const OFFSET: usize>() -> Self {
        let value: u32;
        // SAFETY: As in the `u32` impl, x20 points at the calling CPU's `arm64_percpu`, and the
        // caller guarantees that a `bool` field is at `OFFSET`.
        unsafe {
            asm!(
                "ldrb {value:w}, [x20, #{offset}]",
                value = lateout(reg) value,
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
        // Comparing rather than reinterpreting the byte yields a valid `bool` whatever the field
        // holds.
        value != 0
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn write<const OFFSET: usize>(value: Self) {
        // SAFETY: As in `read`, the store hits the calling CPU's `bool` field at `OFFSET`. The
        // caller guarantees that no Rust reference to it is live; 0 and 1 are both valid for it.
        unsafe {
            asm!(
                "strb {value:w}, [x20, #{offset}]",
                value = in(reg) u32::from(value),
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
    }
}

// SAFETY: Each method is one 64-bit `ldr`/`str` at `x20 + OFFSET`, and its `asm!` options are
// only `nostack` and `preserves_flags`, so it is neither `pure`, `nomem` nor `readonly`.
unsafe impl<T> PercpuField for *mut T {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn read<const OFFSET: usize>() -> Self {
        let value: *mut T;
        // SAFETY: As in the `u32` impl, x20 points at the calling CPU's `arm64_percpu`, and the
        // caller guarantees that a pointer field is at `OFFSET`. The load is a read of the pointer
        // the field holds, so `value` has the provenance stored there.
        unsafe {
            asm!(
                "ldr {value}, [x20, #{offset}]",
                value = lateout(reg) value,
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
        value
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    unsafe fn write<const OFFSET: usize>(value: Self) {
        // SAFETY: As in `read`, the store hits the calling CPU's pointer field at `OFFSET`. The
        // caller guarantees that `value` is valid for that field and that no Rust reference to it
        // is live.
        unsafe {
            asm!(
                "str {value}, [x20, #{offset}]",
                value = in(reg) value,
                offset = const OFFSET,
                options(nostack, preserves_flags),
            );
        }
    }
}

/// Reads the field of type `T` at `OFFSET` of the calling CPU's `arm64_percpu`.
/// `read_percpu_field!` derives both from a field name.
///
/// # Safety
///
/// `OFFSET` must be the offset of the field that `_field` projects to, and x20 must point at the
/// calling CPU's `arm64_percpu` (see `PercpuField::read`).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub(super) unsafe fn arm64_read_percpu_field<T: PercpuField, const OFFSET: usize>(
    _field: fn(&Arm64Percpu) -> &T,
) -> T {
    const { assert!((OFFSET & (align_of::<T>() - 1)) == 0, "Bad offset alignment") };
    // SAFETY: The caller guarantees that `OFFSET` is the offset of a `T` field and that x20 points
    // at the calling CPU's `arm64_percpu`.
    unsafe { T::read::<OFFSET>() }
}

/// Writes `value` to the field of type `T` at `OFFSET` of the calling CPU's `arm64_percpu`.
/// `write_percpu_field!` derives both from a field name.
///
/// # Safety
///
/// `OFFSET` must be the offset of the field that `_field` projects to, and x20 must point at the
/// calling CPU's `arm64_percpu` (see `PercpuField::read`). `value` must be valid for that field:
/// C++ and assembly read it and rely on what it holds (C++ indexes per-CPU arrays with `cpu_num`,
/// for example). No Rust reference to the field may be live.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub(super) unsafe fn arm64_write_percpu_field<T: PercpuField, const OFFSET: usize>(
    _field: fn(&Arm64Percpu) -> &T,
    value: T,
) {
    const { assert!((OFFSET & (align_of::<T>() - 1)) == 0, "Bad offset alignment") };
    // SAFETY: The caller guarantees that `OFFSET` is the offset of a `T` field, that x20 points at
    // the calling CPU's `arm64_percpu`, that `value` is valid for the field and that no reference
    // to the field is live.
    unsafe { T::write::<OFFSET>(value) }
}

/// Reads `field` of the calling CPU's `arm64_percpu` with one load through x20, in the width of
/// the field's type.
macro_rules! read_percpu_field {
    ($field:ident) => {
        // SAFETY: The offset and the projection both name `$field`. x20 points at the calling CPU's
        // `Arm64Percpu`, matching C++'s `arm64_read_percpu_field`.
        unsafe {
            $crate::arch_rs::arm64::mp::arm64_read_percpu_field::<
                _,
                { core::mem::offset_of!($crate::arch_rs::arm64::mp::Arm64Percpu, $field) },
            >(|percpu| &percpu.$field)
        }
    };
}
pub(super) use read_percpu_field;

/// Writes `value` to `field` of the calling CPU's `arm64_percpu` with one store through x20, in
/// the width of the field's type.
///
/// Expands to a call of the `unsafe fn` `arm64_write_percpu_field`, whose offset and projection
/// both name `field`. The caller's `unsafe` block answers for the rest of its contract: that x20
/// points at the calling CPU's `arm64_percpu`, that `value` is valid for `field`, and that no Rust
/// reference to `field` is live. Rust code reaches `arm64_percpu` fields only through these
/// macros, which form no reference to one.
macro_rules! write_percpu_field {
    ($field:ident, $value:expr) => {
        $crate::arch_rs::arm64::mp::arm64_write_percpu_field::<
            _,
            { core::mem::offset_of!($crate::arch_rs::arm64::mp::Arm64Percpu, $field) },
        >(|percpu| &percpu.$field, $value)
    };
}
pub(super) use write_percpu_field;

/// Return a pointer to the high-level percpu struct for the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_get_curr_percpu() -> *mut PerCpu {
    read_percpu_field!(high_level_percpu)
}

/// Returns the number of the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_curr_cpu_num() -> cpu_num_t {
    read_percpu_field!(cpu_num)
}

/// Returns the number of spinlocks held on the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn num_spinlocks_held() -> u32 {
    read_percpu_field!(num_spinlocks)
}

/// Sets the calling CPU's flag that tracks whether it is in restricted mode.
///
/// # Safety
///
/// The caller must ensure that:
/// - `x20` already points to the calling CPU's initialized `arm64_percpu` (after
///   `arm64_init_percpu_early`).
/// - Either `restricted` matches the current (or incoming, during context switch) thread's
///   restricted-mode state (setting `true` causes exception/syscall entry assembly to dispatch to
///   restricted-mode handling, which requires a valid bound `RestrictedState`), or the caller runs
///   pinned on the current CPU with interrupts disabled and restores the original flag before
///   unmasking interrupts/exceptions or returning to user mode.
#[inline(always)]
pub unsafe fn arch_set_restricted_flag(restricted: bool) {
    // SAFETY: Caller guarantees `x20` points to the calling CPU's initialized `arm64_percpu` and
    // that `restricted` upholds the restricted-mode assembly dispatch invariant. `exceptions.S`
    // reads `in_restricted_mode` as zero or nonzero, and the value is 0 or 1. Rust forms no
    // reference to the field.
    unsafe { write_percpu_field!(in_restricted_mode, u32::from(restricted)) };
}

/// Returns the calling CPU's flag that tracks whether it is in restricted mode.
///
/// Call with interrupts or preemption disabled so the calling thread cannot migrate across CPUs
/// and observe a stale flag.
///
/// # Safety
///
/// `x20` must already point to the calling CPU's initialized `arm64_percpu` (after
/// `arm64_init_percpu_early`).
#[inline(always)]
pub unsafe fn arch_get_restricted_flag() -> bool {
    read_percpu_field!(in_restricted_mode) != 0
}

/// Returns whether blocking is disallowed on the calling CPU. See
/// `crate::arch_rs::blocking_disallowed`.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_blocking_disallowed() -> bool {
    read_percpu_field!(blocking_disallowed) != 0
}

/// Sets whether blocking is disallowed on the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_set_blocking_disallowed(value: bool) {
    // SAFETY: x20 points at the calling CPU's `Arm64Percpu` (after `arm64_init_percpu_early`).
    // Any value is valid for the `u32` field, and Rust forms no reference to it.
    unsafe { write_percpu_field!(blocking_disallowed, u32::from(value)) };
}

/// Mask the MPIDR register to only leave the AFFx ids.
const MPID_AFF_MASK: u64 = ARM64_MPIDR_MASK;

/// Constructs an ARM MPID from `cluster` (AFF1) and `cpu` number (AFF0).
///
/// Currently assumes CPU topologies described only in AFF0 and AFF1; AFF2 and AFF3 are left zero.
#[inline]
pub const fn arm64_mpid(cluster: u64, cpu: u64) -> u64 {
    ((cluster << Mpidr::AFF1_SHIFT) & Mpidr::AFF1_MASK)
        | ((cpu << Mpidr::AFF0_SHIFT) & Mpidr::AFF0_MASK)
}

/// A list of mpids, indexed by cpu_id.
/// We can leave this zero-initialized as MPID 0 can be a valid value for CPU 0.
///
/// Atomic because the boot CPU registers the mpids of later CPUs while CPUs it has already started
/// scan the list in `arm64_mpidr_to_cpu_num`.
static ARM64_CPU_LIST: [AtomicU64; SMP_MAX_CPUS] = [const { AtomicU64::new(0) }; SMP_MAX_CPUS];

/// Per cpu structures, each cpu will point to theirs using the fixed register.
///
/// Rust reaches the elements only through place expressions and raw pointers, never a reference:
/// each CPU writes its own element through x20 (C++, assembly and `write_percpu_field!`) while
/// other code here reads and writes fields of any element by index.
//
// SAFETY: Every field of `arm64_percpu` is an integer, a `bool` or a raw pointer, for which all
// zero bytes are a valid value.
static mut ARM64_PERCPU_ARRAY: [Arm64Percpu; SMP_MAX_CPUS] = unsafe { core::mem::zeroed() };

/// Total number of detected cpus.
///
/// [`arch_set_num_cpus`] sets it once on the boot CPU before the secondary CPUs start.
static mut ARM_NUM_CPUS: u32 = 1;

// TODO(https://fxbug.dev/42108040): get num_cpus from topology.
/// Sets the number of detected cpus. This needs to be set very early (before arch_init).
///
/// # Safety
///
/// Must be called on the boot CPU before it starts any secondary CPU, and nothing may read the
/// count concurrently.
#[inline(always)]
pub unsafe fn arch_set_num_cpus(cpu_count: u32) {
    // SAFETY: The caller guarantees that nothing reads or writes `ARM_NUM_CPUS` concurrently.
    unsafe { ARM_NUM_CPUS = cpu_count };
}

/// Returns the number of detected cpus.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_max_num_cpus() -> u32 {
    // SAFETY: The boot CPU writes `ARM_NUM_CPUS` once, through `arch_set_num_cpus()`, before it
    // starts any secondary CPU, and nothing writes it afterwards.
    unsafe { ARM_NUM_CPUS }
}

/// Records `mpid` as the MPIDR of `cpu_id`, and `cpu_id` as that CPU's number.
///
/// # Safety
///
/// CPU `cpu_id` must not have started yet, or be the calling CPU: it reads its `cpu_num` through
/// x20, and C++ indexes per-CPU arrays with it.
pub unsafe fn arch_register_mpid(cpu_id: u32, mpid: u64) {
    // SAFETY: Only this function writes `cpu_num`, and the caller guarantees that CPU `cpu_id`
    // is not running elsewhere, so nothing reads the field concurrently. `cpu_id` is the value
    // that CPU's per-CPU array indices are taken from.
    unsafe { ARM64_PERCPU_ARRAY[cpu_id as usize].cpu_num = cpu_id };
    ARM64_CPU_LIST[cpu_id as usize].store(mpid, Ordering::Relaxed);
}

/// Translate mpidr to cpu number.
pub fn arm64_mpidr_to_cpu_num(mut mpidr: u64) -> cpu_num_t {
    mpidr &= MPID_AFF_MASK;
    for (i, entry) in ARM64_CPU_LIST.iter().enumerate().take(arch_max_num_cpus() as usize) {
        if entry.load(Ordering::Relaxed) == mpidr {
            return i as cpu_num_t;
        }
    }
    // Because early boot will register CPU 0's MPID, a matching CPU number should always be found.
    INVALID_CPU
}

/// Translate a CPU number back to the MPIDR of the CPU.
pub fn arch_cpu_num_to_mpidr(cpu_num: cpu_num_t) -> u64 {
    debug_assert!((cpu_num as usize) < ARM64_CPU_LIST.len());
    ARM64_CPU_LIST[cpu_num as usize].load(Ordering::Relaxed)
}

/// Reschedules tasks on the cpus specified by mask. Mask will not contain the local cpu_id.
pub fn arch_mp_reschedule(mask: cpu_mask_t) {
    arch_mp_send_ipi(MpIpiTarget::Mask, mask, MpIpi::Reschedule);
}

/// Send inter processor interrupt, if supported.
pub fn arch_mp_send_ipi(target: MpIpiTarget, mut mask: cpu_mask_t, ipi: MpIpi) {
    ltracef!("target {} mask {:#x}, ipi {}\n", target as i32, mask, ipi as i32);

    // translate the high level target + mask mechanism into just a mask
    match target {
        MpIpiTarget::All => {
            mask = ((1u64 << SMP_MAX_CPUS) - 1) as cpu_mask_t;
        }
        MpIpiTarget::AllButLocal => {
            mask = mask_all_but_one(arch_curr_cpu_num());
        }
        MpIpiTarget::Mask => {}
    }

    // SAFETY: `interrupt_send_ipi` requires the interrupt ops to be registered. The interrupt
    // controller driver registers them in `driver_handoff_post_vm`, before any secondary CPU starts.
    // Until then, as for an early panic, the call reaches the default ops, whose `send_ipi` only
    // returns an error.
    let _ = unsafe { crate::pdev_interrupt::interrupt_send_ipi(mask, ipi) };
}

/// Sets up the calling CPU's per-CPU structure and points x20 at it.
///
/// # Safety
///
/// The calling CPU's mpid must have been registered with `arch_register_mpid`, and the calling
/// CPU must not read or write per-CPU state through x20 before the first call on that CPU
/// returns. A later call rewrites the same x20 value and `microarch`. No call may overlap
/// `arch_quirks_needs_arm_erratum_858921_mitigation`, which reads every CPU's `microarch`.
pub(super) unsafe fn arm64_init_percpu_early() {
    // slow lookup the current cpu id and setup the percpu structure
    let mpidr = MPIDR_EL1_RAW.read();
    let cpu = arm64_mpidr_to_cpu_num(mpidr);
    // SAFETY: `cpu` is the calling CPU's number, found from its own MPIDR, so the element is the
    // calling CPU's. The array is a static, so the pointer stays valid for as long as x20 holds it.
    unsafe { arm64_write_percpu_ptr(&raw mut ARM64_PERCPU_ARRAY[cpu as usize]) };

    // read the midr and set the microarch of this cpu in the percpu array
    let midr = (MIDR_EL1.read().bits() & 0xFFFF_FFFF) as u32;
    // SAFETY: The element is the calling CPU's, and only this function writes `microarch`, so no
    // other write races with this one. The only cross-CPU reader is
    // `arch_quirks_needs_arm_erratum_858921_mitigation`, which the caller does not run
    // meanwhile. The value is an `arm64_microarch` discriminant, which is what uarch and that
    // check read the field as.
    unsafe {
        ARM64_PERCPU_ARRAY[cpu as usize].microarch = midr_to_microarch(u64::from(midr)) as u32;
    }
}

/// Initializes the calling CPU's interrupt controller state.
pub fn arch_mp_init_percpu() {
    // SAFETY: `interrupt_init_percpu` requires the interrupt ops to be registered. The interrupt
    // controller driver registers them in `driver_handoff_post_vm`, before `arch_init` and before any
    // secondary CPU starts.
    unsafe { crate::pdev_interrupt::interrupt_init_percpu() };
}

/// Used to suspend work on a CPU until it is further shutdown.
/// This will only be invoked with interrupts disabled.  This function
/// must not re-enter the scheduler.
/// flush_done should be signaled after state is flushed.
///
/// # Safety
///
/// Must be called in kernel mode on the unplugging CPU's idle/power thread with interrupts
/// disabled (`ints_disabled()`), an initialized current `Thread`, no spinlocks or active
/// `ChainLockTransaction` held, and `flush_done` satisfying [`MpUnplugEvent::signal_raw`]'s safety
/// contract (non-null, properly aligned, pointing to a live, initialized, pinned [`MpUnplugEvent`]
/// with no `&mut` aliases that remains live until the spinlock unlock store inside
/// [`MpUnplugEvent::signal_raw`] is published).
pub unsafe fn arch_flush_state_and_halt(flush_done: *const MpUnplugEvent) -> ! {
    debug_assert!(crate::arch_rs::ints_disabled());
    crate::kernel::thread::preempt_disable();
    super::amu::save_for_power_down();
    // SAFETY: Caller guarantees `flush_done` satisfies `MpUnplugEvent::signal_raw`'s safety
    // contract (non-null, properly aligned, live, initialized, pinned, no `&mut` aliases, alive
    // until `signal_raw` publishes its spinlock unlock store) and no spinlocks or active
    // `ChainLockTransaction` are held.
    unsafe { MpUnplugEvent::signal_raw(flush_done) };
    // SAFETY: `lk_main` runs `platform_early_init` before it starts the scheduler, and the caller
    // is the unplugging CPU's idle/power thread, which runs under the scheduler.
    unsafe { crate::generic_arm::platform_halt_cpu() }
}

/// Should be invoked by platform_mp_prep_cpu_unplug to ask the
/// arch to do whatever it needs to do to stop the CPU.
pub fn arch_mp_prep_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Should be invoked by platform_mp_cpu_unplug to ask the
/// arch to do whatever it needs to do to stop the CPU.
pub fn arch_mp_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    // we do not allow unplugging the bootstrap processor
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Should be invoked by platform_mp_cpu_hotplug to ask the arch
/// to bring a CPU up and enter it into the scheduler.
///
/// # Safety
///
/// `platform_early_init` must have run. The caller must run in thread context on a thread whose
/// `Thread` is initialized. It must serialize this with every other hotplug and unplug of `cpu_id`,
/// and `cpu_id` must be fully stopped: not still booting and not partway through halting. Otherwise
/// the stack its last start used can be freed while its last bootstrap thread is still on it.
pub unsafe fn arch_mp_cpu_hotplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    // arm64_create_secondary_stack indexes its per-CPU stacks by `cpu_id - 1`.
    if cpu_id == 0 || cpu_id >= arch_max_num_cpus() || cpu_id as usize >= SMP_MAX_CPUS {
        return Err(Status::INVALID_ARGS);
    }
    if crate::kernel::mp::is_cpu_online(cpu_id) {
        return Err(Status::BAD_STATE);
    }
    // A CPU that is offline but still active in the scheduler was not unplugged or taken offline
    // for a system suspend, both of which deactivate it first. It is powered off with its state
    // kept (see `platform_suspend_off_cpu`), and starting it from scratch would run it on top of
    // its threads, its timers and the stack freed below.
    if crate::kernel::scheduler::peek_is_active(cpu_id) {
        return Err(Status::BAD_STATE);
    }
    // A CPU the platform does not report as powered off may still be starting or halting, with its
    // bootstrap thread on the stack the create frees.
    match platform_get_cpu_state(cpu_id) {
        Ok(PowerCpuState::Off | PowerCpuState::Stopped) => {}
        // The platform cannot report CPU state, so this relies on the caller alone.
        Err(Status::NOT_SUPPORTED) => {}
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

    // Create a stack for the thread running on the CPU.
    // SAFETY: The range check above puts `cpu_id` in `1..SMP_MAX_CPUS`, and the caller guarantees
    // that it is fully stopped, serializes this with its other hotplugs and unplugs, and runs on a
    // thread whose `Thread` is initialized. A fully stopped CPU's last bootstrap thread has exited
    // and switched off the stack the create frees.
    let stack = unsafe { arm64_create_secondary_stack(cpu_id) }?;

    // Start the CPU.
    let mpid = ARM64_CPU_LIST[cpu_id as usize].load(Ordering::Relaxed);
    // SAFETY: The caller guarantees that `platform_early_init` has run. `stack` is the stack
    // `arm64_create_secondary_stack` just created for `cpu_id`, and `mpid` is the MPIDR registered
    // for it. CPU `cpu_id` is not running: the caller guarantees it is fully stopped (see
    // `# Safety`), the `is_cpu_online` check above rejected an online one, and the platform
    // reported it powered off if it can report CPU state.
    let status = unsafe { platform_start_cpu(cpu_id, mpid, stack as u64) };
    if status.is_err() {
        // Start failed, so free the stack.
        // SAFETY: `cpu_id` is in range, as above, and the CPU did not start, so nothing runs on the
        // stack being freed.
        let free_stack_status = unsafe { arm64_free_secondary_stack(cpu_id) };
        debug_assert!(free_stack_status.is_ok());
    }
    status
}

/// If we have any A73 cores in the system, we need to work around
/// Cortex-A73 erratum 858921, described in:
///
/// <https://static.docs.arm.com/epm086451/120/Cortex-A73_MPCore_Software_Developers_Errata_Notice.pdf>
///
/// Right now, this means that we need a special version of current_mono_ticks() in
/// the kernel, and to inject a special version of zx_ticks_get in the VDSO if
/// our clients are not going to make a syscall in order to read the tick
/// counter.
///
/// # Safety
///
/// Do not call this function until all of the cores have been started and had a
/// chance to identify themselves. Use [`crate::kernel::mp::wait_for_all_cpus_ready`]
/// to establish this if needed. No CPU may be running
/// `arm64_init_percpu_early` meanwhile, as one does when it comes back up.
pub unsafe fn arch_quirks_needs_arm_erratum_858921_mitigation() -> bool {
    // If there are any A73 cores in this system, then we need the clock read
    // mitigation.
    debug_assert!(SMP_MAX_CPUS >= arch_max_num_cpus() as usize);
    let num_cpus = arch_max_num_cpus().min(SMP_MAX_CPUS as u32);
    for i in 0..num_cpus {
        // SAFETY: Each CPU writes its `microarch` in its early init, before it identifies
        // itself. The caller has waited until every CPU has identified itself, and no CPU runs
        // that init meanwhile.
        if unsafe { ARM64_PERCPU_ARRAY[i as usize].microarch }
            == arm64_microarch::ARM_CORTEX_A73 as u32
        {
            return true;
        }
    }
    false
}

/// Setup the high-level percpu struct pointer for `cpu_num`.
///
/// # Safety
///
/// `percpu` must point at the high-level per-CPU structure of `cpu_num` and stay valid for the
/// kernel's lifetime, because `arch_get_curr_percpu()` dereferences it. The call must be made on
/// CPU `cpu_num` (with interrupts disabled), or before that CPU starts.
pub unsafe fn arch_setup_percpu(cpu_num: cpu_num_t, percpu: *mut PerCpu) {
    assert!((cpu_num as usize) < SMP_MAX_CPUS);
    // SAFETY: `assert!` above guarantees `cpu_num < SMP_MAX_CPUS`. Taking the element's address
    // reads nothing and forms no reference.
    let arch_percpu = unsafe { &raw mut ARM64_PERCPU_ARRAY[cpu_num as usize] };
    // SAFETY: `arch_percpu` points into the static array. Only this function writes
    // `high_level_percpu`, and the caller makes the call on CPU `cpu_num` (or before it starts),
    // so no other access to the field races with these.
    unsafe {
        debug_assert!(
            (*arch_percpu).high_level_percpu.is_null()
                || (*arch_percpu).high_level_percpu == percpu
        );
        (*arch_percpu).high_level_percpu = percpu;
    }
}
