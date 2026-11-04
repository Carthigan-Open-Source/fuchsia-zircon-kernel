// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/pmm.h"

#include <lib/ktrace.h>
#include <lib/memalloc/range.h>
#include <lib/page/size.h>
#include <platform.h>
#include <pow2.h>
#include <stdlib.h>
#include <string.h>
#include <trace.h>
#include <zircon/errors.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <new>

#include <fbl/intrusive_double_list.h>
#include <kernel/mp.h>
#include <kernel/mutex.h>
#include <ktl/algorithm.h>
#include <vm/compression.h>
#include <vm/physmap.h>
#include <vm/pmm_arena.h>
#include <vm/pmm_node.h>
#include <vm/vm.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

// The (currently) one and only pmm node
PmmNode Pmm::node_;

zx_status_t pmm_init(ktl::span<const memalloc::Range> ranges) { return Pmm::Node().Init(ranges); }

void pmm_end_handoff() { Pmm::Node().EndHandoff(); }

vm_page_t* paddr_to_vm_page(paddr_t addr) { return Pmm::Node().PaddrToPage(addr); }

size_t pmm_num_arenas() { return Pmm::Node().NumArenas(); }

zx_status_t pmm_get_arena_info(size_t count, uint64_t i, pmm_arena_info_t* buffer,
                               size_t buffer_size) {
  return Pmm::Node().GetArenaInfo(count, i, buffer, buffer_size);
}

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

zx_status_t pmm_alloc_pages(size_t count, uint alloc_flags, VmPageDoublyLinkedList* list) {
  VM_KTRACE_DURATION(3, "pmm_alloc_pages", ("count", count), ("alloc_flags", alloc_flags));
  return Pmm::Node().AllocPages(count, alloc_flags, list);
}

zx_status_t pmm_alloc_range(paddr_t address, size_t count, VmPageDoublyLinkedList* list) {
  VM_KTRACE_DURATION(3, "pmm_alloc_range", ("address", ktrace::Pointer{address}), ("count", count));
  return Pmm::Node().AllocRange(address, count, list);
}

zx_status_t pmm_alloc_contiguous(size_t count, uint alloc_flags, uint8_t alignment_log2,
                                 paddr_t* pa, VmPageDoublyLinkedList* list) {
  VM_KTRACE_DURATION(3, "pmm_alloc_contiguous", ("count", count), ("alloc_flags", alloc_flags));
  // if we're called with a single page, just fall through to the regular allocation routine
  if (unlikely(count == 1 && alignment_log2 <= kPageShift)) {
    zx::result<vm_page_t*> result = Pmm::Node().AllocPage(alloc_flags);
    if (result.is_ok()) {
      vm_page_t* page = result.value();
      list->push_back(page);
      *pa = page->paddr();
    }
    return result.status_value();
  }

  return Pmm::Node().AllocContiguous(count, alloc_flags, alignment_log2, pa, list);
}

void pmm_unwire_page(vm_page_t* page) { Pmm::Node().UnwirePage(page); }

void pmm_free(VmPageDoublyLinkedList* list, PmmOptDelayReuse delay_reuse) {
  VM_KTRACE_DURATION(3, "pmm_free");
  Pmm::Node().FreeList(list, delay_reuse);
}

void pmm_free_page(vm_page* page, PmmOptDelayReuse delay_reuse) {
  VM_KTRACE_DURATION(3, "pmm_free_page");
  Pmm::Node().FreePage(page, delay_reuse);
}

uint64_t pmm_count_free_pages() { return Pmm::Node().CountFreePages(); }

uint64_t pmm_count_loaned_free_pages() { return Pmm::Node().CountLoanedFreePages(); }

uint64_t pmm_count_loaned_used_pages() { return Pmm::Node().CountLoanedNotFreePages(); }

uint64_t pmm_count_loaned_pages() { return Pmm::Node().CountLoanedPages(); }

uint64_t pmm_count_loan_cancelled_pages() { return Pmm::Node().CountLoanCancelledPages(); }

uint64_t pmm_count_total_bytes() { return Pmm::Node().CountTotalBytes(); }

void pmm_checker_check_all_free_pages() { Pmm::Node().CheckAllFreePages(); }

#if __has_feature(address_sanitizer)
void pmm_asan_poison_all_free_pages() { Pmm::Node().PoisonAllFreePages(); }
#endif
