// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! arm64 thread state: initialization, context switching and user register state.

use core::arch::asm;
use core::ffi::c_void;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::{with_exposed_provenance, with_exposed_provenance_mut};

use arm64_asm_bindings::{
    CURRENT_FPSTATE_OFFSET, CURRENT_MDSCR_OFFSET, CURRENT_PERCPU_PTR_OFFSET, CURRENT_SCSP_OFFSET,
};
use debug::{dprintf, ltracef};
use regio::arm64::{SysReg, spec};
use zx_types::{ZX_TLS_STACK_GUARD_OFFSET, ZX_TLS_UNSAFE_SP_OFFSET};

use super::fpu::{
    Fpstate, arm64_fpu_context_switch, arm64_fpu_restore_state, arm64_fpu_save_state,
};
use super::mp::{Arm64Percpu, arch_set_restricted_flag, arm64_read_percpu_ptr, read_percpu_field};
use super::registers::{Arm64DebugState, MSDCR_EL1_INITIAL_VALUE, arm64_write_hw_debug_regs};
use super::uarch::arm64_uarch_do_spectre_v2_mitigation;
use super::{GeneralRegsSource, Iframe, device_memory_barrier};
use crate::kernel::thread::{
    ARCH_OFFSET, Thread, ThreadLockGuard, active_aspace, get_arch, get_shadow_call_base,
    get_stack_top, in_restricted, is_running, is_user_state_saved_locked,
};

const LOCAL_TRACE: u32 = 0;

/// Architecture-specific thread state.
#[repr(C)]
#[derive(pin_init::Zeroable)]
pub struct ArchThread {
    // The compiler (when it's Clang with -mtp=el1) knows the position of these two fields
    // relative to TPIDR_EL1, which is what __builtin_thread_pointer() returns. TPIDR_EL1 points
    // at `sp` (the thread pointer location).
    pub(super) stack_guard: usize,
    /// Never used in the kernel, but the ABI needs the space.
    pub(super) unsafe_sp: usize,
    pub(super) sp: usize,

    /// Debugger access to userspace general regs while suspended or stopped in an exception.
    ///
    /// The regs are saved on the stack and then a pointer is stored here. Null if not suspended
    /// or not stopped in an exception.
    // TODO(https://fxbug.dev/42105394): Also null for synthetic exceptions that don't provide
    // them yet.
    pub(super) suspended_general_regs: *mut Iframe,

    /// Points to the current CPU's per-CPU struct when the thread is running, used to restore the
    /// fixed register on exception entry. Swapped on context switch.
    pub(super) current_percpu_ptr: *mut Arm64Percpu,

    /// Saved pointer to the shadow call sp to restore similar to the percpu ptr above.
    ///
    /// Must be placed immediately after `current_percpu_ptr` because code in the exception
    /// save/restore path in `exceptions.S` uses a double load/store to load both in one
    /// instruction.
    pub(super) shadow_call_sp: *mut usize,

    /// If non-zero, address to return to on data fault. Additionally
    /// `ARM64_DFR_RUN_FAULT_HANDLER_BIT` (in `exceptions.rs`) controls whether the fault handler
    /// is invoked. If not invoked, resume is called with `Iframe::r[1]` = fault address and
    /// `Iframe::r[2]` = page fault flags.
    pub(super) data_fault_resume: u64,

    // User mode's TPIDR and TPIDRRO.
    //
    // TODO(https://fxbug.dev/42072547): User mode registers state is stored in two places, on the
    // stack (`Iframe`) and here. Consider consolidating and moving it all here so that it's in
    // one place to reduce code complexity.
    pub(super) tpidr_el0: u64,
    pub(super) tpidrro_el0: u64,

    /// The value of `mdscr_el1` at the time the thread entered the kernel. Stored here instead of
    /// the iframe to allow access without needing to be suspended or in an exception.
    pub(super) mdscr_el1: u64,

    /// Saved FPU state.
    pub(super) fpstate: Fpstate,

    /// Whether the kernel should keep track of the whole debug state for this thread. Normally
    /// set explicitly by a user that wants to make use of HW breakpoints or watchpoints.
    /// Userspace can still read the complete `debug_state` even when false.
    pub(super) track_debug_state: bool,
    pub(super) debug_state: Arm64DebugState,
}

/// Byte offset of the thread pointer location (`sp`) within [`Thread`].
const THREAD_POINTER_LOCATION_OFFSET: usize = ARCH_OFFSET + offset_of!(ArchThread, sp);

// `arch_get_current_thread` relies on `THREAD_POINTER_LOCATION_OFFSET` preserving 8-byte alignment
// when subtracting from an 8-byte-aligned `tpidr_el1`.
zr::static_assert!(THREAD_POINTER_LOCATION_OFFSET.is_multiple_of(8));

