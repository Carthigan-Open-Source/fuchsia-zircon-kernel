// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/page_source_ffi.h"

#include <new>

#include <kernel/ffi.h>
#include <ktl/memory.h>
#include <ktl/type_traits.h>
#include <ktl/utility.h>

#include "vm/page_source.h"

// Rust views a `PageProviderTag` node state as an `fbl::DoublyLinkedListNode`, which is a
// `#[repr(C)]` pair of `next` and `prev` pointers.
using PageProviderNodeState = fbl::DoublyLinkedListNodeState<PageRequest*>;
static_assert(
    ktl::is_same_v<PageProviderNodeState&,
                   decltype(fbl::DefaultDoublyLinkedListTraits<PageRequest*, PageProviderTag>::
                                node_state(ktl::declval<PageRequest&>()))>);
static_assert(ktl::is_standard_layout_v<PageProviderNodeState>);
static_assert(sizeof(PageProviderNodeState) == 2 * sizeof(void*));
static_assert(alignof(PageProviderNodeState) == alignof(void*));

// `PageProviderFfi` forwards the private `PageProvider` virtual interface and the protected
// `GetRequest*` accessors to the `cpp_page_provider_*` shims below. Friendship does not follow
// Rust callers across the FFI boundary, so this one struct is `PageProvider`'s friend instead of
// each shim.
struct PageProviderFfi {
  // Methods a PageProvider implementation can use to retrieve fields from a PageRequest.
  static page_request_type GetRequestType(const PageRequest* request) {
    return PageProvider::GetRequestType(request);
  }
  static uint64_t GetRequestOffset(const PageRequest* request) {
    return PageProvider::GetRequestOffset(request);
  }
  static uint64_t GetRequestLen(const PageRequest* request) {
    return PageProvider::GetRequestLen(request);
  }
  static uint64_t GetRequestVmoId(const PageRequest* request) {
    return PageProvider::GetRequestVmoId(request);
  }

  static PageSourceProperties properties(const PageProvider* provider) {
    return provider->properties();
  }
  static void SendAsyncRequest(PageProvider* provider, PageRequest* request) {
    provider->SendAsyncRequest(request);
  }
  static void ClearAsyncRequest(PageProvider* provider, PageRequest* request) {
    provider->ClearAsyncRequest(request);
  }
  static void SwapAsyncRequest(PageProvider* provider, PageRequest* old, PageRequest* new_req) {
    provider->SwapAsyncRequest(old, new_req);
  }
  static void FreePages(PageProvider* provider, VmPageDoublyLinkedList* pages) {
    provider->FreePages(pages);
  }
  static bool DebugIsPageOk(PageProvider* provider, vm_page_t* page, uint64_t offset) {
    return provider->DebugIsPageOk(page, offset);
  }
  static void OnDetach(PageProvider* provider) { provider->OnDetach(); }
  static void OnClose(PageProvider* provider) { provider->OnClose(); }
  static zx_status_t WaitOnEvent(PageProvider* provider, Event* event, bool suspendable) {
    return provider->WaitOnEvent(event, suspendable);
  }
  static void Dump(PageProvider* provider, uint depth, uint max_items) {
    provider->Dump(depth, max_items);
  }
  static ktl::optional<uint64_t> GetKoid(const PageProvider* provider) {
    return provider->GetKoid();
  }
  static void GetDebugName(const PageProvider* provider, char (&name)[ZX_MAX_NAME_LEN]) {
    provider->GetDebugName(name);
  }
};

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.

FFI_ALWAYS_INLINE void cpp_multi_page_request_construct(MultiPageRequest* req) {
  // Intentional default initialization
  new (req) MultiPageRequest;
}

FFI_ALWAYS_INLINE void cpp_multi_page_request_destroy(MultiPageRequest* req) {
  ktl::destroy_at(req);
}

FFI_ALWAYS_INLINE void cpp_multi_page_request_cancel_requests(MultiPageRequest* req) {
  req->CancelRequests();
}

FFI_ALWAYS_INLINE zx_status_t cpp_multi_page_request_wait(MultiPageRequest* req, bool suspendable) {
  return req->Wait(suspendable);
}

