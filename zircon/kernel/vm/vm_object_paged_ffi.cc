// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_paged_ffi.h"

#include <zircon/types.h>

#include <kernel/ffi.h>

#include "vm/vm_object_paged.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void cpp_vm_object_paged_free(VmObjectPaged* vmo) { delete vmo; }

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_create(uint32_t pmm_alloc_flags,
                                                            uint32_t options, uint64_t size,
                                                            zx_status_t* out_status) {
  fbl::RefPtr<VmObjectPaged> vmo;
  *out_status = VmObjectPaged::Create(pmm_alloc_flags, options, size, &vmo);
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_create_contiguous(uint32_t pmm_alloc_flags,
                                                                       uint64_t size,
                                                                       uint8_t alignment_log2,
                                                                       zx_status_t* out_status) {
  fbl::RefPtr<VmObjectPaged> vmo;
  *out_status = VmObjectPaged::CreateContiguous(pmm_alloc_flags, size, alignment_log2, &vmo);
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_create_external(PageSource* src,
                                                                     uint32_t options,
                                                                     uint64_t size,
                                                                     zx_status_t* out_status) {
  fbl::RefPtr<VmObjectPaged> vmo;
  *out_status = VmObjectPaged::CreateExternal(fbl::ImportFromRawPtr(src), options, size, &vmo);
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_create_from_wired_pages(
    const void* data, size_t size, bool exclusive, zx_status_t* out_status) {
  fbl::RefPtr<VmObjectPaged> vmo;
  *out_status = VmObjectPaged::CreateFromWiredPages(data, size, exclusive, &vmo);
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len) {
  return vmo->CommitRange(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range_pinned(VmObjectPaged* vmo,
                                                                      uint64_t offset, uint64_t len,
                                                                      bool write) {
  return vmo->CommitRangePinned(offset, len, write);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_prefetch_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len) {
  return vmo->PrefetchRange(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_take_pages(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             VmPageSpliceList* pages) {
  return vmo->TakePages(offset, len, pages);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_supply_pages(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len,
                                                               VmPageSpliceList* pages,
                                                               SupplyOptions options) {
  return vmo->SupplyPages(offset, len, pages, options);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_dirty_pages(VmObjectPaged* vmo, uint64_t offset,
                                                              uint64_t len) {
  return vmo->DirtyPages(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_hint_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             VmObject::EvictionHint hint) {
  return vmo->HintRange(offset, len, hint);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_dump(const VmObjectPaged* vmo, uint32_t depth,
                                                bool verbose) {
  vmo->Dump(depth, verbose);
}

FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_clone(
    VmObjectPaged* vmo, Resizability resizable, SnapshotType snapshot_type, uint64_t offset,
    uint64_t size, bool copy_name, zx_status_t* out_status) {
  fbl::RefPtr<VmObject> child;
  *out_status = vmo->CreateClone(resizable, snapshot_type, offset, size, copy_name, &child);
  return fbl::ExportToRawPtr(&child);
}

FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_child_slice(VmObjectPaged* vmo,
                                                                   uint64_t offset, uint64_t size,
                                                                   bool copy_name,
                                                                   zx_status_t* out_status) {
  fbl::RefPtr<VmObject> child;
  *out_status = vmo->CreateChildSlice(offset, size, copy_name, &child);
  return fbl::ExportToRawPtr(&child);
}

FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_child_reference(
    VmObjectPaged* vmo, Resizability resizable, uint64_t offset, uint64_t size, bool copy_name,
    bool* out_first_child, zx_status_t* out_status) {
  fbl::RefPtr<VmObject> child;
  *out_status =
      vmo->CreateChildReference(resizable, offset, size, copy_name, out_first_child, &child);
  return fbl::ExportToRawPtr(&child);
}

}  // extern "C"
