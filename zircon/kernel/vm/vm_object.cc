// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object.h"

#include <assert.h>
#include <trace.h>
#include <zircon/types.h>

#include <fbl/ref_ptr.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <ktl/optional.h>
#include <ktl/utility.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

extern "C" {
void rust_vm_deferred_deleter_init(VmDeferredDeleter* deleter);
void rust_vm_deferred_deleter_destroy(VmDeferredDeleter* deleter);
void rust_vm_deferred_deleter_do_deferred_delete(VmObject* vmo);
void rust_vm_object_global_list_node_init(VmObject* vmo);
void rust_vm_object_global_list_node_destroy(VmObject* vmo);
void rust_vm_object_add_to_global_list(VmObject* vmo);
void rust_vm_object_remove_from_global_list(VmObject* vmo);

void rust_vm_object_recycle(VmObject* vmo);
Lock<CriticalMutex>* rust_vm_object_lock(const VmObject* vmo);
uint64_t rust_vm_object_size(const VmObject* vmo);
void rust_vm_object_get_attributed_memory(const VmObject* vmo, VmObject::AttributionCounts* out);
zx_status_t rust_vm_object_read(VmObject* vmo, void* ptr, uint64_t offset, size_t len);
zx_status_t rust_vm_object_write(VmObject* vmo, const void* ptr, uint64_t offset, size_t len);
bool rust_vm_object_is_child_observer_valid(const VmObject* vmo);
void rust_vm_object_get_name(const VmObject* vmo, char* out_name, size_t len);
void rust_vm_object_get_name_locked(const VmObject* vmo, char* out_name, size_t len);
void rust_vm_object_copy_name_locked(VmObject* dst, const VmObject* src);
uint64_t rust_vm_object_user_id(const VmObject* vmo);
uint64_t rust_vm_object_parent_user_id(const VmObject* vmo);
uint32_t rust_vm_object_debug_lookup_depth(const VmObject* vmo);
arch_mmu_flags_t rust_vm_object_get_mapping_cache_policy_locked(const VmObject* vmo);
VmObject::ChildType rust_vm_object_child_type(const VmObject* vmo);
uint32_t rust_vm_object_num_mappings(const VmObject* vmo);
uint32_t rust_vm_object_num_mappings_locked(const VmObject* vmo);
bool rust_vm_object_is_mapped_by_user(const VmObject* vmo);
uint32_t rust_vm_object_share_count(const VmObject* vmo);
bool rust_vm_object_add_child_locked(VmObject* vmo, VmObject* child);
bool rust_vm_object_drop_child_and_check_empty_locked(VmObject* vmo, VmObject* child);
void rust_vm_object_notify_zero_children(VmObject* vmo);
void rust_vm_object_drop_child_locked(VmObject* vmo, VmObject* c);
uint32_t rust_vm_object_num_children(const VmObject* vmo);
bool rust_vm_object_get_maximal_mapped_range(const VmObject* vmo, uint64_t* out_min,
                                             uint64_t* out_max);
void rust_vm_object_range_change_update_mappings_locked(VmObject* vmo, uint64_t offset,
                                                        uint64_t len, int op);
void rust_vm_object_cache_op_phys(paddr_t pa, uint64_t length, int op, void* cm);
}

VmDeferredDeleter::VmDeferredDeleter() { rust_vm_deferred_deleter_init(this); }

VmDeferredDeleter::~VmDeferredDeleter() { rust_vm_deferred_deleter_destroy(this); }

void VmDeferredDeleter::DoDeferredDelete(fbl::RefPtr<VmObject> vmo) {
  rust_vm_deferred_deleter_do_deferred_delete(fbl::ExportToRawPtr(&vmo));
}

VmObject::VmObject(uint32_t options) : options_(options) {
  LTRACEF("%p\n", this);
  rust_vm_object_global_list_node_init(this);
}

VmObject::~VmObject() {
  canary_.Assert();
  LTRACEF("%p\n", this);

  DEBUG_ASSERT(mapping_list_.is_empty());
  DEBUG_ASSERT(children_list_.is_empty());
  // Asserts `!in_container()` via `DoublyLinkedListNode::drop` without re-acquiring
  // `AllVmosList::lock`.
  rust_vm_object_global_list_node_destroy(this);
}

