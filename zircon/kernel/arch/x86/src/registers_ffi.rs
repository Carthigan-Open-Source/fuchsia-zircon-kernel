// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::c_void;
use core::mem::MaybeUninit;

use super::Iframe;
use super::registers::{self, X86DebugState};
use crate::kernel::thread::Thread;

/// Thin `core::fmt::Write` adapter over a shared `&libc::stdio::FILE`.
///
/// `libc::stdio::FILE::write(&self, &[u8])` only requires a shared reference, which avoids
/// materializing `&mut libc::stdio::FILE` over shared global streams such as `stdout` (`&gStdout`)
/// that may be read concurrently by other CPUs during fault/crash dumps.
struct SharedFile<'a>(&'a libc::stdio::FILE);

impl core::fmt::Write for SharedFile<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if s.is_empty() {
            return Ok(());
        }
        if self.0.write(s.as_bytes()) < 0 { Err(core::fmt::Error) } else { Ok(()) }
    }
}

/// Identifies which extended registers are supported and initializes the FPU if present
/// (`x86_extended_register_init`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `CR0.TS == 0`, interrupts are disabled on the current CPU,
/// and the first invocation occurs on CPU 0 before secondary CPUs are started.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_init() {
    // SAFETY: Caller guarantees CPL 0, `CR0.TS == 0`, interrupts disabled, and first call on CPU 0
    // before SMP.
    unsafe { registers::extended_register_init() };
}

/// Enables the requested extended register `feature` on this CPU, returning `true` on success
/// (`x86_extended_register_enable_feature`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, CPL
/// is 0, `CR0.TS == 0` (and `CR0.EM == 0` before enabling `SSE`), `CR4.OSXSAVE == 1` when XSAVE is
/// supported, interrupts are disabled on the current CPU, and `X87`/`SSE` are enabled before higher
/// state components.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_enable_feature(feature: u32) -> bool {
    let Some(feature) = registers::extended_register_feature_from_raw(feature) else {
        return false;
    };
    // SAFETY: Caller guarantees `extended_register_init()` has completed, CPL 0, `CR0.TS == 0`
    // (and `CR0.EM == 0` before enabling `SSE`), `CR4.OSXSAVE == 1` when XSAVE is supported, and
    // interrupts are disabled.
    unsafe { registers::extended_register_enable_feature(feature) }
}

/// Returns whether or not `xsave` is supported by the CPU (`x86_xsave_supported`).
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub extern "C" fn x86_xsave_supported() -> bool {
    registers::xsave_supported()
}

/// Initialize a state vector to a specific set of state bits. The passed in buffer must be
/// `X86_MAX_EXTENDED_REGISTER_SIZE` big and it must be 64-byte aligned. This function will
/// initialize it for use in save and restore.
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, and
/// that `register_state` points to a 64-byte aligned writable buffer of at least
/// [`registers::X86_MAX_EXTENDED_REGISTER_SIZE`] (`1024`) bytes. If `xstate_bv` sets any component
/// bits `>= 2`, the caller must ensure the corresponding extended area bytes in `register_state`
/// are already initialized/zeroed.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_init_state_from_bv(
    register_state: *mut c_void,
    xstate_bv: u64,
) {
    // SAFETY: Caller guarantees `extended_register_init()` has completed and `register_state` is a
    // valid 64-byte aligned buffer.
    unsafe {
        registers::extended_register_init_state_from_bv(register_state.cast::<u8>(), xstate_bv)
    };
}

/// Saves current extended register state to `register_state` (`x86_extended_register_save_state`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, CPL
/// is 0, `CR0.EM == 0`, `CR0.TS == 0`, `CR4.OSXSAVE == 1` when XSAVE is enabled, and
/// `register_state` is either null or points to a 64-byte aligned writable buffer of at least
/// [`registers::X86_MAX_EXTENDED_REGISTER_SIZE`] (`1024`) bytes.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_save_state(register_state: *mut c_void) {
    // SAFETY: Caller guarantees `extended_register_init()` has completed, CPL 0, `CR0.EM == 0`,
    // `CR0.TS == 0`, `CR4.OSXSAVE == 1`, and `register_state` is null or a valid 64-byte aligned
    // buffer.
    unsafe { registers::extended_register_save_state(register_state.cast::<u8>()) };
}

