// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V 64 thread initialization, context switching, and register management.

use super::arch::{
    RISCV64_CSR_SSTATUS, RISCV64_CSR_SSTATUS_FS_INITIAL, RISCV64_CSR_SSTATUS_FS_MASK,
    RISCV64_CSR_SSTATUS_FS_SHIFT, RISCV64_CSR_SSTATUS_SD, RISCV64_CSR_SSTATUS_SPIE,
    RISCV64_CSR_SSTATUS_UXL_64BIT, RISCV64_CSR_SSTATUS_VS_INITIAL, RISCV64_CSR_SSTATUS_VS_MASK,
    RISCV64_CSR_SSTATUS_VS_SHIFT, riscv64_csr_read,
};
use super::vm::is_user_accessible;
use super::{GeneralRegsSource, Iframe, UserEntryState};
use crate::kernel::thread::{Thread, ThreadLockGuard};
use core::sync::atomic::{AtomicBool, Ordering};
use debug::{dprintf, ltracef};
use zx_types::{ZX_TLS_STACK_GUARD_OFFSET, ZX_TLS_UNSAFE_SP_OFFSET, zx_restricted_state_t};

#[allow(dead_code)]
const LOCAL_TRACE: u32 = 0;

/// Register state layout used by `riscv64_context_switch()`.
#[repr(C, align(16))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Riscv64ContextSwitchFrame {
    pub ra: u64, // return address (x1)
    pub tp: u64, // thread pointer
    pub gp: u64, // shadow-call-stack pointer (x3)
    pub s0: u64, // x8-x9
    pub s1: u64,
    pub s2: u64, // x18-x26
    pub s3: u64,
    pub s4: u64,
    pub s5: u64,
    pub s6: u64,
    pub s7: u64,
    pub s8: u64,
    pub s9: u64,
    pub s10: u64,
}

/// Double precision floating point state at context switch time.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Riscv64FpuState {
    pub f: [u64; 32],
    pub fcsr: u32,
}

/// Vector register state at context switch time.
///
/// Reuses `zx_riscv64_thread_state_vector_regs_t` out of convenience; unintended layout changes are
/// caught by the static assertions against `RISCV64_VECTOR_STATE_*` below.
pub type Riscv64VectorState = riscv64_types_bindings::zx_riscv64_thread_state_vector_regs_t;

/// Architecture-specific thread state for RISC-V 64.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ArchThread {
    // The compiler knows the position of these two fields relative to `tp`, which is what
    // `__builtin_thread_pointer()` returns. `tp` points at `sp` (the thread pointer location).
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

    /// If non-zero, address to return to on data fault.
    pub(super) data_fault_resume: u64,

    /// Whether the floating-point state was ever modified on this thread.
    pub(super) fpu_dirty: bool,
    /// Whether the vector state was ever modified on this thread.
    pub(super) vector_dirty: bool,

    /// Full snapshot of the double-precision floating-point state at context switch time.
    pub(super) fpu_state: Riscv64FpuState,
    /// Full snapshot of the vector state at context switch time.
    pub(super) vector_state: Riscv64VectorState,
}

// SAFETY: Every field of `ArchThread` is an integer, raw pointer, `bool`, or `#[repr(C)]` struct
// of integers/arrays (`Riscv64FpuState`, `Riscv64VectorState`), for which all-zero bytes are a
// valid initialized representation.
unsafe impl pin_init::Zeroable for ArchThread {}

/// Byte offset of the thread pointer location (`sp`) within [`Thread`].
const THREAD_POINTER_LOCATION_OFFSET: usize =
    crate::kernel::thread::ARCH_OFFSET + core::mem::offset_of!(ArchThread, sp);

const _: () = {
    assert!(
        core::mem::size_of::<Riscv64ContextSwitchFrame>()
            == riscv64_asm_bindings::SIZEOF_CONTEXT_SWITCH_FRAME as usize
    );
    assert!(core::mem::size_of::<Riscv64ContextSwitchFrame>().is_multiple_of(16));
    assert!(core::mem::align_of::<Riscv64ContextSwitchFrame>() == 16);
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, ra)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_RA as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, tp)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_TP as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, gp)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_GP as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s0)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S0 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s1)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S1 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s2)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S2 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s3)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S3 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s4)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S4 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s5)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S5 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s6)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S6 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s7)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S7 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s8)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S8 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s9)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S9 as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64ContextSwitchFrame, s10)
            == riscv64_asm_bindings::CONTEXT_SWITCH_FRAME_OFFSET_S10 as usize
    );

    assert!(core::mem::size_of::<Riscv64FpuState>() == 264);
    assert!(core::mem::align_of::<Riscv64FpuState>() == 8);
    assert!(core::mem::offset_of!(Riscv64FpuState, f) == 0);
    assert!(core::mem::offset_of!(Riscv64FpuState, fcsr) == 8 * 32);

    assert!(core::mem::size_of::<Riscv64VectorState>() == 544);
    assert!(core::mem::align_of::<Riscv64VectorState>() == 8);
    assert!(
        core::mem::offset_of!(Riscv64VectorState, v)
            == riscv64_asm_bindings::RISCV64_VECTOR_STATE_V as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64VectorState, vcsr)
            == riscv64_asm_bindings::RISCV64_VECTOR_STATE_VCSR as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64VectorState, vstart)
            == riscv64_asm_bindings::RISCV64_VECTOR_STATE_VSTART as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64VectorState, vl)
            == riscv64_asm_bindings::RISCV64_VECTOR_STATE_VL as usize
    );
    assert!(
        core::mem::offset_of!(Riscv64VectorState, vtype)
            == riscv64_asm_bindings::RISCV64_VECTOR_STATE_VTYPE as usize
    );

    assert!(
        (core::mem::offset_of!(ArchThread, stack_guard) as isize
            - core::mem::offset_of!(ArchThread, sp) as isize)
            == ZX_TLS_STACK_GUARD_OFFSET
    );
    assert!(
        (core::mem::offset_of!(ArchThread, unsafe_sp) as isize
            - core::mem::offset_of!(ArchThread, sp) as isize)
            == ZX_TLS_UNSAFE_SP_OFFSET
    );
    assert!(THREAD_POINTER_LOCATION_OFFSET.is_multiple_of(8));
};

