// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object_paged.h"

#include <zircon/types.h>

#include <ktl/enforce.h>

extern "C" {
void rust_vm_object_paged_get_attributed_memory_in_range(const VmObjectPaged* vmo,
                                                         uint64_t offset_bytes, uint64_t len_bytes,
                                                         VmObject::AttributionCounts* out);
void rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, VmObject::AttributionCounts* out);
}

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