// `ArchThread` holds the `shadow_call_sp` that the assembly loads into x18, so kernel Rust must
// have the shadow call stack on.
zr::static_assert!(cfg!(sanitize = "shadow-call-stack"));

// The assembly and compiler-ABI offsets are relative to `sp`, where TPIDR_EL1 points.
zr::static_assert!(
    offset_of!(ArchThread, stack_guard) as isize - offset_of!(ArchThread, sp) as isize
        == ZX_TLS_STACK_GUARD_OFFSET
);
zr::static_assert!(
    offset_of!(ArchThread, unsafe_sp) as isize - offset_of!(ArchThread, sp) as isize
        == ZX_TLS_UNSAFE_SP_OFFSET
);
zr::static_assert!(
    offset_of!(ArchThread, current_percpu_ptr) as isize - offset_of!(ArchThread, sp) as isize
        == CURRENT_PERCPU_PTR_OFFSET as isize
);
zr::static_assert!(
    offset_of!(ArchThread, shadow_call_sp) as isize - offset_of!(ArchThread, sp) as isize
        == CURRENT_SCSP_OFFSET as isize
);
zr::static_assert!(CURRENT_SCSP_OFFSET == CURRENT_PERCPU_PTR_OFFSET + 8);
zr::static_assert!(
    offset_of!(ArchThread, mdscr_el1) as isize - offset_of!(ArchThread, sp) as isize
        == CURRENT_MDSCR_OFFSET as isize
);
zr::static_assert!(
    offset_of!(ArchThread, fpstate) as isize - offset_of!(ArchThread, sp) as isize
        == CURRENT_FPSTATE_OFFSET as isize
);
zr::static_assert!(
    align_of::<ArchThread>() >= 16 && offset_of!(ArchThread, fpstate).is_multiple_of(16)
);

/// Returns the calling CPU's current `stack_guard`, read where the compiler's stack protector reads
/// it: at its fixed offset from the thread pointer. This also works while the thread pointer still
/// points at early boot's thread-ABI region, which has the field at the same offset.
fn current_stack_guard() -> usize {
    // SAFETY: `tpidr_el1` is initialized before any arm64 Rust code runs (by physboot on CPU 0 or
    // `arm64_secondary_start` on secondary CPUs) to an 8-byte-aligned thread pointer location.
    let tp = unsafe { arch_get_current_compiler_thread_pointer() };
    // SAFETY: `tpidr_el1` points at the thread pointer location of the current thread's
    // `ArchThread`, or of early boot's thread-ABI region, and both hold the guard at
    // `ZX_TLS_STACK_GUARD_OFFSET` (statically asserted above), 8-byte aligned. Only the thread
    // itself writes its guard once it has run.
    unsafe {
        tp.wrapping_byte_offset(ZX_TLS_STACK_GUARD_OFFSET).cast_const().cast::<usize>().read()
    }
}

/// Returns a pointer to the arm64 architectural state embedded in `thread`.
///
/// The pointer is only offset from `thread`, never read through, so this works on a thread that
/// is not yet fully constructed.
///
/// # Safety
///
/// `thread` points to a `Thread`; the result is only an offset of `thread`.
#[inline(always)]
pub(super) unsafe fn thread_arch(thread: *mut Thread) -> *mut ArchThread {
    // SAFETY: the caller guarantees `thread`, and `get_arch` only offsets the pointer.
    unsafe { get_arch(thread) }
}

/// [`thread_arch`] for a `*const Thread`, whose arch state is only read.
///
/// # Safety
///
/// As for [`thread_arch`].
#[inline(always)]
pub(super) unsafe fn thread_arch_const(thread: *const Thread) -> *const ArchThread {
    // SAFETY: As for `thread_arch`, which only offsets the pointer: nothing is written through it.
    unsafe { thread_arch(thread.cast_mut()) }.cast_const()
}

/// Returns the architectural state of the thread whose lock `guard` holds, live while `guard` is.
///
/// Access it a field at a time: the thread's CPU may read other fields, such as `stack_guard` and
/// `current_percpu_ptr` through TPIDR_EL1, while the guard lives. Other code writes a thread's
/// `ArchThread` only under its lock, except for the thread's own lock-free writes on user mode
/// entry and return, in user copies, to its EL0 thread pointers (which it makes only while it runs
/// user code or is about to), and in `arm64_el2_enter` (`arch/arm64/hypervisor/el2.S`), which
/// temporarily reuses the running thread's `fpstate` (`regs`, `fpcr`, and `fpsr` only, never
/// `p_regs` or `ffr`) while preemption is disabled and `DAIF = 0xf`.
pub(super) fn locked_thread_arch(guard: &ThreadLockGuard<'_>) -> *mut ArchThread {
    // SAFETY: `ThreadLockGuard::target`'s contract keeps the thread live while `guard` lives, and
    // `thread_arch` only offsets the pointer.
    unsafe { thread_arch(guard.thread()) }
}

