// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_FFI_H_

#include <zircon/compiler.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <vm/vm_address_region.h>

using VmAddressRegionSubregionsCursor = VmAddressRegionSubregions::const_iterator;
static_assert(sizeof(VmAddressRegionSubregionsCursor) == kVmAddressRegionSubregionsCursorSize);
static_assert(alignof(VmAddressRegionSubregionsCursor) == kVmAddressRegionSubregionsCursorAlign);
using VmAddressRegionObserverState = VmAddressRegionObserver::State;

using VmMappingProtectionRangesCursor = VmMappingProtectionRanges::const_iterator;
static_assert(sizeof(VmMappingProtectionRangesCursor) == kVmMappingProtectionRangesCursorSize);
static_assert(alignof(VmMappingProtectionRangesCursor) == kVmMappingProtectionRangesCursorAlign);

__BEGIN_CDECLS

void cpp_vm_address_region_construct_root(ffi::Uninitialized<VmAddressRegion>* slot,
                                          VmAspace* aspace, vaddr_t base, size_t size,
                                          uint32_t vmar_flags);
void cpp_vm_address_region_construct_child(ffi::Uninitialized<VmAddressRegion>* slot,
                                           VmAddressRegion* parent, vaddr_t base, size_t size,
                                           uint32_t vmar_flags, const char* name);
void cpp_vm_address_region_destruct(VmAddressRegion* vmar);
void* cpp_vm_address_region_state(VmAddressRegion* vmar);
void* cpp_vm_address_region_or_mapping_state(VmAddressRegionOrMapping* region_or_mapping);
bool cpp_vm_address_region_or_mapping_lock_is_held(
    const VmAddressRegionOrMapping* region_or_mapping);
bool cpp_vm_address_region_or_mapping_region_lock_is_held(
    const VmAddressRegionOrMapping* region_or_mapping);
VmAddressRegion* cpp_vm_address_region_or_mapping_as_vm_address_region(
    VmAddressRegionOrMapping* region_or_mapping);
VmMapping* cpp_vm_address_region_or_mapping_as_vm_mapping(
    VmAddressRegionOrMapping* region_or_mapping);
VmAddressRegionOrMapping* cpp_vm_address_region_as_vm_address_region_or_mapping(
    VmAddressRegion* vmar);
VmAddressRegionOrMapping* cpp_vm_mapping_as_vm_address_region_or_mapping(VmMapping* mapping);

bool cpp_vm_address_region_subregions_is_empty(const VmAddressRegionSubregions* subregions);
void cpp_vm_address_region_subregions_begin(
    const VmAddressRegionSubregions* subregions,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor);
void cpp_vm_address_region_subregions_upper_bound(
    const VmAddressRegionSubregions* subregions, vaddr_t key,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor);
void cpp_vm_address_region_subregions_find(
    const VmAddressRegionSubregions* subregions, vaddr_t key,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor);
void cpp_vm_address_region_subregions_insert(
    VmAddressRegionSubregions* subregions, vaddr_t key, VmAddressRegionOrMapping* region,
    ffi::Uninitialized<VmAddressRegionSubregionsCursor>* out_cursor);
void cpp_vm_address_region_subregions_update(VmAddressRegionSubregions* subregions,
                                             const VmAddressRegionSubregionsCursor* cursor,
                                             VmAddressRegionOrMapping* region);
void cpp_vm_address_region_subregions_erase(VmAddressRegionSubregions* subregions,
                                            const VmAddressRegionSubregionsCursor* cursor);
size_t cpp_vm_address_region_subregions_calculate_utilization_slow(
    const VmAddressRegionSubregions* subregions);
// TODO(https://fxbug.dev/528405969): Remove cfi_unchecked_callee once cross-language
// CFI between Clang C++ and rustc is supported in the kernel.
zx_status_t cpp_vm_address_region_subregions_walk(
    const VmAddressRegionSubregions* subregions,
    zx_status_t (*subtree)(const VmAddressRegionObserverState* state, void* ctx)
        [[clang::cfi_unchecked_callee]],
    zx_status_t (*leaf)(const VmAddressRegionObserverState* state,
                        const VmAddressRegionSubregionsCursor* first,
                        const VmAddressRegionSubregionsCursor* last, void* ctx)
        [[clang::cfi_unchecked_callee]],
    void* ctx);