/// Restores extended register state from `register_state` (`x86_extended_register_restore_state`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, CPL
/// is 0, `CR0.EM == 0`, `CR0.TS == 0`, `CR4.OSXSAVE == 1` when XSAVE is enabled, and
/// `register_state` is either null or points to a 64-byte aligned readable buffer containing a
/// valid extended register state image.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_restore_state(register_state: *const c_void) {
    // SAFETY: Caller guarantees `extended_register_init()` has completed, CPL 0, `CR0.EM == 0`,
    // `CR0.TS == 0`, `CR4.OSXSAVE == 1`, and `register_state` is null or a valid 64-byte aligned
    // buffer.
    unsafe { registers::extended_register_restore_state(register_state.cast::<u8>()) };
}

/// Reads extended control register `reg` (`x86_xgetbv`).
///
/// # Safety
///
/// The caller must ensure that `CR4.OSXSAVE` is enabled and `reg` is a valid XCR index.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_xgetbv(reg: u32) -> u64 {
    // SAFETY: Caller guarantees `CR4.OSXSAVE` is enabled and `reg` is valid.
    unsafe { registers::xgetbv(reg) }
}

/// Writes `val` to extended control register `reg` (`x86_xsetbv`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `CR4.OSXSAVE` is enabled, and `val` is valid for `reg`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_xsetbv(reg: u32, val: u64) {
    // SAFETY: Caller guarantees CPL 0, `CR4.OSXSAVE` is enabled, and `val` is valid.
    unsafe { registers::xsetbv(reg, val) };
}

/// Reads the raw value of `%dr6` into `*dr6` (`x86_read_raw_debug_status`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `DR7.GD == 0`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_read_raw_debug_status(dr6: &mut u64) {
    // SAFETY: Caller guarantees CPL 0 and `DR7.GD == 0`.
    *dr6 = unsafe { registers::read_raw_debug_status() };
}

/// Reads `%dr6` with `X86_DR6_MASK` applied into `*dr6` (`x86_read_debug_status`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `DR7.GD == 0`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_read_debug_status(dr6: &mut u64) {
    // SAFETY: Caller guarantees CPL 0 and `DR7.GD == 0`.
    *dr6 = unsafe { registers::read_debug_status() };
}

/// Writes `dr6` to `%dr6` (`x86_write_debug_status`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `DR7.GD == 0`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_write_debug_status(dr6: u64) {
    // SAFETY: Caller guarantees CPL 0 and `DR7.GD == 0`.
    unsafe { registers::write_debug_status(dr6) };
}

/// Reads hardware debug registers into `*debug_state` (`x86_read_hw_debug_regs`).
///
/// Note: `debug_state` is taken as `&mut MaybeUninit<X86DebugState>` (`#[repr(transparent)]`)
/// because C++ callers (`debugger.cc`) pass an uninitialized `x86_debug_state_t` out-parameter.
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `DR7.GD == 0`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_read_hw_debug_regs(debug_state: &mut MaybeUninit<X86DebugState>) {
    // SAFETY: Caller guarantees CPL 0 and `DR7.GD == 0`.
    debug_state.write(unsafe { registers::read_hw_debug_regs() });
}

/// Formats `iframe` to `file` (`PrintFrame(frame, file)`).
///
/// # Execution Context / Panics
///
/// Invokes `writeln!` synchronously while formatting each line of `iframe` to `file` (often with
/// interrupts disabled or locks/transactions held during fault or crash dumps). `file`'s
/// callback must not panic, unwind, or block.
///
/// Note: `iframe` is accepted as `*const Iframe` and forwarded directly to
/// [`registers::print_frame`] (`#[sanitize(address = "off")]`) without materializing `&Iframe` so
/// KASAN does not instrument a reference to a potentially poisoned exception stack frame.
///
/// # Safety
///
/// The caller must ensure that:
/// - CPL is 0 and `iframe` points to a valid [`Iframe`].
/// - `file`'s callback (`FILE::write`) is valid to invoke for the duration of the call.
// SAFETY: Unique symbol name and C ABI signature matches registers_ffi.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_x86_print_frame(file: &libc::stdio::FILE, iframe: *const Iframe) {
    let mut writer = SharedFile(file);
    // SAFETY: Caller guarantees CPL 0 and `iframe` points to a readable `Iframe` structure.
    unsafe { registers::print_frame(iframe, &mut writer) };
}

