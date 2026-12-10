// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_cow_pages.h"

#include <inttypes.h>
#include <stdio.h>

#include <cstdint>

#include <fbl/alloc_checker.h>
#include <kernel/range_check.h>
#include <ktl/utility.h>
#include <vm/compression.h>
#include <vm/discardable_vmo_tracker.h>
#include <vm/page.h>
#include <vm/pmm.h>
#include <vm/vm_page_list.h>

#include <ktl/enforce.h>

bool VmCowRange::IsBoundedBy(uint64_t max) const { return InRange(offset, len, max); }

VmCowPages::VmCowPages(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                       fbl::RefPtr<PageSource> page_source,
                       ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker,
                       uint64_t lock_order)
    : discardable_tracker_(ktl::move(discardable_tracker)) {
  rust_vm_cow_pages_state_init(&opaque_storage_, pmm_alloc_flags, static_cast<uint32_t>(options),
                               size, fbl::ExportToRawPtr(&page_source), lock_order);
}

VmCowPages::~VmCowPages() { rust_vm_cow_pages_destruct(this); }

zx_status_t VmCowPages::Create(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                               ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker,
                               fbl::RefPtr<VmCowPages>* cow_pages) {
  DEBUG_ASSERT(!(options & VmCowPagesOptions::kInternalOnlyMask));
  fbl::AllocChecker ac;
  auto cow = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(options, pmm_alloc_flags, size, nullptr,
                                                            ktl::move(discardable_tracker),
                                                            kLockOrderFirstAnon));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  if (cow->discardable_tracker_) {
    cow->discardable_tracker_->InitCowPages(cow.get());
  }

  *cow_pages = ktl::move(cow);
  return ZX_OK;
}

zx_status_t VmCowPages::CreateExternal(fbl::RefPtr<PageSource> src, VmCowPagesOptions options,
                                       uint64_t size, fbl::RefPtr<VmCowPages>* cow_pages) {
  DEBUG_ASSERT(!(options & VmCowPagesOptions::kInternalOnlyMask));
  fbl::AllocChecker ac;
  auto cow = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(
      options, PMM_ALLOC_FLAG_CAN_WAIT, size, ktl::move(src), nullptr, kLockOrderRoot));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  *cow_pages = ktl::move(cow);
  return ZX_OK;
}

void VmCowPages::DumpLocked(uint depth, bool verbose) const {
  AssertCanary();

  size_t page_count = 0;
  size_t compressed_count = 0;
  page_list_locked().ForEveryPage([&page_count, &compressed_count](const auto* p, uint64_t) {
    if (p->IsPage()) {
      page_count++;
    } else if (p->IsReference()) {
      compressed_count++;
    }
    return ZX_ERR_NEXT;
  });

  const char* node_type = "";
  if (is_hidden()) {
    node_type = "(hidden) ";
  }

  for (uint i = 0; i < depth; ++i) {
    printf("  ");
  }
  printf("cow_pages %p %ssize %#" PRIx64 " offset %#" PRIx64 " limit %#" PRIx64
         " content pages %zu compressed pages %zu ref %d parent %p num children %u\n",
         this, node_type, size_locked(), parent_offset_locked(), parent_limit_locked(), page_count,
         compressed_count, ref_count_debug(), parent_locked(), children_list_len_locked());

  if (PageSource* ps = page_source()) {
    for (uint i = 0; i < depth + 1; ++i) {
      printf("  ");
    }
    printf("page_source is user pager %d\n", page_source_type() == PageSourceType::UserPager);
    ps->Dump(depth + 1, UINT32_MAX);
  }

  if (verbose) {
    auto f = [depth](const auto* p, uint64_t offset) {
      for (uint i = 0; i < depth + 1; ++i) {
        printf("  ");
      }
      if (p->IsMarker()) {
        printf("offset %#" PRIx64 " share %" PRIu32 " zero page marker\n", offset,
               p->GetMarkerShareCount());
      } else if (p->IsPage()) {
        vm_page_t* page = p->Page();
        printf("offset %#" PRIx64 " page %p paddr %#" PRIxPTR " share %" PRIu32 "(%c)\n", offset,
               page, page->paddr(), page->object.share_count, page->object.always_need ? 'A' : '.');
      } else if (p->IsReference()) {
        const uint64_t cookie = p->Reference().value();
        printf("offset %#" PRIx64 " reference %#" PRIx64 " share %" PRIu32 "\n", offset, cookie,
               Pmm::Node().GetPageCompression()->GetMetadata(p->Reference()));
      } else if (p->IsIntervalStart()) {
        printf("offset %#" PRIx64 " page interval start\n", offset);
      } else if (p->IsIntervalEnd()) {
        printf("offset %#" PRIx64 " page interval end\n", offset);
      } else if (p->IsIntervalSlot()) {
        printf("offset %#" PRIx64 " single page interval slot\n", offset);
      } else if (p->IsParentContent()) {
        printf("offset %#" PRIx64 " parent content marker\n", offset);
      }
      return ZX_ERR_NEXT;
    };
    page_list_locked().ForEveryPage(f);
  }
}
