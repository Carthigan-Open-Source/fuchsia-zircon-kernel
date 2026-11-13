// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <object/dispatcher.h>
#include <object/pager_dispatcher.h>
#include <object/pager_proxy.h>

PagerProxy::PagerProxy(PagerDispatcher* dispatcher, fbl::RefPtr<PortDispatcher> port, uint64_t key,
                       uint32_t options) {
  DISPATCHER_VERIFY_OFFSET(PagerProxy, kPagerProxyStateOffset);
  // PagerProxyState::complete_request locates complete_request_ as the member immediately following
  // opaque_storage_. PagerProxy is not standard-layout (PageProvider has virtual methods), so
  // offsetof needs -Winvalid-offsetof suppressed, as in DISPATCHER_VERIFY_OFFSET.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Winvalid-offsetof"
  static_assert(
      offsetof(PagerProxy, complete_request_) == kPagerProxyStateOffset + kPagerProxyStateSize,
      "PagerProxy::complete_request_ must immediately follow opaque_storage_");
#pragma clang diagnostic pop
  rust_pager_proxy_state_init(&opaque_storage_, dispatcher, fbl::ExportToRawPtr(&port), key,
                              options);
}

PagerProxy::~PagerProxy() { rust_pager_proxy_state_destroy(&opaque_storage_); }
