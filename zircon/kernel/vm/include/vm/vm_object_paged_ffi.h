// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <vm/page_source.h>
#include <vm/vm_page_list.h>

#include "vm/vm_object_paged.h"

__BEGIN_CDECLS

FFI_ALWAYS_INLINE void cpp_vm_object_paged_free(VmObjectPaged* vmo);
VmObjectPaged* cpp_vm_object_paged_create(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                                          zx_status_t* out_status);
VmObjectPaged* cpp_vm_object_paged_create_contiguous(uint32_t pmm_alloc_flags, uint64_t size,
                                                     uint8_t alignment_log2,
                                                     zx_status_t* out_status);
VmObjectPaged* cpp_vm_object_paged_create_external(PageSource* src, uint32_t options, uint64_t size,
                                                   zx_status_t* out_status);
VmObjectPaged* cpp_vm_object_paged_create_from_wired_pages(const void* data, size_t size,
                                                           bool exclusive, zx_status_t* out_status);

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range_pinned(VmObjectPaged* vmo,
                                                                      uint64_t offset, uint64_t len,
                                                                      bool write);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_prefetch_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_take_pages(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len, VmPageSpliceList* pages);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_supply_pages(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len,
                                                               VmPageSpliceList* pages,
                                                               SupplyOptions options);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_dirty_pages(VmObjectPaged* vmo, uint64_t offset,
                                                              uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_hint_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             VmObject::EvictionHint hint);
void cpp_vm_object_paged_dump(const VmObjectPaged* vmo, uint32_t depth, bool verbose);
FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_clone(
    VmObjectPaged* vmo, Resizability resizable, SnapshotType snapshot_type, uint64_t offset,
    uint64_t size, bool copy_name, zx_status_t* out_status);
FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_child_slice(VmObjectPaged* vmo,
                                                                   uint64_t offset, uint64_t size,
                                                                   bool copy_name,
                                                                   zx_status_t* out_status);
FFI_ALWAYS_INLINE VmObject* cpp_vm_object_paged_create_child_reference(
    VmObjectPaged* vmo, Resizability resizable, uint64_t offset, uint64_t size, bool copy_name,
    bool* out_first_child, zx_status_t* out_status);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_