// Scratch word of memory to store into during context switches to wipe out any existing
// memory reservation in an LR/SC sequence.
#[repr(C, align(64))]
struct MemoryReservationScratch(u32);
static mut MEMORY_RESERVATION_SCRATCH: MemoryReservationScratch = MemoryReservationScratch(0);

/// Set once the boot CPU transitions `tp` from physboot's temporary fake `ArchTempThreadAbi` to a
/// constructed `Thread`.
static BOOT_THREAD_CONSTRUCTED: AtomicBool = AtomicBool::new(false);

/// Returns whether CPU 0 has installed a real `Thread` in `tp`.
///
/// Secondary CPUs start only after this becomes `true` and enter the kernel with `tp` already
/// pointing to a freshly allocated `Thread`, so once `true`, `current_get()` refers to a real
/// `Thread` on every CPU.
pub(super) fn boot_thread_constructed() -> bool {
    BOOT_THREAD_CONSTRUCTED.load(Ordering::Acquire)
}

unsafe extern "C" {
    pub fn riscv64_context_switch(old_sp: *mut usize, new_sp: usize);
}

/// Returns the current compiler thread pointer (`tp`).
///
/// Reads `tp` via inline assembly omitting `pure`, `readonly`, and `nomem` so each call reads the
/// register afresh and is never CSE'd or reordered across early-boot [`arch_set_current_thread`]
/// (for example when `lk_main` updates the early-boot stack guard before installing the initial
/// `Thread`, or when [`arch_thread_construct_first`] inspects the early-boot thread pointer).
/// Hot-path callers should use [`arch_get_current_thread`] instead.
///
/// # Safety
///
/// Matches the cross-architecture [`crate::arch_rs::api::ArchGetCurrentCompilerThreadPointerFn`]
/// contract; on riscv64, the caller must ensure `tp` is initialized for the calling hart (true
/// from early boot onward, before any riscv64 kernel Rust runs).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn arch_get_current_compiler_thread_pointer() -> *mut u8 {
    let tp: usize;
    // SAFETY: Caller guarantees `tp` is initialized for the calling hart. Reading `tp` into an
    // output register does not touch the stack (`nostack`) or flags (`preserves_flags`). Omitting
    // `pure`, `readonly`, and `nomem` ensures each call reads `tp` afresh and is never CSE'd or
    // reordered across `arch_set_current_thread`.
    unsafe {
        core::arch::asm!("mv {}, tp", out(reg) tp, options(nostack, preserves_flags));
    }
    core::ptr::with_exposed_provenance_mut(tp)
}

