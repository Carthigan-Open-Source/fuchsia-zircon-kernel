// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/resource_dispatcher.h"

ResourceDispatcher::ResourceDispatcher(zx_rsrc_kind_t kind, uint64_t base, size_t size,
                                       uint32_t flags, const char* name, size_t name_size,
                                       void* storage, void* region)
    : dispatcher_storage_(DispatcherKind::kResource, 0) {
  DISPATCHER_VERIFY_OFFSET(ResourceDispatcher, kResourceDispatcherStateOffset);
  rust_resource_dispatcher_state_init(&opaque_storage_, this, kind, base, size, flags, name,
                                      name_size, storage, region);
}

ResourceDispatcher::~ResourceDispatcher() {
  // Unlink from `ResourceStorage::resource_list` while this resource is still a complete shared
  // object: until it is removed under `ResourcesLock`, concurrent walks of `resource_list` may
  // still inspect it. Only then can the state be destroyed, which requires exclusive access.
  rust_resource_dispatcher_unlink(this);
  rust_resource_dispatcher_state_destroy(&opaque_storage_);
}

IMPLEMENT_DISPATCHER_DELETE(ResourceDispatcher, cpp_resource_dispatcher_delete)
