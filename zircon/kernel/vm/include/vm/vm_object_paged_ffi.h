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

#include <arch/aspace.h>
#include <kernel/ffi.h>
#include <vm/attribution.h>
#include <vm/page.h>
#include <vm/page_source.h>
#include <vm/vm_cow_pages.h>
#include <vm/vm_page_list.h>

#include "vm/vm_object_paged.h"

__BEGIN_CDECLS

using cpp_vm_object_lookup_fn = zx_status_t (*)(void* ctx, uint64_t offset, uint64_t paddr);
using cpp_vm_object_dirty_range_fn = zx_status_t (*)(void* ctx, uint64_t range_offset,
                                                     uint64_t range_len, bool range_is_zero);

FFI_ALWAYS_INLINE void cpp_vm_object_paged_free(VmObjectPaged* vmo);
VmObjectPaged* cpp_vm_object_paged_create(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                                          zx_status_t* out_status);
VmObjectPaged* cpp_vm_object_paged_create_contiguous(uint32_t pmm_alloc_flags, uint64_t size,
                                                     uint8_t alignment_log2,
                                                     zx_status_t* out_status);
VmObjectPaged* cpp_vm_object_paged_create_external(PageSource* src, uint32_t options, uint64_t size,
                                                   zx_status_t* out_status);
void cpp_vm_object_paged_reset_pager_vmo_stats(VmObjectPaged* vmo);
VmObjectPaged* cpp_vm_object_paged_create_from_wired_pages(const void* data, size_t size,
                                                           bool exclusive, zx_status_t* out_status);
VmCowPages* cpp_vm_object_paged_debug_get_cow_pages(VmObjectPaged* vmo);
uint64_t cpp_vm_object_paged_size_locked(const VmObjectPaged* vmo);
bool cpp_vm_object_paged_lock_is_held(const VmObjectPaged* vmo);
const VmCowPages* cpp_vm_object_paged_cow_pages(const VmObjectPaged* vmo);
vm_page_t* cpp_vm_object_paged_debug_get_page(VmObjectPaged* vmo, uint64_t offset);

zx_status_t cpp_vm_object_paged_zero_range(VmObjectPaged* vmo, uint64_t offset, uint64_t length);
zx_status_t cpp_vm_object_paged_zero_range_untracked(VmObjectPaged* vmo, uint64_t offset,
                                                     uint64_t length);
zx_status_t cpp_vm_object_paged_resize(VmObjectPaged* vmo, uint64_t size);
void cpp_vm_object_paged_unmap_and_call(VmObjectPaged* vmo, uint64_t offset, uint64_t len,
                                        void (*call_fn)(void* ctx), void* call_ctx);
void cpp_vm_object_paged_set_user_stream_size(VmObjectPaged* vmo, StreamSizeManager* ssm);
bool cpp_vm_object_paged_user_stream_size_locked(VmObjectPaged* vmo, uint64_t* out_stream_size);
bool cpp_vm_object_paged_get_cow_range(const VmObjectPaged* vmo, uint64_t offset, uint64_t len,
                                       ffi::Uninitialized<VmCowRange>* out);

void cpp_vm_object_paged_range_change_update_locked(VmObjectPaged* vmo, uint64_t offset,
                                                    uint64_t len, VmObject::RangeChangeOp op);
bool cpp_vm_object_paged_can_dedup_zero_pages_locked(VmObjectPaged* vmo);

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_commit_range_pinned(VmObjectPaged* vmo,
                                                                      uint64_t offset, uint64_t len,
                                                                      bool write);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_prefetch_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_decommit_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE void cpp_vm_object_paged_unpin(VmObjectPaged* vmo, uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE bool cpp_vm_object_paged_debug_is_range_pinned(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_try_lock_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lock_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             zx_vmo_lock_state_t* lock_state_out);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_unlock_range(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_read(VmObjectPaged* vmo, void* ptr,
                                                       uint64_t offset, size_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_write(VmObjectPaged* vmo, const void* ptr,
                                                        uint64_t offset, size_t len);
zx_status_t cpp_vm_object_paged_read_user(VmObjectPaged* vmo, void* buffer, uint64_t offset,
                                          size_t size, uint8_t options, size_t* out_actual);
zx_status_t cpp_vm_object_paged_write_user(VmObjectPaged* vmo, const void* buffer, uint64_t offset,
                                           size_t size, uint8_t options,
                                           void (*on_bytes_transferred)(void* ctx, uint64_t offset,
                                                                        size_t len),
                                           void* on_bytes_transferred_ctx, size_t* out_actual);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lookup(VmObjectPaged* vmo, uint64_t offset,
                                                         uint64_t len, void* ctx,
                                                         cpp_vm_object_lookup_fn callback);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lookup_contiguous(VmObjectPaged* vmo,
                                                                    uint64_t offset, uint64_t len,
                                                                    paddr_t* out_paddr);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_take_pages(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len, VmPageSpliceList* pages);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_supply_pages(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len,
                                                               VmPageSpliceList* pages,
                                                               SupplyOptions options);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_fail_page_requests(VmObjectPaged* vmo,
                                                                     uint64_t offset, uint64_t len,
                                                                     zx_status_t error_status);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_dirty_pages(VmObjectPaged* vmo, uint64_t offset,
                                                              uint64_t len);
zx_status_t cpp_vm_object_paged_enumerate_dirty_ranges(VmObjectPaged* vmo, uint64_t offset,
                                                       uint64_t len, void* ctx,
                                                       cpp_vm_object_dirty_range_fn dirty_range_fn);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_writeback_begin(VmObjectPaged* vmo,
                                                                  uint64_t offset, uint64_t len,
                                                                  bool is_zero_range);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_writeback_end(VmObjectPaged* vmo, uint64_t offset,
                                                                uint64_t len);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_hint_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             VmObject::EvictionHint hint);
void cpp_vm_object_paged_commit_high_priority_pages(VmObjectPaged* vmo, uint64_t offset,
                                                    uint64_t len);
void cpp_vm_object_paged_dump(const VmObjectPaged* vmo, uint32_t depth, bool verbose);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_cache_op(VmObjectPaged* vmo, uint64_t offset,
                                                           uint64_t len,
                                                           VmObject::CacheOpType type);
FFI_ALWAYS_INLINE zx_status_t
cpp_vm_object_paged_set_mapping_cache_policy(VmObjectPaged* vmo, arch_mmu_flags_t cache_policy);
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
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_get_page(VmObjectPaged* vmo, uint64_t offset,
                                                           uint32_t pf_flags,
                                                           MultiPageRequest* page_request,
                                                           vm_page_t** out_page, paddr_t* out_pa);
FFI_ALWAYS_INLINE VmObject::ChildType cpp_vm_object_paged_child_type(const VmObjectPaged* vmo);
FFI_ALWAYS_INLINE uint64_t cpp_vm_object_paged_parent_user_id(const VmObjectPaged* vmo);
FFI_ALWAYS_INLINE void cpp_vm_object_paged_get_attributed_memory_in_range(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, vm::AttributionCounts* out_counts);
FFI_ALWAYS_INLINE void cpp_vm_object_paged_get_attributed_memory_in_reference_owner(
    const VmObjectPaged* vmo, vm::AttributionCounts* out_counts);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_
