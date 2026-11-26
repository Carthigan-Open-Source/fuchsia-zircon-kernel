// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_ffi.h"

#include <zircon/types.h>

#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>

#include "vm/vm_address_region.h"
#include "vm/vm_object.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void* cpp_vm_object_get_ref_counted(const VmObject* vmo) {
  return const_cast<fbl::RefCountedUpgradeable<VmObject>*>(
      static_cast<const fbl::RefCountedUpgradeable<VmObject>*>(vmo));
}

FFI_ALWAYS_INLINE void cpp_vm_object_free(VmObject* vmo) { vmo->fbl_recycle(); }

FFI_ALWAYS_INLINE void cpp_vm_object_assert_canary(const VmObject* vmo) { vmo->canary_.Assert(); }

FFI_ALWAYS_INLINE bool cpp_vm_object_is_paged(const VmObject* vmo) { return vmo->is_paged(); }

FFI_ALWAYS_INLINE uint32_t cpp_vm_object_options(const VmObject* vmo) { return vmo->options(); }

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_set_name(VmObject* vmo, const char* name, size_t len) {
  return vmo->set_name(name, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_get_name(const VmObject* vmo, char* out_name, size_t len) {
  vmo->get_name(out_name, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_get_name_locked(const VmObject* vmo, char* out_name,
                                                     size_t len) TA_NO_THREAD_SAFETY_ANALYSIS {
  vmo->get_name_locked(out_name, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_set_child_observer(VmObject* vmo,
                                                        VmObjectChildObserver* child_observer) {
  vmo->SetChildObserver(child_observer);
}

FFI_ALWAYS_INLINE arch_mmu_flags_t cpp_vm_object_get_mapping_cache_policy(const VmObject* vmo) {
  return vmo->GetMappingCachePolicy();
}

FFI_ALWAYS_INLINE arch_mmu_flags_t
cpp_vm_object_get_mapping_cache_policy_locked(const VmObject* vmo) TA_NO_THREAD_SAFETY_ANALYSIS {
  return vmo->GetMappingCachePolicyLocked();
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_add_mapping_locked(VmObject* vmo, VmMapping* mapping)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return vmo->AddMappingLocked(mapping);
}

FFI_ALWAYS_INLINE void cpp_vm_object_remove_mapping_locked(VmObject* vmo, VmMapping* mapping)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  vmo->RemoveMappingLocked(mapping);
}

FFI_ALWAYS_INLINE void cpp_vm_object_set_user_id(VmObject* vmo, uint64_t user_id) {
  vmo->set_user_id(user_id);
}

FFI_ALWAYS_INLINE uint64_t cpp_vm_object_user_id(const VmObject* vmo) { return vmo->user_id(); }

FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_children(const VmObject* vmo) {
  return vmo->num_children();
}

FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_mappings(const VmObject* vmo) {
  return vmo->num_mappings();
}

FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_mappings_locked(const VmObject* vmo)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return vmo->num_mappings_locked();
}

FFI_ALWAYS_INLINE uint32_t cpp_vm_object_share_count(const VmObject* vmo) {
  return vmo->share_count();
}

FFI_ALWAYS_INLINE void cpp_vm_deferred_deleter_do_deferred_delete(VmObject* vmo) {
  VmDeferredDeleter::DoDeferredDelete(fbl::ImportFromRawPtr(vmo));
}

}  // extern "C"
