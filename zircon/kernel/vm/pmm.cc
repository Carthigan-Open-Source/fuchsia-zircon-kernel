// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/pmm.h"

#include <lib/ktrace.h>

#include <lk/init.h>
#include <vm/compression.h>
#include <vm/pmm_node.h>
#include <vm/vm.h>

#include <ktl/enforce.h>

// The (currently) one and only pmm node
Pmm::NodeStorage Pmm::node_;

void Pmm::InitHook(uint level) {
  PmmNode& node = node_.Initialize();
  // Rust accesses node_ directly as a PmmNode, so double check it is at the start of the storage.
  DEBUG_ASSERT(reinterpret_cast<uintptr_t>(&node) == reinterpret_cast<uintptr_t>(&node_));
}

// The earliest use of the PmmNode is by platform_early_init(), which initializes the PMM checker
// and then the PMM itself, so construct the PmmNode just before that.
LK_INIT_HOOK(pmm_node, Pmm::InitHook, LK_INIT_LEVEL_PLATFORM_EARLY - 1)

zx_status_t pmm_alloc_page(uint alloc_flags, vm_page_t** page) {
  VM_KTRACE_DURATION(3, "pmm_alloc_page", ("count", 1), ("alloc_flags", alloc_flags));
  zx::result<vm_page_t*> result = Pmm::Node().AllocPage(alloc_flags);
  if (result.is_ok()) {
    *page = result.value();
  }
  return result.status_value();
}

zx_status_t pmm_alloc_page(uint alloc_flags, vm_page_t** page, paddr_t* pa) {
  VM_KTRACE_DURATION(3, "pmm_alloc_page", ("count", 1), ("alloc_flags", alloc_flags));
  zx::result<vm_page_t*> result = Pmm::Node().AllocPage(alloc_flags);
  if (result.is_ok()) {
    *page = result.value();
    *pa = (*page)->paddr();
  }
  return result.status_value();
}

void pmm_free(VmPageDoublyLinkedList* list, PmmOptDelayReuse delay_reuse) {
  VM_KTRACE_DURATION(3, "pmm_free");
  Pmm::Node().FreeList(list, delay_reuse);
}

void pmm_free_page(vm_page* page, PmmOptDelayReuse delay_reuse) {
  VM_KTRACE_DURATION(3, "pmm_free_page");
  Pmm::Node().FreePage(page, delay_reuse);
}