bool cpp_vm_address_region_subregions_cursor_is_valid(
    const VmAddressRegionSubregionsCursor* cursor);
const VmAddressRegionOrMapping* cpp_vm_address_region_subregions_cursor_get(
    const VmAddressRegionSubregionsCursor* cursor);
void cpp_vm_address_region_subregions_cursor_next(VmAddressRegionSubregionsCursor* cursor);
void cpp_vm_address_region_subregions_cursor_prev(VmAddressRegionSubregionsCursor* cursor);
bool cpp_vm_address_region_subregions_cursor_eq(const VmAddressRegionSubregionsCursor* cursor,
                                                const VmAddressRegionSubregionsCursor* other);
vaddr_t cpp_vm_address_region_observer_state_min_addr(const VmAddressRegionObserverState* state);
bool cpp_vm_address_region_observer_state_max_gap(const VmAddressRegionObserverState* state,
                                                  ffi::Uninitialized<size_t>* out_max_gap);
vaddr_t cpp_vm_address_region_observer_state_max_addr(const VmAddressRegionObserverState* state);

void cpp_vm_mapping_construct(ffi::Uninitialized<VmMapping>* slot, VmAddressRegion* parent,
                              bool private_clone, vaddr_t base, size_t size, uint32_t vmar_flags,
                              VmObject* vmo, uint64_t vmo_offset, arch_mmu_flags_t arch_mmu_flags,
                              bool mergeable);
void cpp_vm_mapping_construct_with_ranges(ffi::Uninitialized<VmMapping>* slot,
                                          VmAddressRegion* parent, bool private_clone, vaddr_t base,
                                          size_t size, uint32_t vmar_flags, VmObject* vmo,
                                          uint64_t vmo_offset, arch_mmu_flags_t first_mmu_flags,
                                          VmMappingProtectionRanges* ranges, bool mergeable);
void cpp_vm_mapping_destruct(VmMapping* mapping);
void* cpp_vm_mapping_state(VmMapping* mapping);
void cpp_vm_mapping_protection_ranges_construct(
    ffi::Uninitialized<VmMappingProtectionRanges>* ranges);
void cpp_vm_mapping_protection_ranges_destroy(VmMappingProtectionRanges* ranges);
bool cpp_vm_mapping_protection_ranges_is_empty(const VmMappingProtectionRanges* ranges);
void cpp_vm_mapping_protection_ranges_clear(VmMappingProtectionRanges* ranges);
void cpp_vm_mapping_protection_ranges_move_assign(VmMappingProtectionRanges* ranges,
                                                  VmMappingProtectionRanges* other);
void cpp_vm_mapping_protection_ranges_begin(
    const VmMappingProtectionRanges* ranges,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_end(
    const VmMappingProtectionRanges* ranges,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_upper_bound(
    const VmMappingProtectionRanges* ranges, vaddr_t key,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_lower_bound(
    const VmMappingProtectionRanges* ranges, vaddr_t key,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_find(
    const VmMappingProtectionRanges* ranges, vaddr_t key,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_insert(
    VmMappingProtectionRanges* ranges, vaddr_t key, arch_mmu_flags_t flags,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_insert_hint(
    VmMappingProtectionRanges* ranges, const VmMappingProtectionRangesCursor* hint, vaddr_t key,
    arch_mmu_flags_t flags, ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
void cpp_vm_mapping_protection_ranges_update(VmMappingProtectionRanges* ranges,
                                             const VmMappingProtectionRangesCursor* cursor,
                                             arch_mmu_flags_t flags);
void cpp_vm_mapping_protection_ranges_erase(
    VmMappingProtectionRanges* ranges, const VmMappingProtectionRangesCursor* cursor,
    ffi::Uninitialized<VmMappingProtectionRangesCursor>* out_cursor);
bool cpp_vm_mapping_protection_ranges_cursor_is_valid(
    const VmMappingProtectionRangesCursor* cursor);
void cpp_vm_mapping_protection_ranges_cursor_get(const VmMappingProtectionRangesCursor* cursor,
                                                 vaddr_t* out_key, arch_mmu_flags_t* out_flags);
void cpp_vm_mapping_protection_ranges_cursor_next(VmMappingProtectionRangesCursor* cursor);
void cpp_vm_mapping_protection_ranges_cursor_prev(VmMappingProtectionRangesCursor* cursor);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_FFI_H_
