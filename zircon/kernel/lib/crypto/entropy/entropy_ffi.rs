// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! `extern "C"` trampolines backing the C++ `crypto::entropy` headers while C++ callers remain.

use crate::crypto::entropy::collector::Collector;
use crate::crypto::entropy::hw_rng_collector::HwRngCollector;
use crate::crypto::entropy::jitterentropy_collector::JitterentropyCollector;
use crate::crypto::entropy::quality_test;
use zx_status::Status;
use zx_types::{ZX_OK, zx_status_t};

/// Thin-pointer handle representing a `crypto::entropy::Collector` across C++ FFI.
#[repr(C)]
pub struct FfiCollector {
    get: fn() -> &'static dyn Collector,
}

// C++ only ever holds a `crypto::entropy::Collector*` to one of the statics below, so the handle
// itself must stay a single thin pointer.
zr::static_assert_size_and_align!(
    FfiCollector,
    core::mem::size_of::<*const ()>(),
    core::mem::align_of::<*const ()>(),
);

static HW_RNG_COLLECTOR: FfiCollector = FfiCollector {
    get: || HwRngCollector::get_instance().expect("HwRngCollector already initialized"),
};

static JITTERENTROPY_COLLECTOR: FfiCollector = FfiCollector {
    get: || {
        JitterentropyCollector::get_instance().expect("JitterentropyCollector already initialized")
    },
};

/// See `Collector::get_name`.
///
/// # Safety
///
/// `name` must be valid for writes of `len` bytes (or `len` must be 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_crypto_entropy_collector_get_name(
    collector: &FfiCollector,
    name: *mut u8,
    len: usize,
) {
    // SAFETY: The caller guarantees `name` is valid for writes of `len` bytes.
    (collector.get)().get_name(unsafe { zr::slice_from_raw_parts_mut(name, len) });
}

/// See `Collector::draw_entropy`.
///
/// # Safety
///
/// `buf` must be valid for writes of `len` bytes (or `len` must be 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_crypto_entropy_collector_draw_entropy(
    collector: &FfiCollector,
    buf: *mut u8,
    len: usize,
) -> usize {
    // SAFETY: The caller guarantees `buf` is valid for writes of `len` bytes.
    (collector.get)().draw_entropy(unsafe { zr::slice_from_raw_parts_mut(buf, len) })
}

/// See `Collector::bytes_needed`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_crypto_entropy_collector_bytes_needed(
    collector: &FfiCollector,
    bits: usize,
) -> usize {
    (collector.get)().bytes_needed(bits)
}

/// See `HwRngCollector::get_instance`.
///
/// # Safety
///
/// If non-null, `ptr` must be valid for a single pointer write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_crypto_entropy_hw_rng_collector_get_instance(
    ptr: *mut *const FfiCollector,
) -> zx_status_t {
    if ptr.is_null() {
        return Status::INVALID_ARGS.into_raw();
    }
    match HwRngCollector::get_instance() {
        Ok(_) => {
            // SAFETY: `ptr` was checked to be non-null above and is valid for writes.
            unsafe { ptr.write(&raw const HW_RNG_COLLECTOR) };
            ZX_OK
        }
        Err(status) => {
            // SAFETY: `ptr` was checked to be non-null above and is valid for writes.
            unsafe { ptr.write(core::ptr::null()) };
            status.into_raw()
        }
    }
}

/// See `JitterentropyCollector::get_instance`.
///
/// # Safety
///
/// If non-null, `ptr` must be valid for a single pointer write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_crypto_entropy_jitterentropy_collector_get_instance(
    ptr: *mut *const FfiCollector,
) -> zx_status_t {
    if ptr.is_null() {
        return Status::INVALID_ARGS.into_raw();
    }
    match JitterentropyCollector::get_instance() {
        Ok(_) => {
            // SAFETY: `ptr` was checked to be non-null above and is valid for writes.
            unsafe { ptr.write(&raw const JITTERENTROPY_COLLECTOR) };
            ZX_OK
        }
        Err(status) => {
            // SAFETY: `ptr` was checked to be non-null above and is valid for writes.
            unsafe { ptr.write(core::ptr::null()) };
            status.into_raw()
        }
    }
}

/// See `quality_test::early_boot_test`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_crypto_entropy_early_boot_test() {
    quality_test::early_boot_test();
}
