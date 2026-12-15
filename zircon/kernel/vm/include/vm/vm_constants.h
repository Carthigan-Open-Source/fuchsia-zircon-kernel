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

// Whether fbl::RefCounted starts at its pre-adopt sentinel and validates adoption. The Rust
// fbl::RefCounted in RegionOrMappingCommon, VmAspace, and VmObject must make the same choice.
constexpr bool kRefCountedAdoptionValidator = ZX_DEBUG_ASSERT_IMPLEMENTED;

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
