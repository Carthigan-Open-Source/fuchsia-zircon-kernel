// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_ffi.h"

#include <stdint.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <ktl/memory.h>
#include <ktl/type_traits.h>

#include "vm/vm_address_region.h"
#include "vm/vm_object.h"

static_assert(ktl::is_trivially_copy_constructible_v<VmObjectMappingTreeCursor>);
static_assert(ktl::is_trivially_move_constructible_v<VmObjectMappingTreeCursor>);
static_assert(ktl::is_trivially_copy_assignable_v<VmObjectMappingTreeCursor>);
static_assert(ktl::is_trivially_move_assignable_v<VmObjectMappingTreeCursor>);
static_assert(ktl::is_trivially_destructible_v<VmObjectMappingTreeCursor>);
static_assert(sizeof(ffi::Uninitialized<VmObjectMappingTreeCursor>) ==
              sizeof(VmObjectMappingTreeCursor));
static_assert(alignof(ffi::Uninitialized<VmObjectMappingTreeCursor>) ==
              alignof(VmObjectMappingTreeCursor));
static_assert(sizeof(ffi::Uninitialized<VmObjectMappingTree>) == sizeof(VmObjectMappingTree));
static_assert(alignof(ffi::Uninitialized<VmObjectMappingTree>) == alignof(VmObjectMappingTree));

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void* cpp_vm_object_child_list_lock() {
  return static_cast<Lock<CriticalMutex>*>(VmObject::ChildListLock::Get());
}

FFI_ALWAYS_INLINE void cpp_vm_object_child_observer_on_zero_child(VmObjectChildObserver* observer) {
  observer->OnZeroChild();
}

FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_construct(
    ffi::Uninitialized<VmObjectMappingTree>* tree) {
  tree->Initialize();
}

FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_destroy(VmObjectMappingTree* tree) {
  ktl::destroy_at(tree);
}

FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_insert(VmObjectMappingTree* tree,
                                                         uint64_t object_offset,
                                                         VmMapping* mapping) {
  return tree->insert({.object_offset = object_offset, .mapping = mapping}, mapping).IsValid();
}

FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_erase(VmObjectMappingTree* tree,
                                                        uint64_t object_offset,
                                                        const VmMapping* mapping) {
  // `MappingKey` stores `VmMapping*` solely as an address tiebreaker for key comparison and never
  // dereferences it.
  auto it =
      tree->find({.object_offset = object_offset, .mapping = const_cast<VmMapping*>(mapping)});
  if (!it) {
    return false;
  }
  tree->erase(it);
  return true;
}

FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_begin(
    const VmObjectMappingTree* tree, ffi::Uninitialized<VmObjectMappingTreeCursor>* out_cursor) {
  out_cursor->Initialize(tree->begin());
}

FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_mapping_tree_walk(
    const VmObjectMappingTree* tree,
    zx_status_t (*subtree)(const VmMappingObserverState* state, void* ctx)
        [[clang::cfi_unchecked_callee]],
    zx_status_t (*leaf)(const VmMappingObserverState* state, const VmObjectMappingTreeCursor* first,
                        const VmObjectMappingTreeCursor* last, void* ctx)
        [[clang::cfi_unchecked_callee]],
    void* ctx) {
  return tree->walk(
      [subtree, ctx](const VmMappingObserverState& state) { return subtree(&state, ctx); },
      [leaf, ctx](const VmMappingObserverState& state, VmObjectMappingTreeCursor first,
                  VmObjectMappingTreeCursor last) { return leaf(&state, &first, &last, ctx); });
}

FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_cursor_is_valid(
    const VmObjectMappingTreeCursor* cursor) {
  return cursor->IsValid();
}

FFI_ALWAYS_INLINE const VmMapping* cpp_vm_object_mapping_tree_cursor_get(
    const VmObjectMappingTreeCursor* cursor) {
  const VmMapping* mapping = (**cursor).second;
  __builtin_assume(mapping != nullptr);
  return mapping;
}

FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_cursor_next(VmObjectMappingTreeCursor* cursor) {
  ++*cursor;
}

FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_cursor_eq(
    const VmObjectMappingTreeCursor* cursor, const VmObjectMappingTreeCursor* other) {
  return *cursor == *other;
}

}  // extern "C"
