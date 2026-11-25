// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_paged_ffi.h"

#include <lib/user_copy/user_ptr.h>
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

FFI_ALWAYS_INLINE void cpp_vm_object_paged_reset_pager_vmo_stats(VmObjectPaged* vmo) {
  vmo->ResetPagerVmoStats();
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_create_from_wired_pages(
    const void* data, size_t size, bool exclusive, zx_status_t* out_status) {
  fbl::RefPtr<VmObjectPaged> vmo;
  *out_status = VmObjectPaged::CreateFromWiredPages(data, size, exclusive, &vmo);
  return fbl::ExportToRawPtr(&vmo);
}

FFI_ALWAYS_INLINE uint64_t cpp_vm_object_paged_size_locked(const VmObjectPaged* vmo)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return vmo->size_locked();
}

FFI_ALWAYS_INLINE bool cpp_vm_object_paged_lock_is_held(const VmObjectPaged* vmo) {
  return vmo->lock_ref().lock().IsHeld();
}

FFI_ALWAYS_INLINE VmCowPages* cpp_vm_object_paged_debug_get_cow_pages(VmObjectPaged* vmo) {
  fbl::RefPtr<VmCowPages> cow = vmo->DebugGetCowPages();
  return fbl::ExportToRawPtr(&cow);
}

FFI_ALWAYS_INLINE const VmCowPages* cpp_vm_object_paged_cow_pages(const VmObjectPaged* vmo) {
  return vmo->cow_pages_.get();
}

