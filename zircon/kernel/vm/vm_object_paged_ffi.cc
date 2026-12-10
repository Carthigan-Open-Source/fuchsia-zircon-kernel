// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_paged_ffi.h"

#include <zircon/types.h>

#include <new>

#include <fbl/alloc_checker.h>
#include <kernel/ffi.h>

#include "vm/vm_object_paged.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void* cpp_vm_object_paged_alloc_uninit() {
  static_assert(alignof(VmObjectPaged) <= __STDCPP_DEFAULT_NEW_ALIGNMENT__);
  fbl::AllocChecker ac;
  void* mem = ::operator new(sizeof(VmObjectPaged), ac);
  return ac.check() ? mem : nullptr;
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_free_uninit(void* mem) {
  ::operator delete(mem, sizeof(VmObjectPaged));
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_init_in_place(void* mem, uint32_t options,
                                                                   VmCowPages* cow_pages) {
  auto vmo = fbl::AdoptRef<VmObjectPaged>(
      new (mem) VmObjectPaged(options, fbl::ImportFromRawPtr(cow_pages)));
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_free(VmObjectPaged* vmo) { delete vmo; }

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_new(uint32_t options, VmCowPages* cow_pages,
                                                         uint64_t range_offset,
                                                         uint64_t range_len) {
  // The new VmObjectPaged takes a reference to `cow_pages` only if the allocation succeeds.
  fbl::AllocChecker ac;
  auto vmo = fbl::AdoptRef<VmObjectPaged>(new (&ac) VmObjectPaged(
      options, fbl::RefPtr<VmCowPages>(cow_pages), VmCowRange(range_offset, range_len)));
  if (!ac.check()) {
    return nullptr;
  }
  return fbl::ExportToRawPtr(&vmo);
}

}  // extern "C"