// PageProvider request accessors
FFI_ALWAYS_INLINE uint32_t cpp_page_provider_get_request_type(const PageRequest* request) {
  return static_cast<uint32_t>(PageProviderFfi::GetRequestType(request));
}

FFI_ALWAYS_INLINE uint64_t cpp_page_provider_get_request_offset(const PageRequest* request) {
  return PageProviderFfi::GetRequestOffset(request);
}

FFI_ALWAYS_INLINE uint64_t cpp_page_provider_get_request_len(const PageRequest* request) {
  return PageProviderFfi::GetRequestLen(request);
}

FFI_ALWAYS_INLINE uint64_t cpp_page_provider_get_request_vmo_id(const PageRequest* request) {
  return PageProviderFfi::GetRequestVmoId(request);
}

FFI_ALWAYS_INLINE void* cpp_page_request_provider_node(PageRequest* request) {
  return &fbl::DefaultDoublyLinkedListTraits<PageRequest*, PageProviderTag>::node_state(*request);
}

// PageSource failure & helper shims
FFI_ALWAYS_INLINE void cpp_page_source_free(PageSource* src) { delete src; }

FFI_ALWAYS_INLINE void* cpp_page_source_get_ref_counted(PageSource* src) {
  return static_cast<fbl::RefCounted<PageRequestInterface>*>(src);
}

FFI_ALWAYS_INLINE void cpp_page_source_on_pages_failed(PageSource* page_source, uint64_t offset,
                                                       uint64_t len, zx_status_t error_status) {
  page_source->OnPagesFailed(offset, len, error_status);
}

FFI_ALWAYS_INLINE bool cpp_page_source_is_valid_external_failure_code(zx_status_t error_status) {
  return PageSource::IsValidExternalFailureCode(error_status);
}

FFI_ALWAYS_INLINE bool cpp_page_source_is_valid_internal_failure_code(zx_status_t status) {
  return PageSource::IsValidInternalFailureCode(status);
}

FFI_ALWAYS_INLINE bool cpp_page_source_paged_vmo_lock_is_held(PageSource* page_source) {
  return page_source->paged_vmo_lock()->lock().IsHeld();
}

void cpp_page_source_dump(const PageSource* page_source, uint32_t depth, uint32_t max_items) {
  page_source->Dump(depth, max_items);
}

void cpp_page_source_dump_self(const PageSource* page_source, uint32_t depth, uint32_t max_items) {
  page_source->DumpSelf(depth, max_items);
}

FFI_ALWAYS_INLINE void cpp_page_source_close(PageSource* page_source) { page_source->Close(); }

FFI_ALWAYS_INLINE AnonymousPageRequest* cpp_multi_page_request_get_anonymous(
    MultiPageRequest* req) {
  return req->GetAnonymous();
}

FFI_ALWAYS_INLINE PageRequest* cpp_multi_page_request_get_read_request(MultiPageRequest* req) {
  return req->GetReadRequest();
}

FFI_ALWAYS_INLINE LazyPageRequest* cpp_multi_page_request_get_lazy_dirty_request(
    MultiPageRequest* req) {
  return req->GetLazyDirtyRequest();
}

FFI_ALWAYS_INLINE void cpp_multi_page_request_made_dirty_request(MultiPageRequest* req) {
  req->MadeDirtyRequest();
}

FFI_ALWAYS_INLINE PageRequest* cpp_lazy_page_request_get(LazyPageRequest* req) {
  return req->get();
}

__PURE FFI_ALWAYS_INLINE bool cpp_lazy_page_request_is_initialized(const LazyPageRequest* req) {
  return req->is_initialized();
}

__PURE FFI_ALWAYS_INLINE PageSourceProperties
cpp_page_source_properties(const PageSource* page_source) {
  return page_source->properties();
}

__PURE FFI_ALWAYS_INLINE bool cpp_page_source_should_trap_dirty_transitions(
    const PageSource* page_source) {
  return page_source->ShouldTrapDirtyTransitions();
}

FFI_ALWAYS_INLINE zx_status_t cpp_page_source_get_pages(PageSource* page_source, uint64_t offset,
                                                        uint64_t len, PageRequest* req,
                                                        VmoDebugInfo vmo_debug_info) {
  return page_source->GetPages(offset, len, req, vmo_debug_info);
}

