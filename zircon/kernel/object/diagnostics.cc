// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/diagnostics.h"

#include <inttypes.h>
#include <stdio.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <pretty/cpp/sizes.h>
#include <vm/vm_object.h>

#include <ktl/enforce.h>

class VmCowPages;
class VmObjectPaged;

static_assert(sizeof(VmObject::ChildType) == sizeof(uint8_t));

extern "C" {
const VmObjectPaged* rust_vm_object_as_paged(const VmObject* vmo);
uint8_t rust_vm_object_paged_is_reference(const VmObjectPaged* vmo);
uint64_t rust_vm_object_paged_parent_user_id(const VmObjectPaged* vmo);
uint8_t rust_vm_object_paged_children_cannot_access_pages(const VmObjectPaged* vmo);
VmObject::ChildType rust_vm_object_paged_child_type(const VmObjectPaged* vmo);
uint8_t rust_vm_object_paged_is_user_pager_backed(const VmObjectPaged* vmo);
uint64_t rust_vm_object_paged_size(const VmObjectPaged* vmo);
void rust_vm_object_paged_get_attributed_memory_in_range(const VmObjectPaged* vmo,
                                                         uint64_t offset_bytes, uint64_t len_bytes,
                                                         VmObject::AttributionCounts* out);
void rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, VmObject::AttributionCounts* out);
// Returns an owned `VmCowPages` reference, which must be passed to
// `rust_vm_cow_pages_debug_dump_tree_from`. That call consumes and releases the reference.
VmCowPages* rust_vm_object_paged_debug_get_cow_pages(const VmObjectPaged* vmo);
void rust_vm_cow_pages_debug_dump_tree_from(VmCowPages* cow);
}