/// Register state layout used by `arm64_context_switch()`.
#[repr(C)]
struct Arm64ContextSwitchFrame {
    r19: u64,
    zero: u64, // slot where x20 (percpu pointer) would be saved if it were
    r21: u64,
    r22: u64,
    r23: u64,
    r24: u64,
    r25: u64,
    r26: u64,
    r27: u64,
    r28: u64,
    r29: u64,
    lr: u64,
}

zr::static_assert!(size_of::<Arm64ContextSwitchFrame>() == 96);
zr::static_assert!(align_of::<Arm64ContextSwitchFrame>() == 8);
zr::static_assert!(offset_of!(Arm64ContextSwitchFrame, r29) == 80);
zr::static_assert!(offset_of!(Arm64ContextSwitchFrame, lr) == 88);

// assert that the context switch frame is a multiple of 16 to maintain
// stack alignment requirements per ABI
zr::static_assert!(size_of::<Arm64ContextSwitchFrame>().is_multiple_of(16));

pub(super) const TPIDR_EL0: SysReg<spec::TPIDR_EL0, u64> = SysReg::new();
pub(super) const TPIDRRO_EL0: SysReg<spec::TPIDRRO_EL0, u64> = SysReg::new();

unsafe extern "C" {
    /// Saves the callee-saved registers in a context switch frame on the current stack, stores
    /// the stack pointer to `*old_sp` and the shadow call stack pointer to `*old_scsp`, then
    /// switches to `new_sp`, `new_tpidr` and `new_scsp` and returns from the frame at `new_sp`.
    fn arm64_context_switch(
        old_sp: *mut usize,
        new_sp: usize,
        new_tpidr: usize,
        old_scsp: *mut *mut usize,
        new_scsp: *mut usize,
    );
}

/// Returns the current compiler thread pointer (`tpidr_el1`).
///
/// Reads `tpidr_el1` via inline assembly omitting `pure`, `readonly`, and `nomem` so each call
/// reads the register afresh and is never CSE'd or reordered across early-boot
/// [`arch_set_current_thread`] (for example when `lk_main` updates the early-boot stack guard
/// before installing the initial `Thread`, or when [`arch_thread_construct_first`] copies the
/// early-boot stack guard). Hot-path callers should use [`arch_get_current_thread`] instead.
///
/// # Safety
///
/// Matches the cross-architecture [`crate::arch_rs::api::ArchGetCurrentCompilerThreadPointerFn`]
/// contract; on arm64, the caller must ensure `tpidr_el1` is initialized for the calling CPU (true
/// from early boot onward, before any arm64 kernel Rust runs).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn arch_get_current_compiler_thread_pointer() -> *mut u8 {
    let tp: usize;
    // SAFETY: Caller guarantees `tpidr_el1` is initialized for the calling CPU. Reading
    // `tpidr_el1` into an output register does not touch the stack (`nostack`) or flags
    // (`preserves_flags`). Omitting `pure`, `readonly`, and `nomem` ensures each call reads
    // `tpidr_el1` afresh and is never CSE'd or reordered across `arch_set_current_thread`.
    unsafe {
        asm!("mrs {}, tpidr_el1", out(reg) tp, options(nostack, preserves_flags));
    }
    with_exposed_provenance_mut(tp)
}

