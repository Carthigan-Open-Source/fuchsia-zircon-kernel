// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object.h"

#include <zircon/types.h>

#include <ktl/optional.h>
#include <ktl/utility.h>

#include <ktl/enforce.h>

extern "C" {
void rust_vm_object_add_to_global_list(VmObject* vmo);
void rust_vm_object_recycle(VmObject* vmo);
bool rust_vm_object_is_child_observer_valid(const VmObject* vmo);
void rust_vm_object_get_name(const VmObject* vmo, char (*out_name)[ZX_MAX_NAME_LEN]);
void rust_vm_object_get_name_locked(const VmObject* vmo, char (*out_name)[ZX_MAX_NAME_LEN]);
void rust_vm_object_copy_name_locked(VmObject* dst, const VmObject* src);
uint64_t rust_vm_object_user_id(const VmObject* vmo);
uint32_t rust_vm_object_debug_lookup_depth(const VmObject* vmo);
arch_mmu_flags_t rust_vm_object_get_mapping_cache_policy_locked(const VmObject* vmo);
uint32_t rust_vm_object_num_mappings(const VmObject* vmo);
bool rust_vm_object_is_mapped_by_user(const VmObject* vmo);
uint32_t rust_vm_object_share_count(const VmObject* vmo);
bool rust_vm_object_add_child_locked(VmObject* vmo, VmObject* child);
uint32_t rust_vm_object_num_children(const VmObject* vmo);
bool rust_vm_object_get_maximal_mapped_range(const VmObject* vmo, uint64_t* out_min,
                                             uint64_t* out_max);
}

// The final strong refcount of this VMO has reached zero in blockable thread context (and in
// drain-safe context if no DeferredDeleteScope is active), with `delete_node_` unqueued and full
// enclosing allocation provenance exposed: forward to `rust_vm_object_recycle` (`<VmObject as
// Recyclable>::recycle`), which checks the canary and enqueues `this` onto the current thread's
// deferred deletion queue.
void VmObject::fbl_recycle() { rust_vm_object_recycle(this); }

uint32_t VmObject::DebugLookupDepth() const { return rust_vm_object_debug_lookup_depth(this); }

void VmObject::AddToGlobalList() { rust_vm_object_add_to_global_list(this); }

void VmObject::get_name(char (&out_name)[ZX_MAX_NAME_LEN]) const {
  rust_vm_object_get_name(this, &out_name);
}

void VmObject::get_name_locked(char (&out_name)[ZX_MAX_NAME_LEN]) const {
  rust_vm_object_get_name_locked(this, &out_name);
}

void VmObject::CopyNameLocked(const VmObject* src) { rust_vm_object_copy_name_locked(this, src); }

uint64_t VmObject::user_id() const { return rust_vm_object_user_id(this); }

arch_mmu_flags_t VmObject::GetMappingCachePolicyLocked() const {
  return rust_vm_object_get_mapping_cache_policy_locked(this);
}

uint32_t VmObject::num_mappings() const { return rust_vm_object_num_mappings(this); }

bool VmObject::IsMappedByUser() const { return rust_vm_object_is_mapped_by_user(this); }

uint32_t VmObject::share_count() const { return rust_vm_object_share_count(this); }

bool VmObject::is_child_observer_valid() const {
  return rust_vm_object_is_child_observer_valid(this);
}

bool VmObject::AddChildLocked(VmObject* child) {
  return rust_vm_object_add_child_locked(this, child);
}

uint32_t VmObject::num_children() const { return rust_vm_object_num_children(this); }

ktl::optional<ktl::pair<uint64_t, uint64_t>> VmObject::GetMaximalMappedRange() const {
  uint64_t min_mapped = 0;
  uint64_t max_mapped = 0;
  if (!rust_vm_object_get_maximal_mapped_range(this, &min_mapped, &max_mapped)) {
    return ktl::nullopt;
  }
  return ktl::pair(min_mapped, max_mapped);
}