/// Returns the current thread pointer out of the CPU-local thread context pointer in `tp`.
///
/// Uses `options(pure, nomem, nostack, preserves_flags)` to match C++
/// `__builtin_thread_pointer()` (`llvm.thread.pointer`, which is `memory(none)`), allowing LLVM
/// to CSE repeated `mv ..., tp` reads across memory writes, atomics, and calls. Because `tp` is
/// per-thread and preserved across context switches and hart migrations, its value is invariant
/// for any running thread once [`arch_thread_construct_first`] has installed it.
///
/// During early boot (before [`arch_thread_construct_first`]), `tp` points to a fake
/// `arch_thread` region, so the returned pointer is a base-shifted fake `Thread` address.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `tp` is initialized to an at-least-8-byte-aligned thread pointer location (either a
///   `Thread`'s `ArchThread::sp` or the early-boot thread-ABI handoff region).
/// - `tp` is invariant across the enclosing post-inlining function: this function must not execute
///   in the same function/inlining scope as [`arch_set_current_thread`] or a mutating
///   [`arch_thread_construct_first`] (before or after), because `options(pure, nomem)` permits
///   LLVM both to CSE repeated reads across calls and to hoist a single post-install read above an
///   inlined `mv tp, ...`. Early-boot code spanning `arch_set_current_thread` must either isolate
///   both the transition and any post-install continuation behind `#[inline(never)]` boundaries or
///   use [`arch_get_current_compiler_thread_pointer`].
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn arch_get_current_thread() -> *mut Thread {
    // Use the cpu local thread context pointer to store current_thread.
    let tp_addr: usize;
    // SAFETY: Caller guarantees `tp` is initialized for the calling hart and is invariant across
    // the enclosing post-inlining function (neither preceded nor followed by
    // `arch_set_current_thread` or a mutating `arch_thread_construct_first` in the same inlining
    // scope). `tp` is per-thread and preserved across context switches and hart migrations, so
    // reading it has no memory dependencies (`pure, nomem`) and does not touch the stack or flags
    // (`nostack, preserves_flags`).
    unsafe {
        core::arch::asm!(
            "mv {}, tp",
            out(reg) tp_addr,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    let tp = core::ptr::with_exposed_provenance_mut::<u8>(tp_addr);
    // SAFETY: Caller guarantees `tp` is at least 8-byte aligned (true for both `Thread` and
    // early-boot `ArchTempThreadAbi`), and `THREAD_POINTER_LOCATION_OFFSET` is statically asserted
    // to be a multiple of 8. Hinting alignment on `tp` before subtracting lets LLVM eliminate
    // redundant debug alignment checks on downstream raw-pointer field accesses.
    unsafe { core::hint::assert_unchecked(tp.addr().is_multiple_of(8)) };
    // Use `wrapping_byte_sub` rather than `byte_sub` because during early boot `tp` points to a
    // fake `arch_thread` region whose base-shifted `Thread` address is not in bounds of an
    // allocation.
    tp.wrapping_byte_sub(THREAD_POINTER_LOCATION_OFFSET).cast::<Thread>()
}

/// Points `tp` at `t`'s `ArchThread::sp` (the thread pointer location), which makes `t` the
/// current thread.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Interrupts are disabled on the calling hart.
/// - `t` is non-null, properly aligned to `align_of::<Thread>()`, and points to a live (not
///   freed), valid `Thread` dedicated to the calling hart (not concurrently running on another
///   hart) whose thread-ABI fields (`stack_guard`, `unsafe_sp`) are set (with `stack_guard`
///   matching the calling hart's current stack guard if any active stack frame performs a
///   stack-protector check on return, and `unsafe_sp` matching the calling hart's current
///   `unsafe_sp` if safe-stack is enabled) and that remains live while installed in `tp`, since
///   code reads them through the thread pointer from then on.
/// - No call to [`arch_get_current_thread`] or [`crate::kernel::thread::current_get`] executes in
///   the same post-inlining function as this call (before or after), because those reads use
///   `options(pure, nomem)` and require `tp` to be invariant across their enclosing function.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
unsafe fn arch_set_current_thread(t: *mut Thread) {
    let tp = t.wrapping_byte_add(THREAD_POINTER_LOCATION_OFFSET).expose_provenance();
    // SAFETY: Caller guarantees interrupts are disabled, `t` is a non-null, properly aligned, live
    // `Thread` dedicated to this hart whose `stack_guard` and `unsafe_sp` (matching active frames)
    // are initialized and that remains live while installed in `tp`, and no
    // `arch_get_current_thread` / `current_get` call executes in the same post-inlining function.
    // The block omits `pure`, `nomem`, and `readonly` to prevent compiler reordering across the
    // setting, ensuring all previous stores to `t` (e.g., initialization) have completed before
    // installation and subsequent `arch_get_current_compiler_thread_pointer` reads observe the new
    // `tp`.
    unsafe {
        core::arch::asm!("mv tp, {tp}", tp = in(reg) tp, options(nostack, preserves_flags));
    }
}

/// Returns a pointer to the RISC-V 64 architectural state embedded in `thread`.
///
/// This is a thin typed wrapper over the generic `kernel::thread::get_arch()` facade;
/// it performs wrapping pointer arithmetic only and never dereferences `thread`, so it is
/// usable during early boot when the thread is not yet fully constructed.
///
/// # Safety
///
/// Caller must ensure `thread` is a `Thread` pointer (or base-shifted early-boot fake thread
/// pointer) whose offset by `crate::kernel::thread::ARCH_OFFSET` yields the target `ArchThread`.
#[inline(always)]
pub(super) unsafe fn thread_arch(thread: *mut Thread) -> *mut ArchThread {
    // SAFETY: The caller guarantees `thread` (possibly a base-shifted early-boot pointer) offsets
    // by `ARCH_OFFSET` to the target `ArchThread`; `get_arch` only offsets the pointer.
    unsafe { crate::kernel::thread::get_arch(thread) }
}

/// [`thread_arch`] for a `*const Thread`, whose arch state is only read.
///
/// # Safety
///
/// Caller guarantees `thread` points to a `Thread`; the result is only an offset of `thread`.
#[inline(always)]
pub(super) unsafe fn thread_arch_const(thread: *const Thread) -> *const ArchThread {
    // SAFETY: As for `thread_arch`, which only offsets the pointer; nothing is written through it.
    unsafe { crate::kernel::thread::get_arch(thread.cast_mut()).cast_const() }
}

/// Returns the architectural state of the thread whose lock `guard` holds.
///
/// # Safety
/// The thread must not run while the reference lives: it is suspended or stopped in an exception,
/// as the debugger register accessors require of their callers. Its lock keeps out other code
/// that takes it.
pub(super) unsafe fn locked_thread_arch<'a>(guard: &'a ThreadLockGuard<'_>) -> &'a ArchThread {
    // SAFETY: the lock and the caller's guarantee leave no writer while the borrow lives.
    unsafe { &*thread_arch(guard.thread()) }
}

/// Mutable variant of [`locked_thread_arch`].
///
/// # Safety
/// As for [`locked_thread_arch`].
pub(super) unsafe fn locked_thread_arch_mut<'a>(
    guard: &'a mut ThreadLockGuard<'_>,
) -> &'a mut ArchThread {
    // SAFETY: as for `locked_thread_arch`; borrowing the guard uniquely makes this the only
    // reference handed out.
    unsafe { &mut *thread_arch(guard.thread()) }
}

