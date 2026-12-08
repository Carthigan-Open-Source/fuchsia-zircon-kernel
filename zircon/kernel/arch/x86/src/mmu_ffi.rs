// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Zero-logic C FFI shims forwarding `<arch/aspace.h>` to `super::mmu`.

use super::mmu::X86VmICacheConsistencyManager;

/// Marks that instruction serialization is required when `rust_x86_icache_finish` runs.
// SAFETY: `rust_x86_icache_sync_addr` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_icache_sync_addr(
    state: &mut X86VmICacheConsistencyManager,
    start: usize,
    len: usize,
) {
    state.sync_addr(start, len);
}

/// Executes instruction serialization on `state` if any ranges were queued.
// SAFETY: `rust_x86_icache_finish` is a unique linker symbol matching `<arch/aspace.h>`.
#[unsafe(no_mangle)]
extern "C" fn rust_x86_icache_finish(state: &mut X86VmICacheConsistencyManager) {
    state.finish();
}
