// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_PHYSICAL_PAGE_PROVIDER_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_PHYSICAL_PAGE_PROVIDER_H_

#include <lib/zx/result.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <fbl/ref_ptr.h>
#include <vm/page_source.h>

class PhysicalPageProvider;
class VmCowPages;

extern "C" {
// Rust PhysicalPageProvider methods exposed to C++. See physical_page_provider.rs.
zx_status_t rust_physical_page_provider_create_page_source(uint64_t size,
                                                           PhysicalPageProvider** out_provider,
                                                           PageSource** out_source);
void rust_physical_page_provider_init_ptrs(PhysicalPageProvider* provider, VmCowPages* cow_pages,
                                           PageSource* page_source, paddr_t phys_base);
}

// Page provider implementation that provides requested loaned physical pages.
//
// This is used by contiguous VMOs which have had pages decommitted, when the pages are again
// committed.  The reason we use a PageProvider for this is it lines up well with the pager model in
// the sense that a page request can be processed while not holding the contiguous VMO's lock.
//
// PhysicalPageProvider always operates async (similar to PagerProxy), because we'd like to (in
// typical non-overlapping commit/decommit usage) have one batch that covers the entire commit,
// regardless of the fact that some of the pages may already be free and therefore could be
// immediately obtained.  Quite often at least one page will be presently owned by a different
// VMO, so we may as well always do one big async batch that deals with all the presently
// non-FREE pages.
//
// PhysicalPageProvider is implemented in Rust (see physical_page_provider.rs). This class is a
// shell that forwards to the Rust implementation.
class PhysicalPageProvider {
 public:
  PhysicalPageProvider() = delete;
  ~PhysicalPageProvider() = delete;
  DISALLOW_COPY_ASSIGN_AND_MOVE(PhysicalPageProvider);

  // Creates a PhysicalPageProvider for a contiguous VMO of |size| bytes, and the PageSource that
  // forwards page requests to it. The PageSource owns the provider, so the provider returned in
  // |out_provider| is valid for as long as the PageSource is.
  static zx::result<fbl::RefPtr<PageSource>> CreatePageSource(uint64_t size,
                                                              PhysicalPageProvider** out_provider) {
    PageSource* page_source = nullptr;
    zx_status_t status =
        rust_physical_page_provider_create_page_source(size, out_provider, &page_source);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(fbl::ImportFromRawPtr(page_source));
  }

  // Called shortly after construction, before any use. |cow_pages| must stay alive until
  // |page_source| has been detached (PageSource::Detach() or Close()), which must be done with
  // the |cow_pages| lock held. |page_source| must be non-null and stay alive at least as long as
  // |cow_pages|.
  void Init(VmCowPages* cow_pages, PageSource* page_source, paddr_t phys_base) {
    rust_physical_page_provider_init_ptrs(this, cow_pages, page_source, phys_base);
  }
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_PHYSICAL_PAGE_PROVIDER_H_
