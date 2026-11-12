// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::diagnostics::ktrace_report_live_processes;
#[cfg(console_enabled)]
use core::ffi::{CStr, c_char};
#[cfg(console_enabled)]
use zx_types::{zx_koid_t, zx_obj_type_t};

/// Emits a kernel object record for the kernel and every live process to the trace buffer.
#[unsafe(no_mangle)]
pub extern "C" fn rust_ktrace_report_live_processes() {
    ktrace_report_live_processes();
}

#[cfg(console_enabled)]
unsafe extern "C" {
    fn cpp_dump_process_handles(id: zx_koid_t);
    fn cpp_dump_peer_dispatchers_by_koid(obj_type: zx_obj_type_t, id: zx_koid_t);
    fn cpp_dump_all_peer_dispatchers(obj_type: zx_obj_type_t);
    fn cpp_dump_all_vm_objects(hidden_only: bool, format_unit: c_char);
    fn cpp_dump_orphaned_slices(format_unit: c_char);
    fn cpp_dump_orphaned_mapped_vmos(format_unit: c_char);
    fn cpp_dump_process_vm_objects(id: zx_koid_t, format_unit: c_char);
    fn cpp_dump_vm_object_cow_tree(id: zx_koid_t);
    fn cpp_dump_process_address_space(id: zx_koid_t);
    fn cpp_dump_process_memory_usage(prefix: *const c_char, min_bytes: usize);
    fn cpp_dump_handles_for_koid(id: zx_koid_t);
}

/// Dumps handles for the process with koid `id` to the kernel console.
#[cfg(console_enabled)]
pub(super) fn dump_process_handles(id: zx_koid_t) {
    // SAFETY: Takes only a scalar koid and synchronizes process/handle-table access internally.
    unsafe { cpp_dump_process_handles(id) };
}

/// Dumps peer dispatchers of `obj_type` matching process or object koid `id`.
#[cfg(console_enabled)]
pub(super) fn dump_peer_dispatchers_by_koid(obj_type: zx_obj_type_t, id: zx_koid_t) {
    // SAFETY: Takes only scalar arguments and synchronizes process/handle-table access internally.
    unsafe { cpp_dump_peer_dispatchers_by_koid(obj_type, id) };
}

/// Dumps all peer dispatchers of `obj_type` across all processes.
#[cfg(console_enabled)]
pub(super) fn dump_all_peer_dispatchers(obj_type: zx_obj_type_t) {
    // SAFETY: Takes only a scalar object type and synchronizes process/handle-table access
    // internally.
    unsafe { cpp_dump_all_peer_dispatchers(obj_type) };
}

/// Dumps all (or hidden-only) VMOs in the system using `format_unit`.
#[cfg(console_enabled)]
pub(super) fn dump_all_vm_objects(hidden_only: bool, format_unit: c_char) {
    // SAFETY: Takes only scalar arguments and synchronizes VMO list access internally.
    unsafe { cpp_dump_all_vm_objects(hidden_only, format_unit) };
}

/// Dumps summary statistics for orphaned slice VMOs using `format_unit`.
#[cfg(console_enabled)]
pub(super) fn dump_orphaned_slices(format_unit: c_char) {
    // SAFETY: Takes only a scalar format unit and synchronizes VMO list access internally.
    unsafe { cpp_dump_orphaned_slices(format_unit) };
}

/// Dumps summary statistics for orphaned mapped VMOs using `format_unit`.
#[cfg(console_enabled)]
pub(super) fn dump_orphaned_mapped_vmos(format_unit: c_char) {
    // SAFETY: Takes only a scalar format unit and synchronizes VMO list access internally.
    unsafe { cpp_dump_orphaned_mapped_vmos(format_unit) };
}

/// Dumps VMOs held or mapped by the process with koid `id` using `format_unit`.
#[cfg(console_enabled)]
pub(super) fn dump_process_vm_objects(id: zx_koid_t, format_unit: c_char) {
    // SAFETY: Takes only scalar arguments and synchronizes process/VMO access internally.
    unsafe { cpp_dump_process_vm_objects(id, format_unit) };
}

/// Dumps the copy-on-write tree for the VMO with koid `id`.
#[cfg(console_enabled)]
pub(super) fn dump_vm_object_cow_tree(id: zx_koid_t) {
    // SAFETY: Takes only a scalar koid and synchronizes VMO/COW-tree access internally.
    unsafe { cpp_dump_vm_object_cow_tree(id) };
}

/// Dumps the address space of the process with koid `id`.
#[cfg(console_enabled)]
pub(super) fn dump_process_address_space(id: zx_koid_t) {
    // SAFETY: Takes only a scalar koid and synchronizes process/aspace access internally.
    unsafe { cpp_dump_process_address_space(id) };
}

/// Dumps processes whose uncompressed memory attribution is at least `min_bytes`.
#[cfg(console_enabled)]
pub(super) fn dump_process_memory_usage(prefix: &CStr, min_bytes: usize) {
    // SAFETY: `prefix.as_ptr()` points to a valid, NUL-terminated C string for the duration of the
    // call.
    unsafe { cpp_dump_process_memory_usage(prefix.as_ptr(), min_bytes) };
}

/// Dumps all handles and owning processes for `id`.
#[cfg(console_enabled)]
pub(super) fn dump_handles_for_koid(id: zx_koid_t) {
    // SAFETY: Takes only a scalar koid and synchronizes process/handle-table access internally.
    unsafe { cpp_dump_handles_for_koid(id) };
}