namespace {

using pretty::FormattedBytes;

// Dump memory held on by VMOs that are only referenced by mappings but no VMO handles. Try to find
// pages that lie outside of any mappings, and ideally should have been reclaimed.
void DumpOrphanedMappedVmos(pretty::SizeUnit format_unit) {
  enum types : uint8_t { Root, CowClone, Slice, Reference, NumTypes };
  char type_str[][6] = {"root", "cow", "slice", "ref"};

  // Track orphaned memory vs total memory held by the VMO.
  size_t orphaned[NumTypes] = {0, 0, 0, 0};
  size_t orphaned_total = 0;
  size_t orphaned_private_bytes[NumTypes] = {0, 0, 0, 0};
  size_t orphaned_total_bytes[NumTypes] = {0, 0, 0, 0};

  // Track some additional info about the distribution of VMO types, mapping ranges, etc., that can
  // help inform any heuristics we might use to reclaim the unmapped memory.
  size_t childless[NumTypes] = {0, 0, 0, 0};
  size_t pager[NumTypes] = {0, 0, 0, 0};
  size_t non_zero_lower_bound = 0;

  VmObject::ForEachRef([&](VmObject* vmo) {
    if (const VmObjectPaged* paged = rust_vm_object_as_paged(vmo)) {
      // If the VMO has handles, it will have a dispatcher, which is also the child observer. So
      // check for a null child observer.
      if (vmo->IsMappedByUser() && !vmo->is_child_observer_valid()) {
        // - If this is a reference or slice, then check if the parent is alive, because only then
        // could the reference be the only one keeping the parent's VmCowPages alive. (Note that we
        // do not account for sibling references of the same parent, so there is some duplication
        // here. At the time of writing this, there was no orphaned memory found in references so
        // this was not relevant.)
        // - If not a reference, then we need to make sure no child can see into us. See
        // children_cannot_access_pages() for details on how this is determined.
        const bool is_reference = rust_vm_object_paged_is_reference(paged) != 0;
        bool maybe_has_orphaned_memory =
            is_reference ? rust_vm_object_paged_parent_user_id(paged) == 0
                         : rust_vm_object_paged_children_cannot_access_pages(paged) != 0;
        if (maybe_has_orphaned_memory) {
          orphaned_total++;
          // Find the maximal range in the VMO that is mapped. There can be races and the mapping(s)
          // could go away by the time we query this range. This is fine since we're not aiming to
          // take a snapshot of the system, just an estimate.
          auto range_opt = vmo->GetMaximalMappedRange();
          if (!range_opt.has_value()) {
            return ZX_OK;
          }
          auto range = range_opt.value();
          if (range.first > 0) {
            non_zero_lower_bound++;
          }

          uint8_t type;
          switch (rust_vm_object_paged_child_type(paged)) {
            case VmObject::kNotChild:
              type = Root;
              break;
            case VmObject::kCowClone:
              type = CowClone;
              break;
            case VmObject::kSlice:
              type = Slice;
              break;
            case VmObject::kReference:
              type = Reference;
              break;
          }

          orphaned[type]++;
          if (vmo->num_children() == 0) {
            childless[type]++;
          }
          if (rust_vm_object_paged_is_user_pager_backed(paged) != 0) {
            pager[type]++;
          }

          // How much memory is orphaned below the lower bound of the maximal mapped range.
          VmObject::AttributionCounts lower_bytes{};
          if (is_reference) {
            rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
                paged, 0, range.first, &lower_bytes);
          } else {
            rust_vm_object_paged_get_attributed_memory_in_range(paged, 0, range.first,
                                                                &lower_bytes);
          }
          // How much memory is orphaned above the upper bound of the maximal mapped range.
          VmObject::AttributionCounts upper_bytes{};
          const uint64_t vmo_size = rust_vm_object_paged_size(paged);
          if (is_reference) {
            rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
                paged, range.second, vmo_size, &upper_bytes);
          } else {
            rust_vm_object_paged_get_attributed_memory_in_range(paged, range.second, vmo_size,
                                                                &upper_bytes);
          }
          if (type == Root) {
            DEBUG_ASSERT(lower_bytes.total_private_bytes() == lower_bytes.total_bytes());
            DEBUG_ASSERT(upper_bytes.total_private_bytes() == upper_bytes.total_bytes());
          }
          orphaned_private_bytes[type] +=
              lower_bytes.total_private_bytes() + upper_bytes.total_private_bytes();
          orphaned_total_bytes[type] += lower_bytes.total_bytes() + upper_bytes.total_bytes();
          // If we found any orphaned memory, dump some info about the VMO.
          if (lower_bytes.total_private_bytes() + upper_bytes.total_private_bytes() > 0) {
            char name[ZX_MAX_NAME_LEN];
            vmo->get_name(name);
            FormattedBytes private_str(
                lower_bytes.total_private_bytes() + upper_bytes.total_private_bytes(), format_unit);
            FormattedBytes total_str(lower_bytes.total_bytes() + upper_bytes.total_bytes(),
                                     format_unit);
            FormattedBytes lower_str(lower_bytes.total_private_bytes(), format_unit);
            FormattedBytes upper_str(upper_bytes.total_private_bytes(), format_unit);
            printf(
                "orphaned %s: %s in %u mapping(s) [range: %zu, %zu],"
                " unmapped private %s (total %s) l:%s u:%s\n",
                type_str[type], name, vmo->num_mappings(), range.first, range.second,
                private_str.c_str(), total_str.c_str(), lower_str.c_str(), upper_str.c_str());
          }
        }
      }
    }
    return ZX_OK;
  });

  size_t private_bytes = 0;
  for (auto bytes : orphaned_private_bytes) {
    private_bytes += bytes;
  }
  FormattedBytes private_str(private_bytes, format_unit);
  size_t total_bytes = 0;
  for (auto bytes : orphaned_total_bytes) {
    total_bytes += bytes;
  }
  FormattedBytes total_str(total_bytes, format_unit);
  printf("%zu vmos with mappings only. unmapped private %s (total %s). non-zero lower bound: %zu\n",
         orphaned_total, private_str.c_str(), total_str.c_str(), non_zero_lower_bound);
  printf("DISTRIBUTION\n");
  for (uint8_t type = 0; type < NumTypes; type++) {
    private_str = FormattedBytes(orphaned_private_bytes[type], format_unit);
    total_str = FormattedBytes(orphaned_total_bytes[type], format_unit);
    printf("%s vmos: %zu (pager %zu, childless %zu). private %s, total %s\n", type_str[type],
           orphaned[type], pager[type], childless[type], private_str.c_str(), total_str.c_str());
  }
}

void DumpVmObjectCowTree(zx_koid_t id) {
  VmCowPages* cow_pages = nullptr;
  zx_status_t status = VmObject::ForEach([id, &cow_pages](const VmObject& vmo) {
    if (vmo.user_id() == id) {
      const VmObjectPaged* paged_vmo = rust_vm_object_as_paged(&vmo);
      if (!paged_vmo) {
        printf("vmo %" PRIu64 " is not paged\n", id);
        return ZX_ERR_STOP;
      }
      cow_pages = rust_vm_object_paged_debug_get_cow_pages(paged_vmo);
      if (!cow_pages) {
        printf("vmo %" PRIu64 " is not fully initialized\n", id);
      }
      return ZX_ERR_STOP;
    }
    return ZX_OK;
  });
  if (status == ZX_OK) {
    printf("vmo %" PRIu64 " not found\n", id);
    return;
  }
  if (!cow_pages) {
    return;
  }
  // Consumes the owned reference returned by `rust_vm_object_paged_debug_get_cow_pages`, walks up
  // to the root of the tree, dumps it, and releases the reference.
  rust_vm_cow_pages_debug_dump_tree_from(cow_pages);
}

}  // namespace

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_dump_orphaned_mapped_vmos(char format_unit) {
  DumpOrphanedMappedVmos(static_cast<pretty::SizeUnit>(format_unit));
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_dump_vm_object_cow_tree(zx_koid_t id) { DumpVmObjectCowTree(id); }

}  // extern "C"
