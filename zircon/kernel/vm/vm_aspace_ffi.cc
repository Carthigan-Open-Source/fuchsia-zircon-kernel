// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <fbl/alloc_checker.h>
#include <vm/vm_aspace_ffi.h>

static_assert(sizeof(ffi::Uninitialized<VmAspace>) == sizeof(VmAspace));
static_assert(alignof(ffi::Uninitialized<VmAspace>) == alignof(VmAspace));

extern "C" {
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language
// inlining works.

FFI_ALWAYS_INLINE fbl::RefCounted<VmAspace>* cpp_vm_aspace_get_ref_counted(VmAspace* aspace) {
  return aspace;
}

FFI_ALWAYS_INLINE void* cpp_vm_aspace_state(VmAspace* aspace) { return &aspace->opaque_storage_; }

FFI_ALWAYS_INLINE void* cpp_vm_aspace_canary(VmAspace* aspace) { return &aspace->canary_storage_; }

FFI_ALWAYS_INLINE VmAspace* cpp_vm_aspace_new(vaddr_t base, size_t size, uint8_t type,
                                              const char* name, size_t name_len) {
  fbl::AllocChecker ac;
  VmAspace* aspace =
      new (&ac) VmAspace(base, size, static_cast<VmAspace::Type>(type), name, name_len);
  return ac.check() ? aspace : nullptr;
}

FFI_ALWAYS_INLINE void cpp_vm_aspace_construct(ffi::Uninitialized<VmAspace>* storage, vaddr_t base,
                                               size_t size, uint8_t type, const char* name,
                                               size_t name_len) {
  storage->Initialize(base, size, static_cast<VmAspace::Type>(type), name, name_len);
}

FFI_ALWAYS_INLINE void cpp_vm_aspace_free(VmAspace* aspace) { delete aspace; }
}