/// Initializes the architectural state of `thread` so that its first context switch enters
/// `entry_point` at the top of its stack.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `thread` points to a live (not freed), valid [`Thread`] that is not currently running and to
///   which the caller has exclusive access (holding `thread.lock()`, or owning the unpublished
///   thread while constructing it).
/// - `thread` has an initialized `KernelStack` whose top (`get_stack_top(thread)`) is 16-byte (and
///   `align_of::<Iframe>()`) aligned with at least
///   `size_of::<Iframe>() + size_of::<Riscv64ContextSwitchFrame>()` writable bytes below
///   `stack_top` and an initialized shadow call stack (`get_shadow_call_base(thread)`), and
///   `entry_point` is a valid thread trampoline that never returns.
pub unsafe fn arch_thread_initialize(thread: *mut Thread, entry_point: usize) {
    debug_assert!(!thread.is_null());

    // SAFETY: The caller guarantees `thread` is valid and locked.
    let arch = unsafe { thread_arch(thread) };

    // zero out the entire arch state, including fpu state, which defaults to all zero
    // SAFETY: `arch` points at the thread's `ArchThread`, which is correctly sized
    // and aligned for `ArchThread`.
    unsafe { core::ptr::write(arch, ArchThread::default()) };

    // create a default stack frame on the stack
    // SAFETY: The caller guarantees `thread` is valid.
    let mut stack_top = unsafe { crate::kernel::thread::get_stack_top(thread) };

    // Always leave space at the very top for an iframe.
    stack_top -= core::mem::size_of::<Iframe>();
    debug_assert_eq!(stack_top % core::mem::align_of::<Iframe>(), 0);
    debug_assert_eq!(stack_top % 16, 0);

    // SAFETY: The thread's stack has room below `stack_top` for the context switch
    // frame, and `stack_top` is 16-byte aligned as asserted above.
    let frame = unsafe {
        let frame_ptr = (stack_top as *mut Riscv64ContextSwitchFrame).sub(1);

        // set the stack pointer
        (*arch).sp = frame_ptr.expose_provenance();

        &mut *frame_ptr
    };

    // fill in the entry point
    frame.ra = entry_point as u64;

    // shadow call stack grows up
    // SAFETY: The caller guarantees `thread` is valid.
    frame.gp = unsafe { crate::kernel::thread::get_shadow_call_base(thread) } as u64;

    // set the thread pointer that will be restored on the first context switch
    // SAFETY: `arch` lies within the live `Thread` allocation; `&raw const (*arch).sp` is a raw
    // projection that preserves full allocation provenance without reading `sp`, and
    // `.expose_provenance()` exposes it for `tp` recovery in `arch_get_current_thread`.
    frame.tp = unsafe { (&raw const (*arch).sp).expose_provenance() as u64 };
}

