// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_address_region_ffi.h"

#include <stddef.h>
#include <zircon/types.h>

#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <ktl/optional.h>
#include <ktl/type_traits.h>
#include <vm/vm_address_region.h>

static_assert(ktl::is_trivially_copy_constructible_v<VmAddressRegionSubregionsCursor>);
static_assert(ktl::is_trivially_move_constructible_v<VmAddressRegionSubregionsCursor>);
static_assert(ktl::is_trivially_copy_assignable_v<VmAddressRegionSubregionsCursor>);
static_assert(ktl::is_trivially_move_assignable_v<VmAddressRegionSubregionsCursor>);
static_assert(ktl::is_trivially_destructible_v<VmAddressRegionSubregionsCursor>);
static_assert(sizeof(ffi::Uninitialized<VmAddressRegionSubregionsCursor>) ==
              sizeof(VmAddressRegionSubregionsCursor));
static_assert(alignof(ffi::Uninitialized<VmAddressRegionSubregionsCursor>) ==
              alignof(VmAddressRegionSubregionsCursor));

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {
FFI_ALWAYS_INLINE void cpp_vm_address_region_construct(ffi::Uninitialized<VmAddressRegion>* slot,
                                                       vaddr_t base, size_t size,
                                                       uint32_t vmar_flags, VmAspace* aspace,
                                                       VmAddressRegion* parent, const char* name,
                                                       size_t name_len) {
  slot->Initialize(base, size, vmar_flags, aspace, parent, name, name_len);
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_destruct(VmAddressRegion* vmar) {
  vmar->~VmAddressRegion();
}
FFI_ALWAYS_INLINE void* cpp_vm_address_region_state(VmAddressRegion* vmar) {
  return &vmar->opaque_storage_;
}
FFI_ALWAYS_INLINE void* cpp_vm_address_region_or_mapping_state(
    VmAddressRegionOrMapping* region_or_mapping) {
  return &region_or_mapping->opaque_storage_;
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_or_mapping_lock_is_held(
    const VmAddressRegionOrMapping* region_or_mapping) {
  return region_or_mapping->lock_ref().lock().IsHeld();
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_or_mapping_region_lock_is_held(
    const VmAddressRegionOrMapping* region_or_mapping) {
  return region_or_mapping->region_lock_ref().lock().IsHeld();
}
FFI_ALWAYS_INLINE VmAddressRegion* cpp_vm_address_region_or_mapping_as_vm_address_region(
    VmAddressRegionOrMapping* region_or_mapping) {
  return static_cast<VmAddressRegion*>(region_or_mapping);
}
FFI_ALWAYS_INLINE VmMapping* cpp_vm_address_region_or_mapping_as_vm_mapping(
    VmAddressRegionOrMapping* region_or_mapping) {
  return static_cast<VmMapping*>(region_or_mapping);
}
FFI_ALWAYS_INLINE VmAddressRegionOrMapping* cpp_vm_address_region_as_vm_address_region_or_mapping(
    VmAddressRegion* vmar) {
  return static_cast<VmAddressRegionOrMapping*>(vmar);
}
FFI_ALWAYS_INLINE VmAddressRegionOrMapping* cpp_vm_mapping_as_vm_address_region_or_mapping(
    VmMapping* mapping) {
  return static_cast<VmAddressRegionOrMapping*>(mapping);
}
FFI_ALWAYS_INLINE VmAddressRegionSubregions* cpp_vm_address_region_subregions(VmAddressRegion* vmar)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return &vmar->subregions_;
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_subregions_is_empty(
    const VmAddressRegionSubregions* subregions) {
  return subregions->is_empty();
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_begin(
    const VmAddressRegionSubregions* subregions,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor) {
  out_cursor->Initialize(subregions->begin());
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_upper_bound(
    const VmAddressRegionSubregions* subregions, vaddr_t key,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor) {
  out_cursor->Initialize(subregions->upper_bound(key));
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_find(
    const VmAddressRegionSubregions* subregions, vaddr_t key,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor) {
  out_cursor->Initialize(subregions->find(key));
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_insert(
    VmAddressRegionSubregions* subregions, vaddr_t key, VmAddressRegionOrMapping* region,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor) {
  out_cursor->Initialize(
      VmAddressRegionSubregionsCursor(subregions->insert(key, fbl::RefPtr(region))));
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_update(
    VmAddressRegionSubregions* subregions, const VmAddressRegionSubregionsCursor* cursor,
    VmAddressRegionOrMapping* region) {
  subregions->update(VmAddressRegionSubregions::iterator(*cursor), fbl::RefPtr(region));
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_erase(
    VmAddressRegionSubregions* subregions, const VmAddressRegionSubregionsCursor* cursor) {
  subregions->erase(VmAddressRegionSubregions::iterator(*cursor));
}
FFI_ALWAYS_INLINE size_t cpp_vm_address_region_subregions_calculate_utilization_slow(
    const VmAddressRegionSubregions* subregions) {
  return subregions->calculate_utilization_slow().stored_values;
}
FFI_ALWAYS_INLINE zx_status_t cpp_vm_address_region_subregions_walk(
    const VmAddressRegionSubregions* subregions,
    zx_status_t (*subtree)(const VmAddressRegionObserverState* state, void* ctx)
        [[clang::cfi_unchecked_callee]],
    zx_status_t (*leaf)(const VmAddressRegionObserverState* state,
                        const VmAddressRegionSubregionsCursor* first,
                        const VmAddressRegionSubregionsCursor* last, void* ctx)
        [[clang::cfi_unchecked_callee]],
    void* ctx) {
  return subregions->walk(
      [subtree, ctx](const VmAddressRegionObserverState& state) { return subtree(&state, ctx); },
      [leaf, ctx](const VmAddressRegionObserverState& state, VmAddressRegionSubregionsCursor first,
                  VmAddressRegionSubregionsCursor last) {
        return leaf(&state, &first, &last, ctx);
      });
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_subregions_cursor_is_valid(
    const VmAddressRegionSubregionsCursor* cursor) {
  return cursor->IsValid();
}
FFI_ALWAYS_INLINE const VmAddressRegionOrMapping* cpp_vm_address_region_subregions_cursor_get(
    const VmAddressRegionSubregionsCursor* cursor) {
  const VmAddressRegionOrMapping* region = (**cursor).second;
  __builtin_assume(region != nullptr);
  return static_cast<const VmAddressRegionOrMapping*>(
      __builtin_assume_aligned(region, alignof(VmAddressRegionOrMapping)));
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_cursor_next(
    VmAddressRegionSubregionsCursor* cursor) {
  ++*cursor;
}
FFI_ALWAYS_INLINE void cpp_vm_address_region_subregions_cursor_prev(
    VmAddressRegionSubregionsCursor* cursor) {
  --*cursor;
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_subregions_cursor_eq(
    const VmAddressRegionSubregionsCursor* cursor, const VmAddressRegionSubregionsCursor* other) {
  return *cursor == *other;
}
FFI_ALWAYS_INLINE vaddr_t
cpp_vm_address_region_observer_state_min_addr(const VmAddressRegionObserverState* state) {
  return state->min_addr();
}
FFI_ALWAYS_INLINE bool cpp_vm_address_region_observer_state_max_gap(
    const VmAddressRegionObserverState* state, ffi::Uninitialized<size_t>* out_max_gap) {
  ktl::optional<size_t> gap = state->max_gap();
  if (!gap) {
    return false;
  }
  out_max_gap->Initialize(*gap);
  return true;
}
FFI_ALWAYS_INLINE vaddr_t
cpp_vm_address_region_observer_state_max_addr(const VmAddressRegionObserverState* state) {
  return state->max_addr;
}
}  // extern "C"
