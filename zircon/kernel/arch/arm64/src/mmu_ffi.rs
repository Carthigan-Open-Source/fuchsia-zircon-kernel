// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Zero-logic C FFI shims forwarding `<arch/aspace.h>` to `super::mmu`.

use super::mmu::ArmVmICacheConsistencyManager;

/// Cleans/invalidates caches across kernel virtual range `[start, start + len)`.
///
/// # Safety
///
/// `[start, start + len)` must be a valid mapped kernel virtual address range.
// SAFETY: `rust_arm64_icache_sync_addr` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_arm64_icache_sync_addr(
    state: &mut ArmVmICacheConsistencyManager,
    start: usize,
    len: usize,
) {
    // SAFETY: Caller guarantees `[start, start + len)` is a valid mapped kernel virtual range.
    unsafe { state.sync_addr(start, len) };
}

/// Finishes any batched instruction cache invalidation and barrier synchronization on `state`.
// SAFETY: `rust_arm64_icache_finish` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_arm64_icache_finish(state: &mut ArmVmICacheConsistencyManager) {
    state.finish();
}
