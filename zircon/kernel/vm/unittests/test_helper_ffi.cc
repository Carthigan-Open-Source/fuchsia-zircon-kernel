// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "test_helper_ffi.h"

#include <assert.h>
#include <debug.h>
#include <stdint.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/alloc_checker.h>
#include <fbl/ref_ptr.h>
#include <kernel/event.h>
#include <kernel/ffi.h>
#include <vm/page.h>
#include <vm/page_source.h>

namespace {

// Stubbed page provider that is intended to be allowed to create a vmo that believes it is backed
// by a user pager, but is incapable of actually providing pages.
class StubPageProvider : public PageProvider {
 public:
  StubPageProvider(bool trap_dirty, bool ignore_requests)
      : trap_dirty_(trap_dirty), ignore_requests_(ignore_requests) {}
  ~StubPageProvider() override = default;

 private:
  PageSourceProperties properties() const override {
    return PageSourceProperties{
        .is_user_pager = true,
        .supports_request_type = {true, trap_dirty_, false},
    };
  }
  void SendAsyncRequest(PageRequest* request) override { ASSERT(ignore_requests_); }
  void ClearAsyncRequest(PageRequest* request) override { ASSERT(ignore_requests_); }
  void SwapAsyncRequest(PageRequest* old, PageRequest* new_req) override {
    ASSERT(ignore_requests_);
  }
  bool DebugIsPageOk(vm_page_t* page, uint64_t offset) override { return true; }
  void OnDetach() override {}
  void OnClose() override {}
  zx_status_t WaitOnEvent(Event* event, bool suspendable) override { panic("Not implemented\n"); }
  void Dump(uint depth, uint32_t max_items) override {}

  const bool trap_dirty_ = false;
  const bool ignore_requests_ = false;
};

}  // namespace

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE PageProvider* cpp_create_stub_page_provider(bool trap_dirty,
                                                              bool ignore_requests) {
  fbl::AllocChecker ac;
  fbl::RefPtr<PageProvider> pager =
      fbl::MakeRefCountedChecked<StubPageProvider>(&ac, trap_dirty, ignore_requests);
  if (!ac.check()) {
    return nullptr;
  }
  return fbl::ExportToRawPtr(&pager);
}

}  // extern "C"
