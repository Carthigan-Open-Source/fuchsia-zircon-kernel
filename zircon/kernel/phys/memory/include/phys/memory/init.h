// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_INIT_H_
#define ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_INIT_H_

#include <lib/memalloc/range.h>

#include <ktl/span.h>

// Defined in <phys/address-space/address-space.h>.
class AddressSpace;

// Performs the protocol-agnostic core of physical memory and address space
// bring-up from discovered memory and special ranges:
// * Page-aligns `special_ranges` in place to `AddressSpace::kPageSize`;
// * Initializes `Allocation::GetPool()` (with early-boot cache synchronization
//   when `aspace` is provided), applies `kernel.memory-limit-mb`, and logs the
//   resulting memory ranges;
// * When `aspace` is non-null, sets up the identity-mapped address space via
//   `ArchSetUpAddressSpace()`.
void InitMemoryFromRanges(ktl::span<memalloc::Range> ranges,
                          ktl::span<memalloc::Range> special_ranges,
                          AddressSpace* aspace = nullptr);

#endif  // ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_INIT_H_
