// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/boot-constants.h>`.

use crate::sys::BootConstants;

unsafe extern "C" {
    // Matches the `kBootConstants` label defined in `.rodata.kBootConstants`
    // in `zircon/kernel/top/handoff.rs`.
    #[link_name = "kBootConstants"]
    static BOOT_CONSTANTS: BootConstants;
}

impl BootConstants {
    /// Returns a shared reference to the global `BootConstants` populated by physboot.
    #[inline]
    pub fn get() -> &'static Self {
        // SAFETY: `BOOT_CONSTANTS` is populated in `.rodata` by physboot before kernel entry
        // and is never mutated afterward.
        unsafe { &BOOT_CONSTANTS }
    }

    /// Returns `kernel_version_ident`: the human-readable prefix of the debug ident.
    #[inline]
    pub fn kernel_version_ident(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `kernel_version_ident` points to permanent immutable hand-off memory.
        unsafe { self.kernel_version_ident.as_bytes() }
    }

    /// Returns `kernel_debug_ident`: the version ident followed by symbolizer markup context.
    #[inline]
    pub fn kernel_debug_ident(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `kernel_debug_ident` points to permanent immutable hand-off memory.
        unsafe { self.kernel_debug_ident.as_bytes() }
    }

    /// Returns `system_version_string`: the version string for `zx_system_get_version_string()`.
    #[inline]
    pub fn system_version_string(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `system_version_string` points to permanent immutable hand-off memory.
        unsafe { self.system_version_string.as_bytes() }
    }

    /// Returns `elf_build_id`: the kernel's ELF build ID bytes in kernel RODATA.
    #[inline]
    pub fn elf_build_id(&'static self) -> &'static [u8] {
        // SAFETY: `elf_build_id` points directly into the ELF build ID note in immutable kernel
        // RODATA.
        unsafe { self.elf_build_id.as_slice() }
    }
}
