// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V 64 cache operations and instruction synchronization.

use super::feature;

/// Perform a cache block operation over an address range using Zicbom instructions.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to `feature::cbom_size()` covering
///   `[start, start + len)` must not wrap around `usize` and must remain a valid mapped kernel
///   address range for the duration of the call.
/// - When `feature::has_zicbom()` is true, `op` must be safe to invoke for every
///   `feature::cbom_size()`-aligned address in that outward range.
#[inline(always)]
unsafe fn cache_op(mut start: usize, len: usize, op: unsafe fn(usize)) {
    if len == 0 {
        return;
    }
    // If the Zicbom feature is enabled, use the cbo* instructions.
    // If there is no Zicbom feature, the CPU is assumed to be coherent with
    // external DMA and not need any sort of cache flushing.
    if feature::has_zicbom() {
        let stride = feature::cbom_size() as usize;
        if stride == 0 {
            return;
        }
        debug_assert!(stride.is_power_of_two());
        debug_assert!(start.checked_add(len).is_some());
        let end = start.saturating_add(len);

        // Align the start address down to the stride (stride must be a power of 2).
        start &= !(stride - 1);

        while start < end {
            // SAFETY: `feature::has_zicbom()` was checked above, and the caller guarantees `op` is
            // safe for every `stride`-aligned address in the outward aligned range covering
            // `[start, start + len)`.
            unsafe { op(start) };
            let Some(next) = start.checked_add(stride) else {
                break;
            };
            start = next;
        }
    }
}

/// Execute a `cbo.clean` instruction on the cache block containing `addr`.
///
/// # Safety
///
/// - The Zicbom extension must be supported by the CPU (`feature::has_zicbom()`).
/// - `addr` must lie within a valid mapped kernel address range for the duration of the call.
#[inline(always)]
unsafe fn cbo_clean(addr: usize) {
    // SAFETY: Caller guarantees Zicbom support and that `addr` is in a valid mapped kernel address
    // range, so `cbo.clean` writes back the containing cache block without faulting or mutating
    // Rust memory state.
    unsafe {
        core::arch::asm!("cbo.clean 0({0})", in(reg) addr, options(nostack, preserves_flags));
    }
}

/// Execute a `cbo.flush` instruction on the cache block containing `addr`.
///
/// # Safety
///
/// - The Zicbom extension must be supported by the CPU (`feature::has_zicbom()`).
/// - `addr` must lie within a valid mapped kernel address range for the duration of the call.
#[inline(always)]
unsafe fn cbo_flush(addr: usize) {
    // SAFETY: Caller guarantees Zicbom support and that `addr` is in a valid mapped kernel address
    // range, so `cbo.flush` cleans and invalidates the containing cache block without faulting or
    // discarding dirty writes.
    unsafe {
        core::arch::asm!("cbo.flush 0({0})", in(reg) addr, options(nostack, preserves_flags));
    }
}

/// Execute a `cbo.inval` instruction on the cache block containing `addr`.
///
/// # Safety
///
/// - The Zicbom extension must be supported by the CPU (`feature::has_zicbom()`).
/// - `addr` must lie within a valid mapped kernel address range for the duration of the call.
/// - No concurrent or uncleaned CPU writes (including live stack or heap memory) may share the
///   cache block containing `addr`, because `cbo.inval` discards dirty cache lines without writing
///   them back.
#[inline(always)]
unsafe fn cbo_inval(addr: usize) {
    // SAFETY: Caller guarantees Zicbom support, that `addr` is in a valid mapped kernel address
    // range, and that no concurrent or uncleaned CPU writes (including stack memory) share its
    // cache block, so `cbo.inval` neither faults nor corrupts live memory.
    unsafe {
        core::arch::asm!("cbo.inval 0({0})", in(reg) addr, options(nostack, preserves_flags));
    }
}

/// Execute a `fence.i` instruction to synchronize instruction and data streams.
#[inline(always)]
fn fence_i() {
    // SAFETY: RISC-V instruction-fetch fence instruction.
    unsafe {
        core::arch::asm!("fence.i", options(nostack, preserves_flags));
    }
}

/// Using Zicbom instructions, clean the data cache over a range of memory.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural data cache line size
///   (`feature::cbom_size()`) covering `[start, start + len)` must not wrap around `usize` and
///   must remain a valid mapped kernel address range for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_clean_cache_range(start: usize, len: usize) {
    debug_assert!(super::vm::is_kernel_address(start));
    // SAFETY: Caller guarantees feature init completed and the outward `cbom_size()`-aligned range
    // covering `[start, start + len)` does not wrap and remains a valid mapped kernel address
    // range, discharging `cache_op` and `cbo_clean`.
    unsafe { cache_op(start, len, cbo_clean) };
}

/// Using Zicbom instructions, clean and invalidate the data cache over a range of memory.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural data cache line size
///   (`feature::cbom_size()`) covering `[start, start + len)` must not wrap around `usize` and
///   must remain a valid mapped kernel address range for the duration of the call.
pub unsafe fn arch_clean_invalidate_cache_range(start: usize, len: usize) {
    debug_assert!(super::vm::is_kernel_address(start));
    // SAFETY: Caller guarantees feature init completed and the outward `cbom_size()`-aligned range
    // covering `[start, start + len)` does not wrap and remains a valid mapped kernel address
    // range, discharging `cache_op` and `cbo_flush`.
    unsafe { cache_op(start, len, cbo_flush) };
}

/// Using Zicbom instructions, invalidate the data cache over a range of memory without writing
/// dirty lines back.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural data cache line size
///   (`feature::cbom_size()`) covering `[start, start + len)` must not wrap around `usize` and
///   must remain a valid mapped kernel address range for the duration of the call.
/// - Invalidating cache lines may discard dirty data across that outward range; no concurrent or
///   uncleaned CPU writes (including live stack or heap memory) may share any cache block in that
///   range.
pub unsafe fn arch_invalidate_cache_range(start: usize, len: usize) {
    debug_assert!(super::vm::is_kernel_address(start));
    // SAFETY: Caller guarantees feature init completed and the outward `cbom_size()`-aligned range
    // covering `[start, start + len)` does not wrap, remains a valid mapped kernel address range,
    // and shares no cache block with concurrent or uncleaned CPU writes, discharging `cache_op`
    // and `cbo_inval`.
    unsafe { cache_op(start, len, cbo_inval) };
}

/// Synchronize the instruction and data cache across all CPUs.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0` and `start` is a kernel address, the outward range aligned to the architectural
///   data cache line size (`feature::cbom_size()`) covering `[start, start + len)` must not wrap
///   around `usize` and must remain a valid mapped kernel address range for the duration of the
///   call.
pub unsafe fn arch_sync_cache_range(start: usize, len: usize) {
    if super::vm::is_kernel_address(start) {
        // SAFETY: `start` is a kernel address, and the caller guarantees feature init completed
        // and the outward `cbom_size()`-aligned range covering `[start, start + len)` does not
        // wrap and remains mapped in kernel memory.
        unsafe { arch_clean_cache_range(start, len) };
    }

    // Shootdown on all cores via cross-CPU IPI.
    super::mmu::icache_finish_all();
}