/// Construct the first thread on the current CPU.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Interrupts are disabled on the calling hart.
/// - `tp` still points to the early-boot fake `arch_thread` (or `thread` itself on secondary
///   harts).
/// - `thread` is non-null, properly aligned to `align_of::<Thread>()`, and points to a live, newly
///   constructed `Thread` dedicated to the calling hart (not concurrently running on another hart)
///   that remains live while installed as the current thread.
/// - Whenever `tp` is updated (i.e., when `tp` does not already point to `thread`, as on the boot
///   hart), no call to [`arch_get_current_thread`] or [`crate::kernel::thread::current_get`]
///   executes in the same post-inlining function as this call (before or after), because those
///   reads use `options(pure, nomem)` and require `tp` to be invariant across their enclosing
///   function (callers must isolate any post-install continuation behind an `#[inline(never)]`
///   boundary).
#[inline(never)]
pub unsafe fn arch_thread_construct_first(thread: *mut Thread) {
    // Note: the C++ this replaced was annotated `__NO_SAFESTACK`, which suppresses both
    // safe-stack and shadow-call-stack.  Rust has no per-function equivalent, and kernel
    // Rust on riscv64 is built with `-Zsanitizer=shadow-call-stack`, so unlike the C++
    // this function does get a shadow call stack prologue.  That is harmless here: `gp`
    // is already a valid shadow call stack pointer by the time this is reached, the
    // push/pop is balanced within this frame, and the `tp` change made at the end is
    // never observed by it.  Safe stack is not enabled for the kernel at all.
    debug_assert!(!thread.is_null());

    // In the case of the boot CPU, `initial` doesn't actually point to real
    // memory yet; in the case of secondaries though, `initial` will already
    // be `thread` and set at the thread pointer (during `PhysicalBootstrap::sbi_entry()`).
    // Read `tp` via `arch_get_current_compiler_thread_pointer()` (which omits `pure`, `readonly`,
    // and `nomem`) rather than `arch_get_current_thread()` so this early-boot read is never CSE'd
    // or reordered across `arch_set_current_thread()`. Keeping `arch_thread_construct_first`
    // `#[inline(never)]` additionally prevents `arch_set_current_thread()` from inlining into
    // callers where LLVM could otherwise hoist a single post-install `pure, nomem`
    // `arch_get_current_thread()` read above `mv tp, ...`.
    // SAFETY: Caller guarantees `tp` points to the 8-byte-aligned early-boot thread-ABI handoff
    // region (boot hart) or `thread`'s `ArchThread::sp` (secondary harts).
    let initial: *mut Thread = unsafe { arch_get_current_compiler_thread_pointer() }
        .wrapping_byte_sub(THREAD_POINTER_LOCATION_OFFSET)
        .cast();
    if initial == thread {
        return;
    }

    // In the case of the boot CPU, physboot handed off a temporary region of
    // memory covering the subset of `arch_thread` dealing in the thread ABI. So
    // `initial` is indeed fake, but accessing its `stack_guard` and
    // `unsafe_sp` members is kosher.
    //
    // SAFETY: Caller guarantees `tp` points to physboot's early-boot thread-ABI handoff region
    // (when `initial != thread`), so `initial` is a base-shifted pointer whose offset by
    // `ARCH_OFFSET` yields `fake_arch` covering the 8-byte-aligned, initialized `stack_guard` and
    // `unsafe_sp` fields; `thread` points to the uniquely owned, newly constructed `Thread`, so
    // `thread_arch(thread)` yields its writable `ArchThread` and no reference to the partially
    // fake `ArchThread` is formed.
    unsafe {
        let fake_arch = thread_arch(initial);
        let arch = thread_arch(thread);

        // Copy over the thread ABI values from the temporary region into the first
        // thread.
        (*arch).stack_guard = (*fake_arch).stack_guard;
        (*arch).unsafe_sp = (*fake_arch).unsafe_sp;
    }

    // SAFETY: Caller guarantees interrupts are disabled and `thread` is a non-null, properly
    // aligned, live `Thread` dedicated to this hart that remains live while installed;
    // `stack_guard` and `unsafe_sp` were copied from the calling hart's current thread-ABI region
    // above so they match any active frames. `arch_thread_construct_first` is `#[inline(never)]`
    // and does not call `arch_get_current_thread` or `current_get` (reading `tp` only via
    // `arch_get_current_compiler_thread_pointer`), so no `pure, nomem` `tp` read executes in the
    // same post-inlining function.
    unsafe { arch_set_current_thread(thread) };
    BOOT_THREAD_CONSTRUCTED.store(true, Ordering::Release);
}

/// Prepare an architectural iframe for entering userspace.
///
/// # Safety
/// Caller guarantees `out` points to storage that is valid for writes of an `Iframe`.
pub unsafe fn arch_prepare_uspace(state: &UserEntryState, out: *mut Iframe) {
    // Saved interrupt enable (so that interrupts are enabled when returning
    // to user space). Current interrupt enable state set to disabled, which
    // will matter when the arch_uspace_entry loads sstatus temporarily
    // before switching to user space. Set user space bitness to 64bit. Set
    // the FPU and vector registers to the initial state, with the implicit
    // assumption that the context switch routine would have defaulted the
    // FPU/vector state at the time this thread enters user space. All other
    // bits set to zero, default options.
    let mut status =
        RISCV64_CSR_SSTATUS_SPIE | RISCV64_CSR_SSTATUS_UXL_64BIT | RISCV64_CSR_SSTATUS_FS_INITIAL;
    let has_vec = super::feature::has_vector();
    if has_vec {
        status |= RISCV64_CSR_SSTATUS_VS_INITIAL;
    }
    // SAFETY: The caller guarantees `out` is valid for writes; every field of the
    // `Iframe` is initialized here, so no uninitialized state reaches user space.
    unsafe {
        core::ptr::write(
            out,
            Iframe {
                status,
                regs: zx_restricted_state_t {
                    pc: state.pc,
                    sp: state.sp,
                    gp: state.abi_reg,
                    tp: state.tp,
                    a0: state.arg1,
                    a1: state.arg2,
                    ..Default::default()
                },
            },
        )
    };
}

