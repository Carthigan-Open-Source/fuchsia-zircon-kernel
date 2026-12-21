// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V-specific phys runtime support.

unsafe extern "C" {
    /// Defined in `.bss` by `riscv64/start.S` and written once with the boot
    /// hart ID (`a0`) right after clearing `.bss`, before `phys_entry` runs.
    static BOOT_HART_ID: u64;
}

/// Returns the boot hart ID passed in `a0` to `_start`.
///
/// Valid throughout phys execution, including before `ArchSetUpCpu()`.
pub fn boot_hart_id() -> u64 {
    // SAFETY: `BOOT_HART_ID` is an 8-byte-aligned `u64` in `.bss`,
    // written once by `_start` before `phys_entry` is called and never mutated
    // afterwards.
    unsafe { BOOT_HART_ID }
}

/// Returns the boot hart ID for C++ callers.
#[unsafe(no_mangle)]
extern "C" fn rust_riscv_boot_hart_id() -> u64 {
    boot_hart_id()
}
