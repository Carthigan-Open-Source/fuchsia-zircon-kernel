// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/stream_dispatcher.h"

#include <zircon/errors.h>

#include <fbl/alloc_checker.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>
#include <vm/stream_size_manager.h>

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" FFI_ALWAYS_INLINE zx_status_t cpp_stream_dispatcher_create(
    uint32_t options, VmObjectPaged* raw_vmo, StreamSizeManager* raw_ssm, zx_off_t seek,
    ffi::Uninitialized<KernelHandle<StreamDispatcher>>* handle_out) {
  return StreamDispatcher::Create(options, raw_vmo, fbl::ImportFromRawPtr(raw_ssm), seek,
                                  handle_out);
}

zx_status_t StreamDispatcher::Create(
    uint32_t options, VmObjectPaged* vmo, fbl::RefPtr<StreamSizeManager> stream_size_manager,
    zx_off_t seek, ffi::Uninitialized<KernelHandle<StreamDispatcher>>* handle_out) {
  fbl::AllocChecker ac;
  auto dispatcher =
      fbl::AdoptRef(new (&ac) StreamDispatcher(options, vmo, ktl::move(stream_size_manager), seek));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  handle_out->Initialize(ktl::move(dispatcher));
  return ZX_OK;
}

StreamDispatcher::StreamDispatcher(uint32_t options, VmObjectPaged* vmo,
                                   fbl::RefPtr<StreamSizeManager> stream_size_manager,
                                   zx_off_t seek)
    : Dispatcher(DispatcherKind::kStream, options) {
  DISPATCHER_VERIFY_OFFSET(StreamDispatcher, kStreamDispatcherStateOffset);
  rust_stream_dispatcher_state_init(&opaque_storage_, options, seek, vmo,
                                    fbl::ExportToRawPtr(&stream_size_manager));
}

IMPLEMENT_DISPATCHER_RUST_STATE(StreamDispatcher, rust_stream_dispatcher_state_get_lock,
                                rust_stream_dispatcher_state_destroy)

zx_status_t StreamDispatcher::user_signal_self(uint32_t clear_mask, uint32_t set_mask) {
  return UserSignalSelfSolo(this, clear_mask, set_mask, 0);
}
