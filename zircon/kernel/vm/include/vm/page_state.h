// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_STATE_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_STATE_H_

#include <stdint.h>

// Defines the state of a VM page (`VmPage` in //zircon/kernel/vm/page.rs).
//
// Be sure to keep this enum in sync with `VmPageState` in //zircon/kernel/vm/page_state.rs.
enum class vm_page_state : uint8_t {
  FREE = 0,
  ALLOC,
  OBJECT,
  WIRED,
  HEAP,
  MMU,    // allocated to serve arch-specific mmu purposes
  IOMMU,  // allocated for platform-specific iommu structures
  IPC,
  CACHE,
  SLAB,
  ZRAM,
  FREE_LOANED,

  COUNT_
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_STATE_H_
