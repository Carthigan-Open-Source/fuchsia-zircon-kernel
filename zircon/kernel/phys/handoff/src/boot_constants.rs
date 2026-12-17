// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/boot-constants.h>`.

use boot_options::BootOptions;

use crate::bindings;
use crate::ptr::{KernelImageSlice, PermanentPtr, PermanentStr};

unsafe extern "C" {
    // Matches the `kBootConstants` label defined in `.rodata.kBootConstants`
    // in `zircon/kernel/top/handoff.rs`.
    #[link_name = "kBootConstants"]
    static BOOT_CONSTANTS: BootConstants;
}

/// Rust counterpart of `BootConstants` in `<phys/handoff/boot-constants.h>`.
///
/// These are constants as far as the kernel is concerned, but physboot fills them in as
/// variables at boot time. Things should be placed here only when they should be permanently
/// accessible as read-only global variables for the lifetime of the kernel proper after boot.
/// Things that are only needed temporarily at boot to initialize other kernel state are instead
/// passed in [`Handoff`](crate::Handoff), which is discarded after boot time.
#[repr(C)]
pub struct BootConstants {
    /// The physical address at which the kernel was loaded. The virtual address
    /// `__executable_start` is mapped to this.
    pub kernel_physical_load_address: usize,

    /// Boot options as parsed (modulo redacted `kernel.entropy-mixin`). This is always set.
    pub boot_options: PermanentPtr<BootOptions>,

    /// `ZBI_TYPE_HW_REBOOT_REASON` payload (or as initialized if no ZBI item).
    pub hw_reboot_reason: zbi::HwRebootReason,

    /// This indicates the `kernel.bypass-debuglog` option or its compile-time override in
    /// `kZirconAbiSpec.always_bypass_debuglog`. In the kernel proper, only this is consulted, not
    /// `BootOptions::bypass_debuglog`. It causes the kernel proper's printfs to write directly to
    /// the console. It also has the side effect of disabling UART Tx interrupts, which causes all
    /// of the serial writes to be polling.
    pub bypass_debuglog: bool,

    /// This is a multi-line string of important information to precede a panic message, for
    /// example. It includes full symbolizer markup context logging for the kernel as well as
    /// version and build information.
    pub kernel_debug_ident: PermanentStr,

    /// This is a substring (prefix) of that same string (same memory), that's just the
    /// human-readable summary without the full markup.
    pub kernel_version_ident: PermanentStr,

    /// This is a substring of both those strings, and is just exactly what
    /// `zx_system_get_version_string()` will return to users.
    pub system_version_string: PermanentStr,

    /// This is the kernel's ELF build ID as raw bytes, pointing directly into the ELF note in the
    /// kernel's own RODATA.
    pub elf_build_id: KernelImageSlice<u8>,
}

check_cpp_layout!(struct BootConstants as bindings::BootConstants {
    kernel_physical_load_address,
    boot_options,
    hw_reboot_reason,
    bypass_debuglog,
    kernel_debug_ident,
    kernel_version_ident,
    system_version_string,
    elf_build_id,
});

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
        unsafe { self.elf_build_id.as_ref() }
    }
}