/// Switch to user mode, set the user stack pointer to user_stack_top, save the
/// top of the kernel stack pointer.
/// # Safety
/// Caller guarantees `iframe` is a valid pointer.
pub unsafe fn arch_enter_uspace(iframe: *const Iframe) -> ! {
    debug_assert!(!iframe.is_null());
    // SAFETY: Accesses thread stack top and jumps to user return routine.
    unsafe {
        let ct = crate::kernel::thread::current_get();
        let iframe_ref = &*iframe;
        let stack_top = crate::kernel::thread::get_stack_top(ct);

        ltracef!(
            "pc {:#x} sp {:#x} a0 {:#x} a1 {:#x}\n",
            iframe_ref.regs.pc,
            stack_top,
            iframe_ref.regs.a0,
            iframe_ref.regs.a1,
        );

        assert!(is_user_accessible(iframe_ref.regs.pc as usize));

        // arch_thread_initialize() left space so the base of the stack won't overlap
        // with anything currently in use. This function won't return, but instead
        // will abandon all the kernel register and stack state to start fresh at the
        // top of the machine stack and the base of the shadow call stack.
        let user_iframe = (stack_top as *mut Iframe).sub(1);
        core::ptr::copy_nonoverlapping(iframe, user_iframe, 1);

        let scsp = crate::kernel::thread::get_shadow_call_base(ct);

        // Disable interrupts and then warp into the stvec.S code as if just
        // returning from Riscv64UserException after entering the kernel for a user
        // mode exception. To that code, it looks just like this initial iframe was
        // the interrupted user state now being resumed.
        super::arch::arch_disable_ints();
        core::arch::asm!(
            "mv sp, {sp}",
            "mv gp, {gp}",
            "tail Riscv64ReturnToUser",
            "unimp",
            sp = in(reg) user_iframe,
            gp = in(reg) scsp,
            options(noreturn),
        );
    }
}

/// Perform architecture context switch between threads.
///
/// # Safety
///
/// The caller must ensure that supervisor-mode interrupts are disabled on the calling hart,
/// `old_thread` and `new_thread` are distinct (`old_thread != new_thread`) live `Thread`s whose
/// locks the caller holds (with no conflicting `ChainLockProof` or live borrow of `old_thread`'s
/// lock-protected state), `old_thread` is the calling hart's current thread, `new_thread` is ready
/// to run (not running on any hart) with a valid initialized `ArchThread` (`sp`, FPU, and vector
/// state), and `new_thread` remains live while installed as the calling hart's current thread.
pub unsafe fn arch_context_switch(old_thread: *mut Thread, new_thread: *mut Thread) {
    debug_assert!(!old_thread.is_null());
    debug_assert!(!new_thread.is_null());
    debug_assert!(super::arch::arch_ints_disabled());

    if LOCAL_TRACE != 0 {
        // SAFETY: Both threads are valid per this function's contract.
        unsafe {
            let old_name = crate::kernel::thread::Thread::name_copy_ptr(old_thread);
            let new_name = crate::kernel::thread::Thread::name_copy_ptr(new_thread);
            ltracef!("old {:p} ({}), new {:p} ({})\n", old_thread, old_name, new_thread, new_name);
        }
    }

    // Wipe out any LR/SC reservations this cpu may have.
    // SAFETY: a store-conditional to a dedicated scratch word. It clobbers nothing
    // but that word and `zero`, and its only effect is to break any outstanding
    // reservation on this hart.
    unsafe {
        core::arch::asm!(
            "sc.w zero, zero, ({scratch})",
            scratch = in(reg) core::ptr::addr_of_mut!(MEMORY_RESERVATION_SCRATCH),
            options(nostack),
        );
    }

    // FPU and vector context switch
    // Based on a combination of the current hardware state and whether or not the
    // threads have the dirty flags set, conditionally save and/or restore
    // hardware state.
    if LOCAL_TRACE != 0 {
        // SAFETY: `sstatus` is always readable in supervisor mode, and both threads
        // are valid per this function's contract, so `thread_arch()` -- which is
        // offset arithmetic only -- yields a live `ArchThread`.
        unsafe {
            let status = riscv64_csr_read::<RISCV64_CSR_SSTATUS>();
            let fpu_status = status & RISCV64_CSR_SSTATUS_FS_MASK;
            let vector_status = status & RISCV64_CSR_SSTATUS_VS_MASK;
            let old_arch = thread_arch(old_thread);
            let new_arch = thread_arch(new_thread);
            ltracef!(
                "fpu: sstatus.fp {:#x}, sstatus.vs {:#x}, sd {}, old.dirty {}, new.dirty {}\n",
                fpu_status >> RISCV64_CSR_SSTATUS_FS_SHIFT,
                vector_status >> RISCV64_CSR_SSTATUS_VS_SHIFT,
                ((status & RISCV64_CSR_SSTATUS_SD) != 0) as u32,
                (*old_arch).fpu_dirty as u32,
                (*new_arch).fpu_dirty as u32,
            );
        }
    }

    let current_fpu_status = super::fpu::riscv64_fpu_status();
    let current_vector_status = super::vector::riscv64_vector_status();
    // SAFETY: `old_thread` is valid and locked by the caller with no conflicting
    // `ChainLockProof` or live borrow of `old_thread`'s lock-protected state.
    if !unsafe { crate::kernel::thread::is_user_state_saved_locked(old_thread) } {
        // Save the fpu and vector state for the old (current) thread, depending on
        // whether the fpu or vector hardware is currently in the initial state.
        debug_assert_eq!(old_thread, crate::kernel::thread::current_get());
        // SAFETY: `old_thread` is valid, and it is the running thread -- asserted
        // just above -- so its hardware state is the state being saved.
        unsafe {
            super::fpu::riscv64_thread_fpu_save(old_thread, current_fpu_status);
            if super::feature::has_vector() {
                super::vector::riscv64_thread_vector_save(old_thread, current_vector_status);
            }
        }
    }

    // Always restore the new thread's fpu and vector state even if it is
    // probably going to be restored by a higher layer later with a call to
    // arch_restore_user_state. Though it may be extra work in this case, it
    // avoids potential issues with state getting out of sync if the kernel
    // panicked or the higher layer forgot to restore.
    // SAFETY: `new_thread` is valid per this function's contract, and it is the
    // thread about to run, so its saved state is what the hardware should hold.
    unsafe {
        super::fpu::riscv64_thread_fpu_restore(new_thread, current_fpu_status);
        if super::feature::has_vector() {
            super::vector::riscv64_thread_vector_restore(new_thread, current_vector_status);
        }
    }

    // Set the percpu in_restricted_mode field.
    // SAFETY: `new_thread` is valid per this function's contract, `s11` is initialized on the
    // calling hart during context switch with interrupts disabled, and `in_restricted` matches the
    // incoming thread's restricted-mode state immediately before switching to it.
    unsafe {
        let in_restricted = crate::kernel::thread::in_restricted(new_thread);
        super::mp::arch_set_restricted_flag(in_restricted);
    }

    // Regular integer context switch.
    // SAFETY: both threads are valid per this function's contract, so `thread_arch()`
    // yields live `ArchThread`s; `riscv64_context_switch` saves the callee-saved
    // registers to `old_arch.sp` and resumes from `new_arch.sp`, which is what every
    // `ArchThread` is initialized to hold.
    unsafe {
        let old_arch = thread_arch(old_thread);
        let new_arch = thread_arch(new_thread);
        riscv64_context_switch(core::ptr::addr_of_mut!((*old_arch).sp), (*new_arch).sp);
    }
}

