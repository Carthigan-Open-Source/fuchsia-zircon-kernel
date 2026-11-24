// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Generates unique 64-bit IDs for kernel objects.

use core::sync::atomic::{AtomicU64, Ordering};

use zx_types::{ZX_KOID_FIRST, zx_koid_t};

/// Monotonically increasing counter for allocating unique 64-bit kernel object IDs (KOIDs).
static KOID_GENERATOR: AtomicU64 = AtomicU64::new(ZX_KOID_FIRST);

/// Allocates and returns a unique 64-bit kernel object ID (KOID).
#[inline]
pub fn generate() -> zx_koid_t {
    // Relaxed ordering is sufficient: atomic RMW on `KOID_GENERATOR` guarantees uniqueness, and
    // KOID allocation does not synchronize any other memory accesses.
    KOID_GENERATOR.fetch_add(1, Ordering::Relaxed)
}

/// Allocates a range of sequential KOIDs and returns the first KOID in the range.
#[inline]
pub fn generate_range(count: usize) -> zx_koid_t {
    const { assert!(usize::BITS <= zx_koid_t::BITS) };
    // Relaxed ordering is sufficient: atomic RMW on `KOID_GENERATOR` guarantees disjoint ranges,
    // and KOID allocation does not synchronize any other memory accesses.
    KOID_GENERATOR.fetch_add(count as zx_koid_t, Ordering::Relaxed)
}

/// FFI entry point for C++ `KernelObjectId::Generate()`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_koid_generate() -> zx_koid_t {
    generate()
}

/// FFI entry point for C++ `KernelObjectId::GenerateRange()`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_koid_generate_range(count: usize) -> zx_koid_t {
    generate_range(count)
}
