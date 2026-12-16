// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::mp::CpuidIo;

unsafe extern "C" {
    #[link_name = "gBootCpuid0"]
    pub static G_BOOT_CPUID_0: CpuidIo;

    #[link_name = "gBootCpuidFeature"]
    pub static G_BOOT_CPUID_FEATURE: CpuidIo;

    /// Assembly SYSCALL entry point (`x86_syscall` in `syscall.S`).
    ///
    /// # Safety
    ///
    /// This is an assembly syscall entry point label and must never be called directly from Rust.
    #[link_name = "x86_syscall"]
    pub fn x86_syscall();

    /// Enables interrupts and executes `HLT` (`x86_enable_ints_and_hlt` in `ops.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that CPL is 0 and interrupts are disabled on entry.
    pub fn x86_enable_ints_and_hlt();
}