FFI_ALWAYS_INLINE vm_page_t* cpp_vm_object_paged_debug_get_page(VmObjectPaged* vmo,
                                                                uint64_t offset) {
  return vmo->DebugGetPage(offset);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_zero_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t length) {
  return vmo->ZeroRange(offset, length);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_zero_range_untracked(VmObjectPaged* vmo,
                                                                       uint64_t offset,
                                                                       uint64_t length) {
  return vmo->ZeroRangeUntracked(offset, length);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_resize(VmObjectPaged* vmo, uint64_t size) {
  return vmo->Resize(size);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_unmap_and_call(VmObjectPaged* vmo, uint64_t offset,
                                                          uint64_t len, void (*call_fn)(void* ctx),
                                                          void* call_ctx) {
  Guard<CriticalMutex> vmo_guard{vmo->lock()};
  vmo->ForwardRangeChangeUpdateLocked(offset, len, VmCowPages::RangeChangeOp::Unmap);
  if (call_fn) {
    call_fn(call_ctx);
  }
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_set_user_stream_size(VmObjectPaged* vmo,
                                                                StreamSizeManager* ssm) {
  vmo->SetUserStreamSize(fbl::ImportFromRawPtr(ssm));
}

FFI_ALWAYS_INLINE bool cpp_vm_object_paged_user_stream_size_locked(
    VmObjectPaged* vmo, uint64_t* out_stream_size) TA_NO_THREAD_SAFETY_ANALYSIS {
  auto result = vmo->user_stream_size_locked();
  if (result.has_value()) {
    *out_stream_size = result.value();
    return true;
  }
  return false;
}

FFI_ALWAYS_INLINE bool cpp_vm_object_paged_get_cow_range(const VmObjectPaged* vmo, uint64_t offset,
                                                         uint64_t len,
                                                         ffi::Uninitialized<VmCowRange>* out) {
  auto cow_range = vmo->GetCowRange(offset, len);
  if (cow_range.has_value()) {
    out->Initialize(cow_range.value());
    return true;
  }
  return false;
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_range_change_update_locked(
    VmObjectPaged* vmo, uint64_t offset, uint64_t len,
    VmObject::RangeChangeOp op) TA_NO_THREAD_SAFETY_ANALYSIS {
  vmo->RangeChangeUpdateLocked(VmCowRange(offset, len), op);
}

FFI_ALWAYS_INLINE bool cpp_vm_object_paged_can_dedup_zero_pages_locked(VmObjectPaged* vmo)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return vmo->CanDedupZeroPagesLocked();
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

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_decommit_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len) {
  return vmo->DecommitRange(offset, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_unpin(VmObjectPaged* vmo, uint64_t offset,
                                                 uint64_t len) {
  vmo->Unpin(offset, len);
}

FFI_ALWAYS_INLINE bool cpp_vm_object_paged_debug_is_range_pinned(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len) {
  return vmo->DebugIsRangePinned(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_try_lock_range(VmObjectPaged* vmo,
                                                                 uint64_t offset, uint64_t len) {
  return vmo->TryLockRange(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lock_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             zx_vmo_lock_state_t* lock_state_out) {
  return vmo->LockRange(offset, len, lock_state_out);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_unlock_range(VmObjectPaged* vmo, uint64_t offset,
                                                               uint64_t len) {
  return vmo->UnlockRange(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_read(VmObjectPaged* vmo, void* ptr,
                                                       uint64_t offset, size_t len) {
  return vmo->Read(ptr, offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_write(VmObjectPaged* vmo, const void* ptr,
                                                        uint64_t offset, size_t len) {
  return vmo->Write(ptr, offset, len);
}

zx_status_t cpp_vm_object_paged_read_user(VmObjectPaged* vmo, void* buffer, uint64_t offset,
                                          size_t size, uint8_t options, size_t* out_actual) {
  auto [st, out_actual_bytes] = vmo->ReadUser(make_user_out_ptr(buffer).reinterpret<char>(), offset,
                                              size, static_cast<VmObjectReadWriteOptions>(options));
  *out_actual = out_actual_bytes;
  return st;
}

zx_status_t cpp_vm_object_paged_write_user(VmObjectPaged* vmo, const void* buffer, uint64_t offset,
                                           size_t size, uint8_t options,
                                           void (*on_bytes_transferred)(void* ctx, uint64_t offset,
                                                                        size_t len),
                                           void* on_bytes_transferred_ctx, size_t* out_actual) {
  VmObject::OnWriteBytesTransferredCallback cb;
  if (on_bytes_transferred != nullptr) {
    cb = [on_bytes_transferred, on_bytes_transferred_ctx](uint64_t offset, size_t len) {
      on_bytes_transferred(on_bytes_transferred_ctx, offset, len);
    };
  }
  auto [st, out_actual_bytes] =
      vmo->WriteUser(make_user_in_ptr(buffer).reinterpret<const char>(), offset, size,
                     static_cast<VmObjectReadWriteOptions>(options), cb);
  *out_actual = out_actual_bytes;
  return st;
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lookup(VmObjectPaged* vmo, uint64_t offset,
                                                         uint64_t len, void* ctx,
                                                         cpp_vm_object_lookup_fn callback) {
  return vmo->Lookup(offset, len, [ctx, callback](uint64_t offset, paddr_t pa) {
    return callback(ctx, offset, pa);
  });
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_lookup_contiguous(VmObjectPaged* vmo,
                                                                    uint64_t offset, uint64_t len,
                                                                    paddr_t* out_paddr) {
  return vmo->LookupContiguous(offset, len, out_paddr);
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

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_fail_page_requests(VmObjectPaged* vmo,
                                                                     uint64_t offset, uint64_t len,
                                                                     zx_status_t error_status) {
  return vmo->FailPageRequests(offset, len, error_status);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_dirty_pages(VmObjectPaged* vmo, uint64_t offset,
                                                              uint64_t len) {
  return vmo->DirtyPages(offset, len);
}

zx_status_t cpp_vm_object_paged_enumerate_dirty_ranges(
    VmObjectPaged* vmo, uint64_t offset, uint64_t len, void* ctx,
    cpp_vm_object_dirty_range_fn dirty_range_fn) {
  return vmo->EnumerateDirtyRanges(
      offset, len, [ctx, dirty_range_fn](uint64_t range_offset, uint64_t range_len, bool is_zero) {
        return dirty_range_fn(ctx, range_offset, range_len, is_zero);
      });
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_writeback_begin(VmObjectPaged* vmo,
                                                                  uint64_t offset, uint64_t len,
                                                                  bool is_zero_range) {
  return vmo->WritebackBegin(offset, len, is_zero_range);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_writeback_end(VmObjectPaged* vmo, uint64_t offset,
                                                                uint64_t len) {
  return vmo->WritebackEnd(offset, len);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_hint_range(VmObjectPaged* vmo, uint64_t offset,
                                                             uint64_t len,
                                                             VmObject::EvictionHint hint) {
  return vmo->HintRange(offset, len, hint);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_commit_high_priority_pages(VmObjectPaged* vmo,
                                                                      uint64_t offset,
                                                                      uint64_t len) {
  vmo->CommitHighPriorityPages(offset, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_dump(const VmObjectPaged* vmo, uint32_t depth,
                                                bool verbose) {
  vmo->Dump(depth, verbose);
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_cache_op(VmObjectPaged* vmo, uint64_t offset,
                                                           uint64_t len,
                                                           VmObject::CacheOpType type) {
  return vmo->CacheOp(offset, len, type);
}

FFI_ALWAYS_INLINE zx_status_t
cpp_vm_object_paged_set_mapping_cache_policy(VmObjectPaged* vmo, arch_mmu_flags_t cache_policy) {
  return vmo->SetMappingCachePolicy(cache_policy);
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

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_paged_get_page(VmObjectPaged* vmo, uint64_t offset,
                                                           uint32_t pf_flags,
                                                           MultiPageRequest* page_request,
                                                           vm_page_t** out_page, paddr_t* out_pa) {
  return vmo->GetPage(offset, pf_flags, page_request, out_page, out_pa);
}

FFI_ALWAYS_INLINE VmObject::ChildType cpp_vm_object_paged_child_type(const VmObjectPaged* vmo) {
  return vmo->child_type();
}

FFI_ALWAYS_INLINE uint64_t cpp_vm_object_paged_parent_user_id(const VmObjectPaged* vmo) {
  return vmo->parent_user_id();
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_get_attributed_memory_in_range(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, vm::AttributionCounts* out_counts) {
  *out_counts = vmo->GetAttributedMemoryInRange(offset, len);
}

FFI_ALWAYS_INLINE void cpp_vm_object_paged_get_attributed_memory_in_reference_owner(
    const VmObjectPaged* vmo, vm::AttributionCounts* out_counts) {
  *out_counts = vmo->GetAttributedMemoryInReferenceOwner();
}

}  // extern "C"
