// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Accessors for fields in `kBootConstants`.

use phys_handoff::BootConstants;

/// Returns `kBootConstants.kernel_version_ident`: the human-readable prefix of the debug ident.
pub(crate) fn kernel_version_ident() -> &'static [u8] {
    BootConstants::get().kernel_version_ident()
}

/// Returns `kBootConstants.kernel_debug_ident`: the version ident followed by the kernel's full
/// symbolizer markup context.
pub(crate) fn kernel_debug_ident() -> &'static [u8] {
    BootConstants::get().kernel_debug_ident()
}

/// Returns `kBootConstants.system_version_string`: the version string returned to userspace by
/// `zx_system_get_version_string()`.
pub(crate) fn system_version_string() -> &'static [u8] {
    BootConstants::get().system_version_string()
}

/// Returns `kBootConstants.elf_build_id`: the kernel's ELF build ID as raw bytes.
pub(crate) fn elf_build_id() -> &'static [u8] {
    BootConstants::get().elf_build_id()
}
