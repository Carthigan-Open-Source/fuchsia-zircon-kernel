// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! C FFI static library root for `libarch`.

#![cfg_attr(feature = "no_std_panic", no_std)]

pub use libarch::*;

/// C FFI entry point backing `arch::RiscvFeatures::SetMany` in `<lib/arch/riscv64/feature.h>`.
///
/// # Safety
///
/// If `isa_len > 0`, `isa_ptr` must be valid for reads of `isa_len` initialized bytes within a
/// single allocated object of length `<= isize::MAX as usize`, and must not alias `bits`,
/// `cbom_size_inout`, or `cboz_size_inout`.
// TODO(https://fxbug.dev/576429543): Remove once C++ RiscvFeatures callers are ported to Rust.
// SAFETY: `rust_arch_riscv_features_set_many` is the unique FFI symbol declared in
// `<lib/arch/riscv64/feature.h>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_arch_riscv_features_set_many(
    bits: &mut u64,
    cbom_size_inout: &mut u16,
    cboz_size_inout: &mut u16,
    isa_ptr: *const u8,
    isa_len: usize,
) {
    let isa_bytes = if isa_len == 0 {
        &[]
    } else {
        debug_assert!(!isa_ptr.is_null());
        // SAFETY: Caller guarantees `isa_ptr` points to `isa_len` initialized bytes within a
        // single allocated object of length `<= isize::MAX as usize` and does not alias `bits`,
        // `cbom_size_inout`, or `cboz_size_inout` when `isa_len > 0`.
        unsafe { core::slice::from_raw_parts(isa_ptr, isa_len) }
    };
    let isa_string = core::str::from_utf8(isa_bytes).expect("ISA string must be valid UTF-8");
    let mut features =
        libarch::riscv64::RiscvFeatures::from_raw(*bits, *cbom_size_inout, *cboz_size_inout);
    features.set_many(isa_string);
    (*bits, *cbom_size_inout, *cboz_size_inout) = features.into_raw();
}

/// C FFI entry point for `arch::GlobalCacheConsistencyContext::~GlobalCacheConsistencyContext`.
// TODO(https://fxbug.dev/576429543): Remove once C++ GlobalCacheConsistencyContext callers are
// ported to Rust.
#[cfg(target_arch = "aarch64")]
// SAFETY: `rust_arch_arm64_global_cache_consistency_context_destroy` is the unique FFI symbol
// declared in `<lib/arch/cache.h>`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_arch_arm64_global_cache_consistency_context_destroy(
    possible_aliasing: bool,
) {
    drop(libarch::arm64::GlobalCacheConsistencyContext::with_possible_aliasing(possible_aliasing));
}

/// C FFI entry point for `arch::GlobalCacheConsistencyContext::SyncRange`.
///
/// # Safety
///
/// When `size > 0`:
/// - `vaddr + (size - 1)` must not overflow `usize`, and the inclusive virtual address range
///   `[vaddr, vaddr + (size - 1)]` must remain mapped and readable for the duration of this call
///   (`Drop` does not re-access recorded ranges).
/// - If the range overlaps a Rust-managed allocation, its provenance must have been exposed
///   (e.g., via `pointer::expose_provenance`) before calling this function.
// TODO(https://fxbug.dev/576429543): Remove once C++ GlobalCacheConsistencyContext callers are
// ported to Rust.
#[cfg(target_arch = "aarch64")]
// SAFETY: `rust_arch_arm64_global_cache_consistency_context_sync_range` is the unique FFI symbol
// declared in `<lib/arch/cache.h>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_arch_arm64_global_cache_consistency_context_sync_range(
    possible_aliasing: bool,
    vaddr: usize,
    size: usize,
) {
    let mut ctx = core::mem::ManuallyDrop::new(
        libarch::arm64::GlobalCacheConsistencyContext::with_possible_aliasing(possible_aliasing),
    );
    // SAFETY: Caller guarantees that when `size > 0`, `vaddr + (size - 1)` does not overflow
    // `usize`, `[vaddr, vaddr + (size - 1)]` remains mapped and readable for the duration of this
    // call, and any overlapping Rust-managed allocation has exposed provenance.
    unsafe { ctx.sync_range(vaddr, size) };
}

#[cfg(all(feature = "no_std_panic", not(test)))]
mod panic_support {
    use core::ffi::c_char;
    use core::fmt::{self, Write};
    use core::panic::PanicInfo;

    unsafe extern "C" {
        fn __zx_panic(format: *const c_char, ...) -> !;
    }

    struct PanicBuffer {
        buf: [u8; 256],
        len: usize,
    }

    impl PanicBuffer {
        const fn new() -> Self {
            Self { buf: [0u8; 256], len: 0 }
        }

        const fn as_c_str_ptr(&self) -> *const c_char {
            self.buf.as_ptr().cast::<c_char>()
        }
    }

    impl Write for PanicBuffer {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            // Reserve 1 byte at the end of `buf` for the NUL terminator.
            let avail = (self.buf.len() - 1).saturating_sub(self.len);
            let copy_len = s.len().min(avail);
            self.buf[self.len..self.len + copy_len].copy_from_slice(&s.as_bytes()[..copy_len]);
            self.len += copy_len;
            Ok(())
        }
    }

    #[panic_handler]
    fn panic(info: &PanicInfo<'_>) -> ! {
        let mut msg = PanicBuffer::new();
        let _ = write!(msg, "{info}");
        // SAFETY: `c"%s"` and `msg.as_c_str_ptr()` are valid NUL-terminated C strings.
        unsafe { __zx_panic(c"%s".as_ptr(), msg.as_c_str_ptr()) }
    }

    // SAFETY: `__rust_foreign_exception` is the symbol expected by `libcore` when an unwinding
    // foreign exception crosses a `no_std` boundary.
    #[unsafe(no_mangle)]
    extern "C" fn __rust_foreign_exception() -> ! {
        // SAFETY: `c"%s"` and `c"Rust foreign exception in libarch"` are valid NUL-terminated C
        // strings.
        unsafe { __zx_panic(c"%s".as_ptr(), c"Rust foreign exception in libarch".as_ptr()) }
    }
}