/// Dump architecture thread info to console.
///
/// # Safety
///
/// `thread` must point to a valid, live, initialized [`Thread`]. The caller must either hold
/// `thread`'s lock or be in a kernel panic, where the reads are best effort and may observe
/// concurrent updates.
pub unsafe fn arch_dump_thread(thread: *const Thread) {
    debug_assert!(!thread.is_null());
    // SAFETY: Caller guarantees `thread` is valid and either holds its lock or is in a panic.
    unsafe {
        if !crate::kernel::thread::is_running(thread) {
            let arch = thread_arch_const(thread);
            dprintf!(INFO, "\tarch: ");
            dprintf!(INFO, "sp {:#x}\n", (*arch).sp);
        }
    }
}

/// Get the blocked frame pointer of a thread.
///
/// # Safety
///
/// `thread` must point to a valid, live, blocked [`Thread`] whose lock the caller holds and whose
/// saved `sp` points to a valid `Riscv64ContextSwitchFrame`.
pub unsafe fn arch_thread_get_blocked_fp(thread: *const Thread) -> usize {
    debug_assert!(!thread.is_null());
    if !crate::arch_rs::with_frame_pointers() {
        return 0;
    }
    // SAFETY: Caller guarantees `thread` is a valid blocked thread with its lock held.
    unsafe {
        let arch = thread_arch_const(thread);
        let sp = (*arch).sp;
        debug_assert!(sp != 0);
        if sp == 0 {
            return 0;
        }
        let frame = core::ptr::with_exposed_provenance::<Riscv64ContextSwitchFrame>(sp);
        (*frame).s0 as usize
    }
}

/// Saves the current user thread's FPU and vector register state into `thread`'s [`ArchThread`].
///
/// # Safety
///
/// - Interrupts must be disabled on the calling hart (`arch_ints_disabled()`).
/// - `thread` must point to the valid, live, currently executing user [`Thread`]
///   (`thread == current_get()`, `is_user_thread(thread)`) with its lock held (`thread.lock()`).
/// - The FPU (and vector extension when `feature::has_vector()` is true) must be enabled on the
///   calling hart (`sstatus.fs != Off`, `sstatus.vs != Off`).
pub unsafe fn arch_save_user_state(thread: *mut Thread) {
    debug_assert!(!thread.is_null());
    // SAFETY: Caller guarantees interrupts are disabled, the FPU is enabled, and `thread` is the
    // live current user thread with its lock held.
    unsafe { super::fpu::riscv64_thread_fpu_save(thread, super::fpu::riscv64_fpu_status()) };
    if super::feature::has_vector() {
        // SAFETY: As above, and only reached when the vector extension is present and enabled.
        unsafe {
            super::vector::riscv64_thread_vector_save(
                thread,
                super::vector::riscv64_vector_status(),
            )
        };
    }
    // Not saving debug state because there isn't any.
}

