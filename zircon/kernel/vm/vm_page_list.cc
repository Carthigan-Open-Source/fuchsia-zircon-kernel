// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_page_list.h"

#include <trace.h>
#include <zircon/types.h>

#include <ktl/memory.h>
#include <ktl/utility.h>
#include <vm/vm.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

struct VmPageOrMarkerSlotAndBool {
  VmPageOrMarker* slot;
  bool is_interval;
};

// Trampolines into the Rust VmPageList implementation. The Rust `VmPageList` has the same layout as
// this class, so `this` is passed through directly. The contracts of these functions are documented
// at their definitions in vm_page_list.rs.
extern "C" {
bool rust_vm_page_list_has_no_page_or_ref(const VmPageList* list);
bool rust_vm_page_list_has_no_page_ref_or_marker(const VmPageList* list);
void rust_vm_page_list_return_empty_slot(VmPageList* list, uint64_t offset);
void rust_vm_page_list_remove_content(VmPageList* list, uint64_t offset, VmPageOrMarker* out);
bool rust_vm_page_list_is_offset_in_interval(const VmPageList* list, uint64_t offset);
VmPageOrMarker* rust_vm_page_list_lookup_or_allocate_internal(VmPageList* list, uint64_t offset);
VmPageOrMarkerSlotAndBool rust_vm_page_list_lookup_or_allocate_check_for_interval(
    VmPageList* list, uint64_t offset, bool split_interval);
VmPageOrMarker* rust_vm_page_list_batch_inserter_lookup_or_allocate(
    VmPageList::BatchInserter* inserter, uint64_t offset);
}  // extern "C"

// Trampolines into the Rust `VmPageListNode` slab allocator. The contracts of these functions are
// documented at their definitions in vm_page_list.rs.
extern "C" {
VmPageListNode* rust_vm_page_list_node_slab_allocate();
void rust_vm_page_list_node_slab_deallocate(VmPageListNode* node);
}  // extern "C"

// Assert the size of the page list node to prevent accidental size changes. The Rust slab sizes its
// slots from the Rust `VmPageListNode` definition, which asserts the same size, and C++ constructs
// nodes into those slots.
static_assert(sizeof(VmPageListNode) == 64);

void VmPageListNodeDeleter::operator()(VmPageListNode* node) {
  ktl::destroy_at(node);
  rust_vm_page_list_node_slab_deallocate(node);
}

VmPlnOwner VmPageListNode::Create() {
  VmPageListNode* node = rust_vm_page_list_node_slab_allocate();
  if (!node) {
    return nullptr;
  }
  ktl::construct_at(node);
  return VmPlnOwner(node);
}

VmPageListNode::~VmPageListNode() { DEBUG_ASSERT(HasNoPageOrRef()); }

VmPageList::VmPageList() { LTRACEF("%p\n", this); }

VmPageList::VmPageList(VmPageList&& other) : list_(ktl::move(other.list_)) {
  LTRACEF("%p\n", this);
}

VmPageList::~VmPageList() {
  LTRACEF("%p\n", this);
  DEBUG_ASSERT(HasNoPageRefOrMarker());
}

VmPageList& VmPageList::operator=(VmPageList&& other) {
  list_ = ktl::move(other.list_);
  return *this;
}

VmPageOrMarker* VmPageList::LookupOrAllocateInternal(uint64_t offset) {
  return rust_vm_page_list_lookup_or_allocate_internal(this, offset);
}

VmPageOrMarker* VmPageList::BatchInserter::LookupOrAllocate(uint64_t offset) {
  return rust_vm_page_list_batch_inserter_lookup_or_allocate(this, offset);
}

void VmPageList::ReturnEmptySlot(uint64_t offset) {
  rust_vm_page_list_return_empty_slot(this, offset);
}

VmPageOrMarker VmPageList::RemoveContent(uint64_t offset) {
  VmPageOrMarker result;
  rust_vm_page_list_remove_content(this, offset, &result);
  return result;
}

bool VmPageList::HasNoPageOrRef() const { return rust_vm_page_list_has_no_page_or_ref(this); }

bool VmPageList::HasNoPageRefOrMarker() const {
  return rust_vm_page_list_has_no_page_ref_or_marker(this);
}

ktl::pair<VmPageOrMarker*, bool> VmPageList::LookupOrAllocateCheckForInterval(uint64_t offset,
                                                                              bool split_interval) {
  auto [slot, is_interval] =
      rust_vm_page_list_lookup_or_allocate_check_for_interval(this, offset, split_interval);
  return {slot, is_interval};
}

bool VmPageList::IsOffsetInInterval(uint64_t offset) const {
  return rust_vm_page_list_is_offset_in_interval(this, offset);
}

// Trampoline into the Rust VmPageSpliceList implementation, which likewise shares the layout of
// the C++ class, so `this` is passed through directly. Its contract is documented at its
// definition in vm_page_list.rs.
extern "C" {
void rust_vm_page_splice_list_destroy(VmPageSpliceList* list);
}  // extern "C"

VmPageSpliceList::~VmPageSpliceList() { rust_vm_page_splice_list_destroy(this); }
