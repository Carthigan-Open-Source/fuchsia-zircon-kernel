// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![no_std]

#[expect(non_camel_case_types, non_upper_case_globals)]
mod sys {
    include!(rustenv_path::envpath!("HANDOFF_BINDINGS_RS"));
}

pub use sys::*;

use core::ffi::{CStr, c_char};
use core::mem::MaybeUninit;

unsafe extern "C" {
    fn cpp_phys_handoff_get() -> *const PhysHandoff;
    fn cpp_phys_handoff_vmars(handoff: &PhysHandoff, count: &mut usize) -> *const PhysVmar;
    fn cpp_phys_handoff_temporary_vmar(handoff: &PhysHandoff) -> *const PhysVmar;
    fn cpp_phys_handoff_heap_vmar(handoff: &PhysHandoff) -> *const PhysVmar;
    fn cpp_phys_vmar_mappings(vmar: &PhysVmar, count: &mut usize) -> *const PhysMapping;
    fn cpp_phys_vmar_permissions(vmar: &PhysVmar, out: *mut PhysMapping_Permissions);
    fn cpp_phys_vmar_log(vmar: &PhysVmar, prefix: *const c_char);
    fn cpp_phys_mapping_permissions_readable(perms: &PhysMapping_Permissions) -> bool;
    fn cpp_phys_mapping_permissions_writable(perms: &PhysMapping_Permissions) -> bool;
    fn cpp_phys_mapping_permissions_executable(perms: &PhysMapping_Permissions) -> bool;
}

impl PhysVmObject {
    /// Returns the NUL-terminated name of this hand-off VM object.
    #[inline]
    pub fn name(&self) -> &CStr {
        // SAFETY: `c_char` and `u8` have the same size and alignment.
        let bytes =
            unsafe { core::slice::from_raw_parts(self.name.0.as_ptr().cast(), self.name.0.len()) };
        CStr::from_bytes_until_nul(bytes).expect("PhysVmObject::name is NUL-terminated")
    }
}

impl PhysMapping {
    /// Returns the NUL-terminated name of this mapping.
    #[inline]
    pub fn name(&self) -> &CStr {
        self._base.name()
    }
}

impl PhysMapping_Permissions {
    #[inline]
    pub fn readable(self) -> bool {
        // SAFETY: `self` is a valid `PhysMapping::Permissions`.
        unsafe { cpp_phys_mapping_permissions_readable(&self) }
    }

    #[inline]
    pub fn writable(self) -> bool {
        // SAFETY: `self` is a valid `PhysMapping::Permissions`.
        unsafe { cpp_phys_mapping_permissions_writable(&self) }
    }

    #[inline]
    pub fn executable(self) -> bool {
        // SAFETY: `self` is a valid `PhysMapping::Permissions`.
        unsafe { cpp_phys_mapping_permissions_executable(&self) }
    }
}

impl PhysVmar {
    /// Returns the NUL-terminated name of this VMAR.
    #[inline]
    pub fn name(&self) -> &CStr {
        self._base.name()
    }

    /// Logs the VMAR and its mappings.
    ///
    /// # Safety
    ///
    /// `self` must be a valid `PhysVmar` initialized by `physboot`, and temporary hand-off memory
    /// backing `self.mappings` must still be mapped.
    #[inline]
    pub unsafe fn log(&self, prefix: &CStr) {
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` and temporary hand-off memory is
        // mapped; `prefix` is NUL-terminated.
        unsafe { cpp_phys_vmar_log(self, prefix.as_ptr()) };
    }

    /// Returns the union of all mapping permissions in this VMAR.
    ///
    /// # Safety
    ///
    /// `self` must be a valid `PhysVmar` initialized by `physboot`, and temporary hand-off memory
    /// backing `self.mappings` must still be mapped.
    #[inline]
    pub unsafe fn permissions(&self) -> PhysMapping_Permissions {
        let mut out = MaybeUninit::uninit();
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` and temporary hand-off memory is
        // mapped; `out` is valid writable storage.
        unsafe {
            cpp_phys_vmar_permissions(self, out.as_mut_ptr());
            out.assume_init()
        }
    }

    /// Returns the mappings within this VMAR.
    ///
    /// # Safety
    ///
    /// `self` must be a valid `PhysVmar` initialized by `physboot`, and temporary hand-off memory
    /// backing `self.mappings` must remain mapped for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn mappings(&self) -> &[PhysMapping] {
        let mut count = 0;
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` and temporary hand-off memory
        // remains mapped.
        unsafe { zr::slice_from_raw_parts(cpp_phys_vmar_mappings(self, &mut count), count) }
    }
}

impl PhysHandoff {
    /// Returns a reference to the global `PhysHandoff` instance initialized by `physboot`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `gPhysHandoff` has been initialized by `physboot` and that
    /// hand-off has not ended (`EndHandoff()` / `vm_end_handoff()` has not been called) for the
    /// entire lifetime `'a` of the returned reference.
    #[inline]
    pub unsafe fn get<'a>() -> &'a Self {
        // SAFETY: Caller guarantees `gPhysHandoff` points to valid temporary hand-off memory that
        // remains mapped and immutable for `'a`.
        unsafe { cpp_phys_handoff_get().as_ref() }.expect("gPhysHandoff is non-null")
    }

    /// Returns the kernel's virtual heap VMAR description, if any.
    #[inline]
    pub fn heap_vmar(&self) -> Option<&PhysVmar> {
        // SAFETY: `self` is a valid `PhysHandoff` reference and `heap_vmar` (`std::optional`) is
        // stored inline inside `PhysHandoff`, so any non-null pointer returned by
        // `cpp_phys_handoff_heap_vmar` is valid and aligned for the lifetime of `self`.
        unsafe { cpp_phys_handoff_heap_vmar(self).as_ref() }
    }

    /// Returns the permanent VMARs to construct.
    ///
    /// # Safety
    ///
    /// `self` must be a valid `PhysHandoff` initialized by `physboot`, and temporary hand-off
    /// memory backing `self.vmars` must remain mapped for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn vmars(&self) -> &[PhysVmar] {
        let mut count = 0;
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` and temporary hand-off memory
        // remains mapped.
        unsafe { zr::slice_from_raw_parts(cpp_phys_handoff_vmars(self, &mut count), count) }
    }

    /// Returns the VMAR comprising all temporary hand-off mappings.
    ///
    /// # Safety
    ///
    /// `self` must be a valid `PhysHandoff` initialized by `physboot`, and temporary hand-off
    /// memory backing `self.temporary_vmar` must remain mapped for the lifetime of the returned
    /// reference.
    #[inline]
    pub unsafe fn temporary_vmar(&self) -> &PhysVmar {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` and temporary hand-off memory
        // remains mapped.
        unsafe { cpp_phys_handoff_temporary_vmar(self).as_ref() }
            .expect("PhysHandoff::temporary_vmar is non-null")
    }
}