/// Initializes an extended register buffer for save and restore
/// (`x86_extended_register_init_state`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, and
/// that `buffer` points to a 64-byte aligned writable buffer of at least
/// [`registers::X86_MAX_EXTENDED_REGISTER_SIZE`] (`1024`) bytes.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_extended_register_init_state(buffer: *mut c_void) {
    // SAFETY: Caller guarantees `extended_register_init()` has completed and `buffer` is valid and
    // 64-byte aligned.
    unsafe { registers::extended_register_init_state(buffer.cast::<u8>()) };
}

/// Performs an extended register context switch from `old_thread` to `new_thread`
/// (`x86_extended_register_context_switch`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, CPL
/// is 0, `CR0.EM == 0`, `CR0.TS == 0`, `CR4.OSXSAVE == 1` when XSAVE is enabled, and `old_thread`
/// (if non-null) and `new_thread` point to valid `Thread`s with 64-byte aligned, initialized
/// `extended_register_buffer`s.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emits LLVM inlinehint for cross-language ThinLTO")]
#[inline]
pub unsafe extern "C" fn x86_extended_register_context_switch(
    old_thread: *mut Thread,
    new_thread: *const Thread,
) {
    // SAFETY: Caller guarantees `extended_register_init()` has completed, CPL 0, `CR0.EM == 0`,
    // `CR0.TS == 0`, `CR4.OSXSAVE == 1`, and `old_thread` and `new_thread` meet requirements.
    unsafe { registers::extended_register_context_switch(old_thread, new_thread) };
}

/// Returns the address within `register_state` of the requested state `component`
/// (`x86_get_extended_register_state_component`).
///
/// # Safety
///
/// The caller must ensure that [`registers::extended_register_init`] has completed on CPU 0, and
/// `register_state` points to a 64-byte aligned extended register buffer of
/// [`registers::X86_MAX_EXTENDED_REGISTER_SIZE`] (`1024`) bytes with an initialized XSAVE header.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_get_extended_register_state_component(
    register_state: *mut c_void,
    component: u32,
    mark_present: bool,
    size: &mut u32,
) -> *mut c_void {
    let state_array = register_state.cast::<u8>();
    // SAFETY: Caller guarantees `extended_register_init()` has completed and `register_state`
    // meets safety preconditions.
    let result = unsafe {
        registers::get_extended_register_state_component(state_array, component, mark_present)
    };
    match result {
        Some(slice) => {
            *size = slice.len() as u32;
            slice.cast::<c_void>()
        }
        None => {
            *size = 0;
            core::ptr::null_mut()
        }
    }
}

/// Disables hardware debug functionalities for the current thread
/// (`x86_disable_debug_state`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0 and `DR7.GD == 0`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emits LLVM inlinehint for cross-language ThinLTO")]
#[inline]
pub unsafe extern "C" fn x86_disable_debug_state() {
    // SAFETY: Caller guarantees CPL 0 and `DR7.GD == 0`.
    unsafe { registers::disable_debug_state() };
}

/// Validates the given debug state, masking reserved values on DR6 and DR7
/// (`x86_validate_debug_state`).
///
/// # Safety
///
/// `debug_state` must point to a valid, mutable `x86_debug_state_t`.
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_validate_debug_state(debug_state: &mut X86DebugState) -> bool {
    registers::validate_debug_state(debug_state)
}

/// Writes `debug_state` into the CPU debug registers (`x86_write_hw_debug_regs`).
///
/// # Safety
///
/// The caller must ensure that CPL is 0, `DR7.GD == 0`, and `debug_state` was previously validated
/// by [`registers::validate_debug_state`] (or saved directly from hardware via
/// [`registers::read_hw_debug_regs`]).
// SAFETY: Unique symbol name and C ABI signature matches registers.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_write_hw_debug_regs(debug_state: &X86DebugState) {
    // SAFETY: Caller guarantees CPL 0, `DR7.GD == 0`, and `debug_state` is pre-validated.
    unsafe { registers::write_hw_debug_regs(debug_state) };
}
