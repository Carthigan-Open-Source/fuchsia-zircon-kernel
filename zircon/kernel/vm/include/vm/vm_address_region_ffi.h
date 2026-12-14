// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_FFI_H_

#include <lib/btree.h>
#include <sys/types.h>
#include <zircon/compiler.h>

#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>
#include <vm/vm_address_region.h>
#include <vm/vm_constants.h>

using VmMappingProtectionRanges = btree::BTree<vaddr_t, arch_mmu_flags_t>;
static_assert(sizeof(VmMappingProtectionRanges) == kVmMappingProtectionRangesSize);
static_assert(alignof(VmMappingProtectionRanges) == kVmMappingProtectionRangesAlign);
using VmMappingProtectionRangesCursor = VmMappingProtectionRanges::const_iterator;
static_assert(sizeof(VmMappingProtectionRangesCursor) == kVmMappingProtectionRangesCursorSize);
static_assert(alignof(VmMappingProtectionRangesCursor) == kVmMappingProtectionRangesCursorAlign);

__BEGIN_CDECLS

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
