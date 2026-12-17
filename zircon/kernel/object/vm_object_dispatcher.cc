// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/vm_object_dispatcher.h"

#include <zircon/errors.h>

#include <fbl/alloc_checker.h>
#include <ktl/byte.h>
#include <ktl/utility.h>
#include <vm/vm_object.h>

extern "C" zx_status_t cpp_vm_object_dispatcher_create(
    VmObject* raw_vmo, StreamSizeManager* raw_ssm, uint32_t raw_initial_mutability,
    ffi::Uninitialized<KernelHandle<VmObjectDispatcher>>* out_handle) {
  fbl::RefPtr<VmObject> vmo = fbl::ImportFromRawPtr(raw_vmo);
  fbl::RefPtr<StreamSizeManager> ssm = fbl::ImportFromRawPtr(raw_ssm);
  auto initial_mutability =
      static_cast<VmObjectDispatcher::InitialMutability>(raw_initial_mutability);
  fbl::AllocChecker ac;
  KernelHandle new_handle(fbl::AdoptRef(
      new (&ac) VmObjectDispatcher(ktl::move(vmo), ktl::move(ssm), initial_mutability)));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  out_handle->Initialize(ktl::move(new_handle));
  return ZX_OK;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" FFI_ALWAYS_INLINE VmObjectChildObserver* cpp_vm_object_dispatcher_as_child_observer(
    VmObjectDispatcher* disp) {
  return &disp->child_observer_;
}

// The VmObject invokes this on the |child_observer_| member of a VmObjectDispatcher, so step back
// from that member to the dispatcher that holds it. VmObjectDispatcher is not standard-layout, so
// offsetof needs -Winvalid-offsetof suppressed.
void VmObjectDispatcher::ChildObserver::OnZeroChild() {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  constexpr size_t kOffset = __builtin_offsetof(VmObjectDispatcher, child_observer_);
#pragma GCC diagnostic pop
  auto* disp = reinterpret_cast<VmObjectDispatcher*>(reinterpret_cast<ktl::byte*>(this) - kOffset);
  rust_vm_object_dispatcher_on_zero_child(disp);
}

VmObjectDispatcher::VmObjectDispatcher(fbl::RefPtr<VmObject> vmo,
                                       fbl::RefPtr<StreamSizeManager> stream_size_manager,
                                       InitialMutability initial_mutability)
    : dispatcher_storage_(DispatcherKind::kVmObject, ZX_VMO_ZERO_CHILDREN) {
  DISPATCHER_VERIFY_OFFSET(VmObjectDispatcher, kVmObjectDispatcherStateOffset);
  rust_vm_object_dispatcher_state_init(&opaque_storage_, this, fbl::ExportToRawPtr(&vmo),
                                       fbl::ExportToRawPtr(&stream_size_manager),
                                       std::to_underlying(initial_mutability));
}

IMPLEMENT_DISPATCHER_RUST_STATE(VmObjectDispatcher, rust_vm_object_dispatcher_state_destroy)

IMPLEMENT_DISPATCHER_DELETE(VmObjectDispatcher, cpp_vm_object_dispatcher_delete)
