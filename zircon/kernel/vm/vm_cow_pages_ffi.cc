// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_cow_pages_ffi.h"

#include <zircon/compiler.h>
#include <zircon/types.h>

#include <fbl/alloc_checker.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>

#include "vm/vm_cow_pages.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void* cpp_vm_cow_pages_get_ref_counted(const VmCowPages* cow) {
  return const_cast<fbl::RefCountedUpgradeable<VmCowPages>*>(
      static_cast<const fbl::RefCountedUpgradeable<VmCowPages>*>(cow));
}

// TODO(https://fxbug.dev/531878739): Remove once VmCowPages creation is ported to Rust.
FFI_ALWAYS_INLINE VmCowPages* cpp_vm_cow_pages_create(uint32_t options, uint32_t pmm_alloc_flags,
                                                      uint64_t size, uint64_t lock_order) {
  fbl::AllocChecker ac;
  auto cow = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(static_cast<VmCowPagesOptions>(options),
                                                            pmm_alloc_flags, size, nullptr, nullptr,
                                                            lock_order));
  if (!ac.check()) {
    return nullptr;
  }
  return fbl::ExportToRawPtr(&cow);
}

FFI_ALWAYS_INLINE void cpp_vm_cow_pages_free(VmCowPages* cow) { delete cow; }

FFI_ALWAYS_INLINE bool cpp_vm_cow_pages_lock_is_held(const VmCowPages* cow) {
  return cow->lock_ref().lock().IsHeld();
}

FFI_ALWAYS_INLINE DiscardableVmoTracker* cpp_vm_cow_pages_discardable_tracker(
    const VmCowPages* cow) {
  return cow->discardable_tracker_.get();
}

FFI_ALWAYS_INLINE void* cpp_vm_cow_pages_get_lock(const VmCowPages* cow) { return cow->lock(); }

FFI_ALWAYS_INLINE zx_status_t cpp_vm_cow_pages_call_descendant_fn(void* visit_fn, VmCowPages* cow,
                                                                  uint32_t depth) {
  return (*static_cast<VmCowPages::DebugForEachDescendantFunction*>(visit_fn))(cow, depth);
}

FFI_ALWAYS_INLINE VmCowPages* cpp_vm_cow_pages_upgrade_from_raw(VmCowPages* cow) {
  if (!cow->AddRefMaybeInDestructor()) {
    return nullptr;
  }
  return cow;
}

FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_cow_pages_get_paged_backlink_locked(const VmCowPages* cow)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return cow->get_paged_backlink_locked();
}

FFI_ALWAYS_INLINE void cpp_vm_cow_pages_set_paged_backlink_locked(
    VmCowPages* cow, VmObjectPaged* ref) TA_NO_THREAD_SAFETY_ANALYSIS {
  cow->set_paged_backlink_locked(ref);
}

FFI_ALWAYS_INLINE void* cpp_vm_cow_pages_state(VmCowPages* cow) { return &cow->opaque_storage_; }

}  // extern "C"
