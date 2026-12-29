// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! `extern "C"` FFI shims and field accessors for [`BootOptions`].

// TODO(https://fxbug.dev/576429247): Remove once C++ callers are gone.

// SAFETY: Each `#[unsafe(no_mangle)]` function in this module has a unique `rust_boot_options_*`
// symbol name and matches its `extern "C"` declaration in `<lib/boot-options/boot-options.h>`,
// with C++-compatible field types.

use core::ffi::c_void;
use core::{mem, ptr};

use debug::KernelConsoleWriter;

#[cfg(storage = "extern-mut")]
use crate::RamReservation;
#[cfg(target_arch = "aarch64")]
use crate::{Arm64AlternateVbar, Arm64Atomics, Arm64PhysPsciReset};
use crate::{BootOptions, RedactedHex, SmallString};

/// Returns a pointer to the global `BootOptions` instance.
#[cfg(any(storage = "extern", storage = "extern-mut"))]
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_boot_options_get() -> *const BootOptions {
    core::ptr::from_ref(BootOptions::get())
}

/// Returns a pointer to the same instance for direct mutation.
#[cfg(storage = "extern-mut")]
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_boot_options_get_mut() -> *mut BootOptions {
    crate::boot_options_extern_storage_mut()
}

/// A shim around BootOptions::set() which is callable from C++.
///
/// # Safety
///
/// If `len > 0`, `cmdline` must point to `len` readable and writable bytes.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_boot_options_set(
    opts: &mut BootOptions,
    cmdline: *mut core::ffi::c_char,
    len: usize,
) {
    // SAFETY: Per the safety contract above, when `len > 0`, `cmdline` is
    // non-null and valid for reads and writes of `len` bytes.
    let bytes = unsafe { zr::slice_from_raw_parts_mut(cmdline.cast::<u8>(), len) };
    let cmdline = core::str::from_utf8_mut(bytes).expect("kernel command line is not valid UTF-8");
    opts.set(cmdline, &mut KernelConsoleWriter);
}

/// Returns the size in bytes of `BootOptions`.
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_size() -> usize {
    size_of::<BootOptions>()
}

/// Returns the alignment in bytes of `BootOptions`.
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_align() -> usize {
    align_of::<BootOptions>()
}

/// Copies `src` into uninitialized storage `dst` and returns `dst` as a
/// `BootOptions` pointer.
///
/// # Safety
///
/// `dst` must point to writable memory of at least `rust_boot_options_size()`
/// bytes aligned to `rust_boot_options_align()` that does not overlap `src`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_boot_options_copy(
    dst: *mut c_void,
    src: &BootOptions,
) -> *mut BootOptions {
    const { assert!(!mem::needs_drop::<BootOptions>()) };
    let dst = dst.cast::<BootOptions>();
    // SAFETY: Per the safety contract above, `dst` is valid, properly aligned,
    // and non-overlapping with `src`, and `BootOptions` has no drop glue.
    unsafe { ptr::copy_nonoverlapping(src, dst, 1) };
    dst
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_bypass_debuglog(opts: &BootOptions) -> bool {
    opts.bypass_debuglog
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_cprng_seed_require_cmdline(opts: &BootOptions) -> bool {
    opts.cprng_seed_require_cmdline
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_debug_boot_spin(opts: &BootOptions) -> bool {
    opts.debug_boot_spin
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_enable_virtual_heap(opts: &BootOptions) -> bool {
    opts.enable_virtual_heap
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_entropy_mixin(opts: &BootOptions) -> &RedactedHex {
    &opts.entropy_mixin
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_heap_max_size_mb(opts: &BootOptions) -> u64 {
    opts.heap_max_size_mb
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_memory_limit_mb(opts: &BootOptions) -> u64 {
    opts.memory_limit_mb
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_phys_backtrace_max(opts: &BootOptions) -> u32 {
    opts.phys_backtrace_max
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_phys_print_stack_max(opts: &BootOptions) -> u32 {
    opts.phys_print_stack_max
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_phys_verbose(opts: &BootOptions) -> bool {
    opts.phys_verbose
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_select(opts: &BootOptions) -> &SmallString {
    &opts.select
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_serial(opts: &BootOptions) -> &uart::all::Config {
    &opts.serial
}

#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_userboot(opts: &BootOptions) -> &SmallString {
    &opts.userboot
}

#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_arm64_alternate_vbar(opts: &BootOptions) -> Arm64AlternateVbar {
    opts.arm64_alternate_vbar
}

#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_arm64_atomics(opts: &BootOptions) -> Arm64Atomics {
    opts.arm64_atomics
}

#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_arm64_phys_mmu(opts: &BootOptions) -> bool {
    opts.arm64_phys_mmu
}

#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_arm64_phys_psci_reset(opts: &BootOptions) -> Arm64PhysPsciReset {
    opts.arm64_phys_psci_reset
}

#[cfg(target_arch = "riscv64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_riscv64_phys_mmu(opts: &BootOptions) -> bool {
    opts.riscv64_phys_mmu
}

#[cfg(target_arch = "x86_64")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_x86_disable_spec_mitigations(opts: &BootOptions) -> bool {
    opts.x86_disable_spec_mitigations
}

#[cfg(storage = "extern-mut")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_entropy_mixin_mut(opts: &mut BootOptions) -> &mut RedactedHex {
    &mut opts.entropy_mixin
}

#[cfg(storage = "extern-mut")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_serial_mut(opts: &mut BootOptions) -> &mut uart::all::Config {
    &mut opts.serial
}

#[cfg(storage = "extern-mut")]
#[unsafe(no_mangle)]
extern "C" fn rust_boot_options_test_ram_reserve_mut(
    opts: &mut BootOptions,
) -> &mut stdbind::Optional<RamReservation> {
    &mut opts.test_ram_reserve
}
