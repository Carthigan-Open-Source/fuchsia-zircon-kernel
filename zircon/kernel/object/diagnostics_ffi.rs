// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#[cfg(console_enabled)]
use core::ffi::c_char;
#[cfg(console_enabled)]
use zx_types::zx_koid_t;

#[cfg(console_enabled)]
unsafe extern "C" {
    fn cpp_dump_orphaned_mapped_vmos(format_unit: c_char);
    fn cpp_dump_vm_object_cow_tree(id: zx_koid_t);
}

/// Dumps summary statistics for orphaned mapped VMOs using `format_unit`.
#[cfg(console_enabled)]
pub(super) fn dump_orphaned_mapped_vmos(format_unit: u8) {
    // SAFETY: Takes only a scalar format unit and synchronizes VMO list access internally.
    unsafe { cpp_dump_orphaned_mapped_vmos(format_unit as c_char) };
}

/// Dumps the copy-on-write tree for the VMO with koid `id`.
#[cfg(console_enabled)]
pub(super) fn dump_vm_object_cow_tree(id: zx_koid_t) {
    // SAFETY: Takes only a scalar koid and synchronizes VMO/COW-tree access internally.
    unsafe { cpp_dump_vm_object_cow_tree(id) };
}
