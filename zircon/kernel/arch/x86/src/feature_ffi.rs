// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::MaybeUninit;

use crate::arch_rs::feature::{CpuidLeaf, get_cpuid_subleaf_raw};

/// Queries CPUID leaf `num` and `subleaf`, writing the result into `*leaf` if supported
/// (`x86_get_cpuid_subleaf`).
///
/// Note: Kept as a `rust_x86_get_cpuid_subleaf` FFI entry point in `feature_ffi.rs` /
/// `feature_ffi.h` (called by `x86_get_cpuid_subleaf` in `feature.cc`, which has C++ linkage in
/// `feature.h`), taking `num: u32` across `extern "C"` because C/C++ `enum x86_cpuid_leaf_num`
/// can hold values outside Rust's `#[repr(u32)] enum X86CpuidLeafNum`.
///
/// # Safety
///
/// The caller must pass a valid, writable `leaf` pointer and ensure
/// `x86_feature_early_init_percpu` has initialized `max_cpuid` and `max_ext_cpuid`.
// SAFETY: Unique symbol name and C ABI signature matches feature_ffi.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_x86_get_cpuid_subleaf(
    num: u32,
    subleaf: u32,
    leaf: &mut MaybeUninit<CpuidLeaf>,
) -> bool {
    if let Some(res) = get_cpuid_subleaf_raw(num, subleaf) {
        leaf.write(res);
        true
    } else {
        false
    }
}
