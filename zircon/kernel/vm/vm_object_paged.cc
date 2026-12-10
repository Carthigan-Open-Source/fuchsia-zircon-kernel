// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object_paged.h"

#include <assert.h>
#include <trace.h>
#include <zircon/types.h>

#include <ktl/utility.h>
#include <vm/vm_cow_pages.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

extern "C" {
void rust_vm_object_paged_destroy(VmObjectPaged* vmo);
void rust_vm_object_paged_get_attributed_memory_in_range(const VmObjectPaged* vmo,
                                                         uint64_t offset_bytes, uint64_t len_bytes,
                                                         VmObject::AttributionCounts* out);
void rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, VmObject::AttributionCounts* out);
}

VmObjectPaged::VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages, VmCowRange range)
    : VmObject(options | VmObject::kPaged), cow_pages_(ktl::move(cow_pages)), cow_range_(range) {
  LTRACEF("%p\n", this);
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  static_assert(offsetof(VmObjectPaged, canary_) == offsetof(VmObject, canary_),
                "VmObject base subobject must be at offset 0 of VmObjectPaged");
#pragma GCC diagnostic pop
  rust_vm_object_expose_provenance(this);
}

VmObjectPaged::VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages)
    : VmObjectPaged(options, ktl::move(cow_pages), VmCowRange(0, UINT64_MAX)) {}

VmObjectPaged::~VmObjectPaged() { rust_vm_object_paged_destroy(this); }

VmObject::AttributionCounts VmObjectPaged::GetAttributedMemoryInRange(uint64_t offset_bytes,
                                                                      uint64_t len_bytes) const {
  AttributionCounts counts{};
  rust_vm_object_paged_get_attributed_memory_in_range(this, offset_bytes, len_bytes, &counts);
  return counts;
}

VmObject::AttributionCounts VmObjectPaged::GetAttributedMemoryRangeInReferenceOwner(
    uint64_t offset, uint64_t len) const {
  AttributionCounts counts{};
  rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(this, offset, len, &counts);
  return counts;
}