/// Restores the current user thread's FPU and vector register state from `thread`'s
/// [`ArchThread`].
///
/// # Safety
///
/// - Interrupts must be disabled on the calling hart (`arch_ints_disabled()`).
/// - `thread` must point to the valid, live, currently executing user [`Thread`]
///   (`thread == current_get()`, `is_user_thread(thread)`) with its lock held (`thread.lock()`)
///   and valid saved FPU/vector state in its [`ArchThread`].
pub unsafe fn arch_restore_user_state(thread: *const Thread) {
    debug_assert!(!thread.is_null());
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is the live current user
    // thread with its lock held and valid saved FPU state.
    unsafe { super::fpu::riscv64_thread_fpu_restore(thread, super::fpu::riscv64_fpu_status()) };
    if super::feature::has_vector() {
        // SAFETY: As above, and only reached when the vector extension is present.
        unsafe {
            super::vector::riscv64_thread_vector_restore(
                thread,
                super::vector::riscv64_vector_status(),
            )
        };
    }
}

/// Records `iframe` as `thread`'s suspended general-purpose registers for debugger and exception
/// access.
///
/// # Safety
///
/// - `thread` must point to a live, valid [`Thread`] with exclusive access to its
///   `arch.suspended_general_regs` field (holding `thread.lock()`), and
///   `arch.suspended_general_regs` must currently be null.
/// - `source` must be [`GeneralRegsSource::Iframe`].
/// - `iframe` must be a non-null, properly aligned pointer to a live, initialized, writable
///   [`Iframe`] with no conflicting Rust references that remains valid until
///   [`arch_reset_suspended_general_regs`] is called or the thread exits.
pub unsafe fn arch_set_suspended_general_regs(
    thread: *mut Thread,
    source: GeneralRegsSource,
    iframe: *mut core::ffi::c_void,
) {
    debug_assert!(!thread.is_null());
    debug_assert!(!iframe.is_null());
    debug_assert_eq!(source, GeneralRegsSource::Iframe);
    // SAFETY: Caller guarantees `thread` is live with exclusive access to
    // `arch.suspended_general_regs`; raw pointer projection avoids creating `&mut ArchThread`
    // while a `&Thread` reference may be live.
    unsafe {
        let arch = thread_arch(thread);
        debug_assert!((*arch).suspended_general_regs.is_null());
        (*arch).suspended_general_regs = iframe.cast();
    }
}

/// Clears `thread`'s suspended general-purpose register pointer previously installed by
/// [`arch_set_suspended_general_regs`].
///
/// # Safety
///
/// `thread` must point to a live, valid [`Thread`] with exclusive access to its
/// `arch.suspended_general_regs` field (holding `thread.lock()`).
pub unsafe fn arch_reset_suspended_general_regs(thread: *mut Thread) {
    debug_assert!(!thread.is_null());
    // SAFETY: Caller guarantees `thread` is live with exclusive access to
    // `arch.suspended_general_regs`; raw pointer projection avoids creating `&mut ArchThread`
    // while a `&Thread` reference may be live.
    unsafe {
        (*thread_arch(thread)).suspended_general_regs = core::ptr::null_mut();
    }
}

#[cfg(ktest)]
/// Tests for RISC-V 64 thread initialization, context switches, and register state.
#[unittest::suite(name = "riscv64_thread")]
mod tests {
    use unittest::{assert_eq, assert_true};

    /// Test UserEntryState translation in arch_prepare_uspace.
    #[test]
    fn test_user_entry_state_prepare_uspace() {
        let state = UserEntryState {
            pc: 0x1000_0000,
            sp: 0x2000_0000,
            arg1: 10,
            arg2: 20,
            tp: 0x3000_0000,
            abi_reg: 0x4000_0000,
        };
        let mut iframe = core::mem::MaybeUninit::<Iframe>::uninit();
        // SAFETY: `iframe` is valid storage for an `Iframe`, which
        // `arch_prepare_uspace` initializes in full.
        let iframe = unsafe {
            arch_prepare_uspace(&state, iframe.as_mut_ptr());
            iframe.assume_init()
        };
        assert_eq!(iframe.regs.pc, 0x1000_0000);
        assert_eq!(iframe.regs.sp, 0x2000_0000);
        assert_eq!(iframe.regs.a0, 10);
        assert_eq!(iframe.regs.a1, 20);
        assert_eq!(iframe.regs.tp, 0x3000_0000);
        assert_eq!(iframe.regs.gp, 0x4000_0000);
        assert_true!((iframe.status & RISCV64_CSR_SSTATUS_SPIE) != 0);
        assert_true!((iframe.status & RISCV64_CSR_SSTATUS_UXL_64BIT) != 0);
    }
}
