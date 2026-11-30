// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_CONSTANTS_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_CONSTANTS_H_

#include <stddef.h>
#include <zircon/assert.h>
#include <zircon/types.h>

// Size and alignment constants for Rust VM states stored in C++ OpaqueStorage.
// These values must match the exact size and alignment of their corresponding Rust structs,
// which is enforced by static_asserts in both Rust and C++.

// Whether fbl::RefCounted starts at its pre-adopt sentinel and validates adoption. The Rust
// fbl::RefCounted in RegionOrMappingCommon, VmAspace, and VmObject must make the same choice.
constexpr bool kRefCountedAdoptionValidator = ZX_DEBUG_ASSERT_IMPLEMENTED;

// Size and alignment for VmCowPages state stored in C++ OpaqueStorage.
#if WITH_LOCK_DEP
#if EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED
constexpr size_t kVmCowPagesStateSize = 120;
#else
constexpr size_t kVmCowPagesStateSize = 112;
#endif
#else  // !WITH_LOCK_DEP
#if EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED
constexpr size_t kVmCowPagesStateSize = 112;
#else
constexpr size_t kVmCowPagesStateSize = 104;
#endif
#endif  // WITH_LOCK_DEP
constexpr size_t kVmCowPagesStateAlign = 8;

// Size and alignment for VmAddressRegionSubregions stored in Rust.
constexpr size_t kVmAddressRegionSubregionsSize = 8;
constexpr size_t kVmAddressRegionSubregionsAlign = 8;

// Size and alignment for VmAddressRegionSubregionsCursor stored in Rust.
constexpr size_t kVmAddressRegionSubregionsCursorSize = 16;
constexpr size_t kVmAddressRegionSubregionsCursorAlign = 8;

// Size and alignment for VmMappingProtectionRanges stored in Rust.
constexpr size_t kVmMappingProtectionRangesSize = 8;
constexpr size_t kVmMappingProtectionRangesAlign = 8;

// Size and alignment for VmMappingProtectionRangesCursor stored in Rust.
constexpr size_t kVmMappingProtectionRangesCursorSize = 16;
constexpr size_t kVmMappingProtectionRangesCursorAlign = 8;

// Size and alignment for PhysicalPageProvider.
#if WITH_LOCK_DEP
constexpr size_t kPhysicalPageProviderStateSize = 120;
#else
constexpr size_t kPhysicalPageProviderStateSize = 104;
#endif
constexpr size_t kPhysicalPageProviderStateAlign = 8;

// Size and alignment for MultiPageRequest, which is a Rust struct that C++ callers allocate
// (typically on the stack) through an OpaqueStorage-backed shell.
constexpr size_t kMultiPageRequestSize = 248;
constexpr size_t kMultiPageRequestAlign = 8;

// VM Page List Constants
constexpr uint32_t kPmmNodeIndexZeroBits = 3;
constexpr uint32_t kVmPageListTypeBits = 3;
constexpr uint32_t kVmPageListPageType = 0b000;
constexpr uint32_t kVmPageListReferenceType = 0b010;
constexpr uint32_t kVmPageListZeroMarkerType = 0b001;
constexpr uint32_t kVmPageListIntervalType = 0b011;
constexpr uint32_t kVmPageListParentContentType = 0b100;

// Interval sentinel limits
constexpr uint32_t kVmPageListIntervalSentinelBits = 2;
constexpr uint32_t kVmPageListIntervalTypeBits = 2;
constexpr uint32_t kVmPageListIntervalBits =
    kVmPageListTypeBits + kVmPageListIntervalSentinelBits + kVmPageListIntervalTypeBits;

// Fanout of a single VmPageListNode (number of page slots in a node).
constexpr size_t kVmPageListFanOut = 16;

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_CONSTANTS_H_
