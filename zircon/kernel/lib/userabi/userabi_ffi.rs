// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::VDso;
use crate::vm::vm_aspace::VmAspaceLockClass;
use crate::vm::vm_mapping::VmMapping;
use crate::vm::vm_object::VmObject;
#[cfg(enable_entropy_collector_test)]
use core::ffi::c_void;
#[cfg(enable_entropy_collector_test)]
use fbl::RefPtr;
use ksync::LockToken;
use libc::stdio::FILE;
use zx_types::zx_ticks_t;

pub fn boot_options_show(defaults: bool, out: &FILE) {
    // SAFETY: `out` points to a valid `FILE` for the duration of the call.
    unsafe { cpp_boot_options_show(defaults, out) }
}

#[cfg(enable_entropy_collector_test)]
pub fn entropy_was_lost() -> bool {
    // SAFETY: Reads the global `entropy_was_lost` flag.
    unsafe { cpp_entropy_was_lost() }
}

#[cfg(enable_entropy_collector_test)]
pub fn entropy_vmo() -> Option<RefPtr<VmObject>> {
    // SAFETY: `cpp_entropy_vmo` exports a reference to `entropy_vmo` or returns null.
    unsafe { VmObject::from_raw(cpp_entropy_vmo().cast()) }
}

#[cfg(enable_entropy_collector_test)]
pub fn entropy_vmo_stream_size() -> u64 {
    // SAFETY: Reads the global `entropy_vmo_stream_size`.
    unsafe { cpp_entropy_vmo_stream_size() as u64 }
}

#[cfg(all(target_arch = "aarch64", debug_assertions))]
pub fn arm64_print_midr_cpu_name(out: &FILE) {
    // SAFETY: `out` points to a valid `FILE` for the duration of the call.
    unsafe { cpp_arm64_print_midr_cpu_name(out) }
}

unsafe extern "C" {
    fn cpp_boot_options_show(defaults: bool, out: *const FILE);
    #[cfg(enable_entropy_collector_test)]
    fn cpp_entropy_was_lost() -> bool;
    #[cfg(enable_entropy_collector_test)]
    fn cpp_entropy_vmo() -> *mut c_void;
    #[cfg(enable_entropy_collector_test)]
    fn cpp_entropy_vmo_stream_size() -> usize;
    #[cfg(all(target_arch = "aarch64", debug_assertions))]
    fn cpp_arm64_print_midr_cpu_name(out: *const FILE);
}
/// FFI entry point for [`VDso::vmo_is_vdso`]. C++ passes a non-null `const VmObject*`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_vdso_vmo_is_vdso(vmo: &VmObject) -> bool {
    VDso::vmo_is_vdso(vmo)
}

/// FFI entry point for [`VDso::valid_code_mapping`].
#[unsafe(no_mangle)]
pub extern "C" fn rust_vdso_valid_code_mapping(vmo_offset: u64, size: usize) -> bool {
    VDso::valid_code_mapping(vmo_offset, size)
}

/// FFI entry point for [`VDso::base_address`].
///
/// # Safety
///
/// `code_mapping` must be a valid reference, and the caller must hold `code_mapping`'s `VmAspace`
/// lock (`code_mapping->lock()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vdso_base_address(code_mapping: &VmMapping) -> usize {
    // SAFETY: The caller guarantees `code_mapping`'s `VmAspace` lock (`code_mapping->lock()`) is
    // held (`TA_REQ(code_mapping->lock())` on `VDso::base_address` in `vdso.h`).
    let token: LockToken<'_, VmAspaceLockClass> = unsafe { LockToken::new() };
    VDso::base_address(code_mapping, &token)
}

/// FFI entry point for [`VDso::set_monotonic_ticks_offset`].
#[unsafe(no_mangle)]
pub extern "C" fn rust_vdso_set_monotonic_ticks_offset(new_offset: zx_ticks_t) {
    VDso::set_monotonic_ticks_offset(new_offset);
}