/// Returns the current thread pointer out of the CPU-local thread context pointer in `tpidr_el1`.
///
/// Uses `options(pure, nomem, nostack, preserves_flags)` to match C++
/// `__builtin_thread_pointer()` (`llvm.thread.pointer`, which is `memory(none)`), allowing LLVM
/// to CSE repeated `mrs ..., tpidr_el1` reads across memory writes, atomics, and calls. Because
/// `tpidr_el1` is per-thread and preserved across context switches and CPU migrations, its value
/// is invariant for any running thread once [`arch_thread_construct_first`] has installed it.
///
/// During early boot (before [`arch_thread_construct_first`]), `tpidr_el1` points to a fake
/// `ArchThread` region, so the returned pointer is a base-shifted fake `Thread` address.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `tpidr_el1` is initialized to an at-least-8-byte-aligned thread pointer location (either a
///   `Thread`'s `ArchThread::sp` or the early-boot thread-ABI handoff region).
/// - `tpidr_el1` is invariant across the enclosing post-inlining function: this function must not
///   execute in the same function/inlining scope as [`arch_set_current_thread`] or
///   [`arch_thread_construct_first`] (before or after), because `options(pure, nomem)` permits
///   LLVM both to CSE repeated reads across calls and to hoist a single post-install read above an
///   inlined `msr tpidr_el1`. Early-boot code spanning `arch_set_current_thread` must either
///   isolate both the transition and any post-install continuation behind `#[inline(never)]`
///   boundaries or use [`arch_get_current_compiler_thread_pointer`].
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn arch_get_current_thread() -> *mut Thread {
    // Use the cpu local thread context pointer to store current_thread.
    let tp_addr: usize;
    // SAFETY: Caller guarantees `tpidr_el1` is initialized for the calling CPU and is invariant
    // across the enclosing post-inlining function (neither preceded nor followed by
    // `arch_set_current_thread` / `arch_thread_construct_first` in the same inlining scope).
    // `tpidr_el1` is per-thread and preserved across context switches and CPU migrations, so
    // reading it has no memory dependencies (`pure, nomem`) and does not touch the stack or flags
    // (`nostack, preserves_flags`).
    unsafe {
        asm!(
            "mrs {}, tpidr_el1",
            out(reg) tp_addr,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    let tp = with_exposed_provenance_mut::<u8>(tp_addr);
    // SAFETY: Caller guarantees `tpidr_el1` is at least 8-byte aligned (true for both `Thread` and
    // early-boot `ArchTempThreadAbi` / `Arm64SpInfo`), and `THREAD_POINTER_LOCATION_OFFSET` is
    // statically asserted to be a multiple of 8. Hinting alignment on `tp` before subtracting lets
    // LLVM eliminate redundant debug alignment checks on downstream raw-pointer field accesses.
    unsafe { core::hint::assert_unchecked(tp.addr().is_multiple_of(8)) };
    // Use `wrapping_byte_sub` rather than `byte_sub` because during early boot `tpidr_el1` points
    // to a fake `ArchThread` region whose base-shifted `Thread` address is not in bounds of an
    // allocation.
    tp.wrapping_byte_sub(THREAD_POINTER_LOCATION_OFFSET).cast::<Thread>()
}

/// Points `tpidr_el1` at `t`'s `ArchThread::sp` (the thread pointer location), which makes `t` the
/// current thread.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Interrupts are disabled on the calling CPU.
/// - `t` is non-null, properly aligned to `align_of::<Thread>()`, and points to a live (not
///   freed), valid `Thread` dedicated to the calling CPU (not concurrently running on another CPU)
///   whose thread-ABI fields (`stack_guard`, `current_percpu_ptr`) are set (with `stack_guard`
///   matching the calling CPU's current stack guard if any active stack frame performs a
///   stack-protector check on return) and that remains live while installed in `tpidr_el1`, since
///   code reads them through the thread pointer from then on.
/// - No call to [`arch_get_current_thread`] or [`crate::kernel::thread::current_get`] executes in
///   the same post-inlining function as this call (before or after), because those reads use
///   `options(pure, nomem)` and require `tpidr_el1` to be invariant across their enclosing
///   function.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
unsafe fn arch_set_current_thread(t: *mut Thread) {
    let tp = t.wrapping_byte_add(THREAD_POINTER_LOCATION_OFFSET).expose_provenance();
    // SAFETY: Caller guarantees interrupts are disabled, `t` is a non-null, properly aligned, live
    // `Thread` dedicated to this CPU whose `stack_guard` (matching active frames) and
    // `current_percpu_ptr` are initialized and that remains live while installed in `tpidr_el1`,
    // and no `arch_get_current_thread` / `current_get` call executes in the same post-inlining
    // function. The block omits `pure`, `nomem`, and `readonly` to prevent compiler reordering
    // across the setting, ensuring all previous stores to `t` (e.g., initialization) have
    // completed before installation and subsequent `arch_get_current_compiler_thread_pointer`
    // reads observe the new `tpidr_el1`.
    unsafe { asm!("msr tpidr_el1, {tp}", tp = in(reg) tp, options(nostack, preserves_flags)) };
}

/// Initializes the architectural state of `thread` so that its first context switch enters
/// `entry_point` at the top of its stack.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `tpidr_el1` is initialized on the calling CPU to an 8-byte-aligned thread pointer location
///   whose `ZX_TLS_STACK_GUARD_OFFSET` slot holds a readable stack guard.
/// - `thread` points to a live (not freed), valid [`Thread`] that is not currently running and to
///   which the caller has exclusive access (holding `thread.lock()`, or owning the unpublished
///   thread while constructing it).
/// - `thread` has an allocated `KernelStack` whose top (`get_stack_top(thread)`) is 16-byte
///   aligned with at least `size_of::<Arm64ContextSwitchFrame>()` (96) writable bytes below
///   `stack_top` and an initialized shadow call stack (`get_shadow_call_base(thread)`), and
///   `entry_point` is a valid thread trampoline that never returns.
pub unsafe fn arch_thread_initialize(thread: *mut Thread, entry_point: usize) {
    // SAFETY: The caller guarantees `thread`, and `thread_arch` only offsets the pointer.
    let arch = unsafe { thread_arch(thread) };

    // zero out the entire arch state
    // SAFETY: `arch` points at `thread`'s `ArchThread`, which nothing else accesses while the
    // caller has exclusive access to the not-running `thread`. Every field is an integer, a
    // `bool`, a raw pointer, or an array / `#[repr(C)]` struct of those, for which all zero bytes
    // are valid.
    unsafe { arch.write(core::mem::zeroed()) };

    // Set MDSCR to the default value.
    // SAFETY: As above.
    unsafe { (*arch).mdscr_el1 = u64::from(MSDCR_EL1_INITIAL_VALUE) };

    // create a default stack frame on the stack
    // SAFETY: The caller guarantees `thread`.
    let stack_top = unsafe { get_stack_top(thread) };

    // make sure the top of the stack is 16 byte aligned for EABI compliance
    debug_assert!(stack_top.is_multiple_of(16));

    let mut frame = with_exposed_provenance_mut::<Arm64ContextSwitchFrame>(stack_top);
    // SAFETY: `stack_top` is the top of `thread`'s allocated stack, and a frame fits below it.
    frame = unsafe { frame.sub(1) };

    // fill in the entry point
    // SAFETY: `frame` is in `thread`'s stack, which nothing uses before `thread` first runs.
    unsafe { (*frame).lr = entry_point as u64 };

    // This is really a global (boot-time) constant value.
    // But it's stored in each thread struct to satisfy the
    // compiler ABI (TPIDR_EL1 + ZX_TLS_STACK_GUARD_OFFSET).
    // SAFETY: `thread`'s arch state is the caller's, as above.
    unsafe { (*arch).stack_guard = current_stack_guard() };

    // set the stack pointer
    // SAFETY: As above.
    unsafe { (*arch).sp = frame.expose_provenance() };
    // The shadow call stack grows up.
    // SAFETY: The caller guarantees `thread`, and `thread`'s arch state is the caller's, as above.
    unsafe {
        (*arch).shadow_call_sp = with_exposed_provenance_mut(get_shadow_call_base(thread));
    }
}

/// Moves the calling CPU from the fake early-boot thread to `thread`, the first real thread on
/// the CPU.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Interrupts are disabled on the calling CPU.
/// - `thread` is non-null, properly aligned to `align_of::<Thread>()`, and points to the live,
///   newly constructed `Thread` dedicated to the calling CPU (not concurrently running on another
///   CPU) that remains live while installed as the current thread.
/// - `tpidr_el1` still points at the fake `ArchThread` that early boot code set up, and nothing
///   on the CPU consults the current thread before this returns.
/// - No call to [`arch_get_current_thread`] or [`crate::kernel::thread::current_get`] executes in
///   the same post-inlining function as this call (before or after), because those reads use
///   `options(pure, nomem)` and require `tpidr_el1` to be invariant across their enclosing
///   function (callers must isolate any post-install continuation behind an `#[inline(never)]`
///   boundary).
#[inline(never)]
pub unsafe fn arch_thread_construct_first(thread: *mut Thread) {
    // Propagate the values from the fake `ArchThread` that the thread
    // pointer points to now (set up by physboot) into the real thread
    // structure being set up now.

    // Cache a pointer to the arch part of the thread being set up.
    // SAFETY: The caller guarantees `thread`.
    let arch = unsafe { thread_arch(thread) };
    // SAFETY: `thread` is not yet visible to any other code.
    unsafe { (*arch).stack_guard = current_stack_guard() };

    // make sure the thread saves a copy of the current cpu pointer
    // SAFETY: As above, `thread` is not yet visible to any other code.
    unsafe { (*arch).current_percpu_ptr = arm64_read_percpu_ptr() };

    // Force the thread pointer immediately to the real struct.  If this
    // function's epilogue checks a stack canary it should read the same guard
    // value from either thread pointer.
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is a non-null, properly
    // aligned, live `Thread` dedicated to this CPU that remains live while installed; `thread`'s
    // `stack_guard` (copied from `current_stack_guard()` so it matches the calling CPU's current
    // stack guard) and `current_percpu_ptr` were initialized above.
    // `arch_thread_construct_first` is `#[inline(never)]` and does not call
    // `arch_get_current_thread` or `current_get` (reading `tpidr_el1` only via
    // `arch_get_current_compiler_thread_pointer`), so no `pure, nomem` `tpidr_el1` read executes in
    // the same post-inlining function.
    unsafe { arch_set_current_thread(thread) };
}

/// Saves the user-mode TPIDR_EL0 and TPIDRRO_EL0 into `thread`.
///
/// # Safety
///
/// `thread` points to a live `Thread` whose lock the caller holds, and its user-mode thread
/// pointers are the ones in the registers.
#[inline(always)]
unsafe fn arm64_tpidr_save_state(thread: *mut Thread) {
    // SAFETY: The caller guarantees `thread`.
    let arch = unsafe { thread_arch(thread) };
    // SAFETY: The caller holds `thread`'s lock, so nothing else accesses its arch state.
    unsafe { (*arch).tpidr_el0 = TPIDR_EL0.read() };
    // SAFETY: As above.
    unsafe { (*arch).tpidrro_el0 = TPIDRRO_EL0.read() };
}

/// Loads `thread`'s saved user-mode TPIDR_EL0 and TPIDRRO_EL0 into the registers.
///
/// # Safety
///
/// `thread` points to a live `Thread` whose lock the caller holds.
#[inline(always)]
unsafe fn arm64_tpidr_restore_state(thread: *const Thread) {
    // SAFETY: The caller guarantees `thread`.
    let arch = unsafe { thread_arch_const(thread) };
    // SAFETY: The caller holds `thread`'s lock, so nothing writes its arch state.
    TPIDR_EL0.write(unsafe { (*arch).tpidr_el0 });
    // SAFETY: As above.
    TPIDRRO_EL0.write(unsafe { (*arch).tpidrro_el0 });
}

/// Loads `thread`'s debug state into the hardware debug registers if it tracks one.
///
/// # Safety
///
/// `thread` points to a live `Thread` whose lock the caller holds.
#[inline(always)]
unsafe fn arm64_debug_restore_state(thread: *const Thread) {
    // SAFETY: The caller guarantees `thread` and holds its lock, so nothing writes its arch state.
    let arch = unsafe { thread_arch_const(thread) };
    // If the thread has debug state, then install it, replacing the current contents.
    // SAFETY: As above.
    if unsafe { (*arch).track_debug_state } {
        core::hint::cold_path();
        // SAFETY: As above, the reference to `debug_state` sees no writer while it lives. Only
        // `arch_set_debug_regs` sets `track_debug_state`, and it stores beside it a state that
        // passed `arm64_validate_debug_state`. Nothing else writes the breakpoint and watchpoint
        // fields once the thread is initialized, where they are zeroed.
        unsafe { arm64_write_hw_debug_regs(&(*arch).debug_state) };
    }
}

/// Flushes the indirect branch predictors before the switch from `oldthread` to `newthread`,
/// when the calling CPU needs it.
///
/// # Safety
///
/// `oldthread` and `newthread` point to live `Thread`s whose locks the caller holds.
#[inline(always)]
unsafe fn arm64_context_switch_spec_mitigations(oldthread: *mut Thread, newthread: *mut Thread) {
    // Spectre V2: Flush Indirect Branch Predictor State, if:
    // 0) Speculative Execution infoleak mitigations are enabled AND
    // 1) The current CPU requires Spectre V2 mitigations AND
    // 2a) We are switching between threads in different address spaces AND
    // 2b)    the old address space is not nullptr (not a kernel thread).
    //        If the old thread is a kernel thread, it can be trusted not to attack userspace
    if read_percpu_field!(should_invalidate_bp_on_context_switch)
        // SAFETY: The caller guarantees both threads and holds their locks.
        && unsafe {
            (active_aspace(oldthread) != active_aspace(newthread))
                && !active_aspace(oldthread).is_null()
        }
    {
        arm64_uarch_do_spectre_v2_mitigation();
    }
}

/// Switches the calling CPU from `oldthread`, the current thread, to `newthread`, and returns
/// when another CPU or this one switches back to `oldthread`.
///
/// # Safety
///
/// The caller must ensure that interrupts are disabled on the calling CPU, `oldthread` and
/// `newthread` are distinct (`oldthread != newthread`) live `Thread`s whose locks the caller holds
/// (with no conflicting `ChainLockProof` or live borrow of `oldthread`'s lock-protected state),
/// `oldthread` is the calling CPU's current thread, `newthread` is ready to run (not running on any
/// CPU) with a valid initialized `ArchThread` (`sp`, `shadow_call_sp`, FPU, TPIDR, and debug
/// state), and `newthread` remains live while installed as the calling CPU's current thread.
pub unsafe fn arch_context_switch(oldthread: *mut Thread, newthread: *mut Thread) {
    ltracef!(
        "old {:p} ({}), new {:p} ({})\n",
        oldthread,
        // SAFETY: `oldthread` points to a live `Thread`, per the caller's contract.
        unsafe { Thread::name_copy_ptr(oldthread) },
        newthread,
        // SAFETY: As above, for `newthread`.
        unsafe { Thread::name_copy_ptr(newthread) }
    );

    // DSB here to make sure any pending TLB or cache operations that we may be
    // preempting are complete before the thread switch. This avoids a problem in
    // case the thread is moved to a new cpu.
    device_memory_barrier();

    // Set the current cpu pointer in the new thread's structure so it can be
    // restored on exception entry.
    // SAFETY: The caller holds `newthread`'s lock, and `thread_arch` only offsets the pointer.
    unsafe { (*thread_arch(newthread)).current_percpu_ptr = arm64_read_percpu_ptr() };

    // SAFETY: The caller guarantees `oldthread` is valid and holds its lock with no conflicting
    // `ChainLockProof` or live borrow of `oldthread`'s lock-protected state.
    if unsafe { !is_user_state_saved_locked(oldthread) } {
        // SAFETY: The caller guarantees both threads, holds their locks, and guarantees
        // `oldthread` is the calling CPU's current thread (so the user registers hold its state)
        // and `newthread` is not running on any CPU.
        unsafe {
            arm64_fpu_context_switch(oldthread, newthread);
            arm64_tpidr_save_state(oldthread);
            arm64_tpidr_restore_state(newthread);
            // Not saving debug state because the `ArchThread`'s debug state is authoritative.
            arm64_debug_restore_state(newthread);
        }
    } else {
        core::hint::cold_path();
        // Nothing left to save for |oldthread|, so just restore |newthread|.  Technically, we
        // could skip restoring here since we know a higher layer will restore before leaving the
        // kernel.  We restore anyway so we don't leave |oldthread|'s state lingering in the
        // hardware registers. The thinking is that:
        //
        // 1. The performance cost is tolerable - This code path is only executed by threads that
        // have taken a (zircon) exception or are being debugged so there should be no performance
        // impact to "normal" threads.
        //
        // 2. We want to avoid confusion - When, for example, the kernel panics and prints user
        // register state to a log, a future maintainer might be confused to find that some other
        // thread's user register state is present on a CPU that was executing an unrelated thread.
        //
        // 3. We want an extra layer of security - If we make a mistake and don't properly restore
        // the state before returning we might expose one thread's register state to another
        // thread.  By restoring early, that's less likely to happen (think belt and suspenders).
        // SAFETY: The caller guarantees `newthread`, holds its lock, and guarantees `newthread` is
        // not running on any CPU.
        unsafe {
            arm64_fpu_restore_state(newthread);
            arm64_tpidr_restore_state(newthread);
            arm64_debug_restore_state(newthread);
        }
    }

    // SAFETY: `arch_context_switch` runs with `x20` initialized on the calling CPU and interrupts
    // disabled. The caller guarantees `newthread` is valid, and setting the per-CPU flag to
    // `in_restricted(newthread)` matches the incoming thread's restricted-mode state immediately
    // before switching to it.
    unsafe { arch_set_restricted_flag(in_restricted(newthread)) };

    // SAFETY: The caller guarantees both threads and holds their locks.
    unsafe { arm64_context_switch_spec_mitigations(oldthread, newthread) };

    // Call into the inner assembly context switch routine to save integer registers on the old
    // stack and swap to the new stack.
    // SAFETY: The caller holds both threads' locks, so their arch states are the caller's to use.
    // `oldthread` is running on this stack, and `newthread`'s `sp` and `shadow_call_sp` were saved
    // by its own last switch away or set by `arch_thread_initialize`. TPIDR_EL1 is pointed at
    // `newthread`'s `ArchThread::sp`, which makes it the current thread.
    unsafe {
        let old_arch = thread_arch(oldthread);
        let new_arch = thread_arch(newthread);
        arm64_context_switch(
            &raw mut (*old_arch).sp,
            (*new_arch).sp,
            (&raw const (*new_arch).sp).expose_provenance(),
            &raw mut (*old_arch).shadow_call_sp,
            (*new_arch).shadow_call_sp,
        );
    }
}

/// Prints `thread`'s saved stack pointer if it is not running.
///
/// # Safety
///
/// `thread` must point to a valid, live, initialized [`Thread`]. The caller must either hold
/// `thread`'s lock or be in a kernel panic, where the reads are best effort and may observe
/// concurrent updates.
pub unsafe fn arch_dump_thread(thread: *const Thread) {
    // SAFETY: Caller guarantees `thread` is valid and either holds its lock or is in a panic.
    if unsafe { !is_running(thread) } {
        dprintf!(INFO, "\tarch: ");
        // SAFETY: As above, so nothing writes `thread`'s saved `sp` (or reads are best effort in a
        // panic).
        dprintf!(INFO, "sp {:#x}\n", unsafe { (*thread_arch_const(thread)).sp });
    }
}

/// Returns the frame pointer saved in `thread`'s context switch frame, or 0 without frame
/// pointers.
///
/// # Safety
///
/// `thread` points to a live `Thread` whose lock the caller holds and which is blocked, so its
/// `sp` points at the context switch frame its last switch away saved.
pub unsafe fn arch_thread_get_blocked_fp(thread: *const Thread) -> usize {
    if !crate::arch_rs::with_frame_pointers() {
        return 0;
    }

    // SAFETY: The caller guarantees `thread`.
    let frame = unsafe { arm64_get_context_switch_frame(thread) };
    // SAFETY: The caller guarantees that `thread` is blocked, so `frame` is the frame its switch
    // away saved, and the stack it lives on is not in use.
    unsafe { (*frame).r29 as usize }
}

/// Returns the context switch frame that `thread`'s saved `sp` points at.
///
/// # Safety
///
/// `thread` points to a live `Thread` whose lock the caller holds.
#[inline(always)]
unsafe fn arm64_get_context_switch_frame(thread: *const Thread) -> *const Arm64ContextSwitchFrame {
    // SAFETY: The caller guarantees `thread` and holds its lock, so nothing writes `sp`.
    with_exposed_provenance(unsafe { (*thread_arch_const(thread)).sp })
}

/// Saves the calling CPU's user-mode FPU state and thread pointers into `thread`.
///
/// # Safety
///
/// - Interrupts must be disabled on the calling CPU (`ints_disabled()`).
/// - `thread` must point to the calling CPU's live, currently executing [`Thread`] with its lock
///   held (`thread.lock()`).
pub unsafe fn arch_save_user_state(thread: *mut Thread) {
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is the calling CPU's live
    // current thread with its lock held.
    unsafe {
        arm64_fpu_save_state(thread);
        arm64_tpidr_save_state(thread);
    }
    // Not saving debug state because the `ArchThread`'s debug state is authoritative.
}

/// Loads `thread`'s saved debug state, user-mode FPU state, and thread pointers into the
/// registers.
///
/// # Safety
///
/// - Interrupts must be disabled on the calling CPU (`ints_disabled()`).
/// - `thread` must point to the calling CPU's live, currently executing [`Thread`] with its lock
///   held (`thread.lock()`) and valid saved user state (`debug_state` validated by
///   `arm64_validate_debug_state` when `track_debug_state` is true).
pub unsafe fn arch_restore_user_state(thread: *const Thread) {
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is the calling CPU's live
    // current thread with its lock held and valid saved user state.
    unsafe {
        arm64_debug_restore_state(thread);
        arm64_fpu_restore_state(thread);
        arm64_tpidr_restore_state(thread);
    }
}

/// Records `iframe`, where `thread`'s user general registers are saved, for debugger access while
/// it is suspended or stopped in an exception.
///
/// # Safety
///
/// - `thread` must point to a live [`Thread`] with exclusive access to its
///   `suspended_general_regs` field (holding `thread.lock()`), and `suspended_general_regs` must
///   currently be null.
/// - `source` must be [`GeneralRegsSource::Iframe`].
/// - `iframe` must be a non-null, properly aligned pointer to a live, initialized, writable
///   [`Iframe`] with no conflicting Rust references that remains valid until
///   [`arch_reset_suspended_general_regs`] is called or the thread exits.
pub unsafe fn arch_set_suspended_general_regs(
    thread: *mut Thread,
    source: GeneralRegsSource,
    iframe: *mut c_void,
) {
    // SAFETY: The caller guarantees `thread`, and `thread_arch` only offsets the pointer.
    let arch = unsafe { thread_arch(thread) };
    // SAFETY: The caller has exclusive access to the field.
    debug_assert!(unsafe { (*arch).suspended_general_regs.is_null() });
    debug_assert!(!iframe.is_null());
    debug_assert!(source == GeneralRegsSource::Iframe, "invalid source {}\n", source as u32);
    // SAFETY: As above.
    unsafe { (*arch).suspended_general_regs = iframe.cast() };
}

/// Clears the record that [`arch_set_suspended_general_regs`] made.
///
/// # Safety
///
/// `thread` must point to a live [`Thread`] with exclusive access to its `suspended_general_regs`
/// field (holding `thread.lock()`).
pub unsafe fn arch_reset_suspended_general_regs(thread: *mut Thread) {
    // SAFETY: The caller guarantees `thread` and exclusive access to the field.
    unsafe { (*thread_arch(thread)).suspended_general_regs = core::ptr::null_mut() };
}