void VmObject::fbl_recycle() { rust_vm_object_recycle(this); }

Lock<CriticalMutex>* VmObject::lock() const { return rust_vm_object_lock(this); }

uint64_t VmObject::size() const { return rust_vm_object_size(this); }

VmObject::AttributionCounts VmObject::GetAttributedMemory() const {
  AttributionCounts counts{};
  rust_vm_object_get_attributed_memory(this, &counts);
  return counts;
}

zx_status_t VmObject::Read(void* ptr, uint64_t offset, size_t len) {
  return rust_vm_object_read(this, ptr, offset, len);
}

zx_status_t VmObject::Write(const void* ptr, uint64_t offset, size_t len) {
  return rust_vm_object_write(this, ptr, offset, len);
}

uint64_t VmObject::parent_user_id() const { return rust_vm_object_parent_user_id(this); }

uint32_t VmObject::DebugLookupDepth() const { return rust_vm_object_debug_lookup_depth(this); }

VmObject::ChildType VmObject::child_type() const { return rust_vm_object_child_type(this); }

void VmObject::AddToGlobalList() { rust_vm_object_add_to_global_list(this); }

void VmObject::RemoveFromGlobalList() { rust_vm_object_remove_from_global_list(this); }

void VmObject::get_name(char* out_name, size_t len) const {
  rust_vm_object_get_name(this, out_name, len);
}

void VmObject::get_name_locked(char* out_name, size_t len) const {
  rust_vm_object_get_name_locked(this, out_name, len);
}

void VmObject::CopyNameLocked(const VmObject* src) { rust_vm_object_copy_name_locked(this, src); }

uint64_t VmObject::user_id() const { return rust_vm_object_user_id(this); }

arch_mmu_flags_t VmObject::GetMappingCachePolicyLocked() const {
  return rust_vm_object_get_mapping_cache_policy_locked(this);
}

uint32_t VmObject::num_mappings() const { return rust_vm_object_num_mappings(this); }

uint32_t VmObject::num_mappings_locked() const { return rust_vm_object_num_mappings_locked(this); }

bool VmObject::IsMappedByUser() const { return rust_vm_object_is_mapped_by_user(this); }

uint32_t VmObject::share_count() const { return rust_vm_object_share_count(this); }

bool VmObject::is_child_observer_valid() const {
  return rust_vm_object_is_child_observer_valid(this);
}

bool VmObject::AddChildLocked(VmObject* child) {
  return rust_vm_object_add_child_locked(this, child);
}

void VmObject::DropChildLocked(VmObject* c) { rust_vm_object_drop_child_locked(this, c); }

void VmObject::RemoveChild(VmObject* child, Guard<CriticalMutex>::Adoptable adopt) {
  bool zero_children = false;
  {
    Guard<CriticalMutex> guard{AdoptLock, ChildListLock::Get(), ktl::move(adopt)};
    zero_children = rust_vm_object_drop_child_and_check_empty_locked(this, child);
  }
  if (zero_children) {
    rust_vm_object_notify_zero_children(this);
  }
}

uint32_t VmObject::num_children() const { return rust_vm_object_num_children(this); }

// static
void VmObject::CacheOpPhys(paddr_t pa, uint64_t length, CacheOpType op,
                           ArchVmICacheConsistencyManager& cm) {
  rust_vm_object_cache_op_phys(pa, length, static_cast<int>(op), cm.rust_state());
}

ktl::optional<ktl::pair<uint64_t, uint64_t>> VmObject::GetMaximalMappedRange() const {
  uint64_t min_mapped = 0;
  uint64_t max_mapped = 0;
  if (!rust_vm_object_get_maximal_mapped_range(this, &min_mapped, &max_mapped)) {
    return ktl::nullopt;
  }
  return ktl::pair(min_mapped, max_mapped);
}

void VmObject::RangeChangeUpdateMappingsLocked(uint64_t offset, uint64_t len, RangeChangeOp op) {
  rust_vm_object_range_change_update_mappings_locked(this, offset, len, static_cast<int>(op));
}