FFI_ALWAYS_INLINE zx_status_t
cpp_page_source_request_dirty_transition(PageSource* page_source, PageRequest* req, uint64_t offset,
                                         uint64_t len, VmoDebugInfo vmo_debug_info) {
  return page_source->RequestDirtyTransition(req, offset, len, vmo_debug_info);
}

FFI_ALWAYS_INLINE void cpp_page_source_on_pages_supplied(PageSource* page_source, uint64_t offset,
                                                         uint64_t len) {
  page_source->OnPagesSupplied(offset, len);
}

FFI_ALWAYS_INLINE void cpp_page_source_on_pages_dirtied(PageSource* page_source, uint64_t offset,
                                                        uint64_t len) {
  page_source->OnPagesDirtied(offset, len);
}

FFI_ALWAYS_INLINE void cpp_page_source_free_pages(PageSource* page_source,
                                                  VmPageDoublyLinkedList* pages) {
  page_source->FreePages(pages);
}

FFI_ALWAYS_INLINE void* cpp_page_provider_get_ref_counted(PageProvider* provider) {
  return static_cast<fbl::RefCounted<PageProvider>*>(provider);
}

FFI_ALWAYS_INLINE void cpp_page_provider_free(PageProvider* provider) { delete provider; }

FFI_ALWAYS_INLINE PageSourceProperties cpp_page_provider_properties(const PageProvider* provider) {
  return PageProviderFfi::properties(provider);
}

FFI_ALWAYS_INLINE void cpp_page_provider_send_async_request(PageProvider* provider,
                                                            PageRequest* request) {
  PageProviderFfi::SendAsyncRequest(provider, request);
}

FFI_ALWAYS_INLINE void cpp_page_provider_clear_async_request(PageProvider* provider,
                                                             PageRequest* request) {
  PageProviderFfi::ClearAsyncRequest(provider, request);
}

FFI_ALWAYS_INLINE void cpp_page_provider_swap_async_request(PageProvider* provider,
                                                            PageRequest* old,
                                                            PageRequest* new_req) {
  PageProviderFfi::SwapAsyncRequest(provider, old, new_req);
}

FFI_ALWAYS_INLINE void cpp_page_provider_free_pages(PageProvider* provider,
                                                    VmPageDoublyLinkedList* pages) {
  PageProviderFfi::FreePages(provider, pages);
}

FFI_ALWAYS_INLINE bool cpp_page_provider_debug_is_page_ok(PageProvider* provider, vm_page_t* page,
                                                          uint64_t offset) {
  return PageProviderFfi::DebugIsPageOk(provider, page, offset);
}

FFI_ALWAYS_INLINE void cpp_page_provider_on_detach(PageProvider* provider) {
  PageProviderFfi::OnDetach(provider);
}

FFI_ALWAYS_INLINE void cpp_page_provider_on_close(PageProvider* provider) {
  PageProviderFfi::OnClose(provider);
}

FFI_ALWAYS_INLINE zx_status_t cpp_page_provider_wait_on_event(PageProvider* provider, Event* event,
                                                              bool suspendable) {
  return PageProviderFfi::WaitOnEvent(provider, event, suspendable);
}

FFI_ALWAYS_INLINE void cpp_page_provider_dump(PageProvider* provider, uint32_t depth,
                                              uint32_t max_items) {
  PageProviderFfi::Dump(provider, depth, max_items);
}

FFI_ALWAYS_INLINE zx_koid_t cpp_page_provider_get_koid(const PageProvider* provider) {
  return PageProviderFfi::GetKoid(provider).value_or(ZX_KOID_INVALID);
}

FFI_ALWAYS_INLINE void cpp_page_provider_get_debug_name(const PageProvider* provider,
                                                        char (*name)[ZX_MAX_NAME_LEN]) {
  PageProviderFfi::GetDebugName(provider, *name);
}

FFI_ALWAYS_INLINE bool cpp_page_source_debug_is_page_ok(PageSource* page_source, vm_page_t* page,
                                                        uint64_t offset) {
  return page_source->DebugIsPageOk(page, offset);
}
}  // extern "C"
