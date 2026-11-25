// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object_physical.h"

#include <assert.h>
#include <inttypes.h>
#include <lib/console.h>
#include <lib/page/size.h>
#include <stdlib.h>
#include <string.h>
#include <trace.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <fbl/alloc_checker.h>
#include <ktl/utility.h>
#include <vm/physmap.h>
#include <vm/vm.h>
#include <vm/vm_address_region.h>
#include <vm/vm_constants.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

// ValidateChildSliceResult maps to the Rust FFI type ValidateChildSliceResult.
// This allows returning both status and physical address base by value from FFI
// without needing raw out pointers.
struct ValidateChildSliceResult {
  zx_status_t status;
  paddr_t base;
};

extern "C" {
void rust_vm_object_physical_state_init(void* state, paddr_t base, uint64_t size, bool is_slice,
                                        uint64_t parent_user_id);
void rust_vm_object_physical_state_destroy(void* state);
Lock<CriticalMutex>* rust_vm_object_physical_state_get_lock(const void* state);
uint64_t rust_vm_object_physical_state_get_size(const void* state);
bool rust_vm_object_physical_state_get_is_slice(const void* state);
uint64_t rust_vm_object_physical_state_get_parent_user_id(const void* state);
VmObjectPhysical* rust_vm_object_physical_state_get_parent_locked(const void* state);
void rust_vm_object_physical_state_set_parent_locked(void* state, VmObjectPhysical* parent);

zx_status_t rust_vm_object_physical_set_mapping_cache_policy(VmObjectPhysical* vmo,
                                                             arch_mmu_flags_t cache_policy);
ValidateChildSliceResult rust_vm_object_physical_validate_child_slice_args(const void* state,
                                                                           uint64_t offset,
                                                                           uint64_t size);
}

VmObjectPhysical::VmObjectPhysical(paddr_t base, uint64_t size, bool is_slice,
                                   uint64_t parent_user_id)
    : VmObject(0) {
  LTRACEF("%p, size %#" PRIx64 "\n", this, size);

  rust_vm_object_expose_provenance(this);

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  static_assert(offsetof(VmObjectPhysical, canary_) == offsetof(VmObject, canary_),
                "VmObject base subobject must be at offset 0 of VmObjectPhysical");
  static_assert(
      offsetof(VmObjectPhysical, opaque_storage_) == kVmObjectPhysicalStateOffset,
      "kVmObjectPhysicalStateOffset must match offsetof(VmObjectPhysical, opaque_storage_)");
#pragma GCC diagnostic pop

  DEBUG_ASSERT(IsPageRounded(size));

  rust_vm_object_physical_state_init(&opaque_storage_, base, size, is_slice, parent_user_id);
}

VmObjectPhysical::~VmObjectPhysical() {
  canary_.Assert();
  LTRACEF("%p\n", this);
  RemoveFromGlobalList();

  {
    Guard<CriticalMutex> guard{VmObject::ChildListLock::Get()};
    fbl::RefPtr<VmObjectPhysical> parent_ptr = parent_locked();
    if (parent_ptr) {
      // Clear state.parent while ChildListLock is still held and parent_ptr keeps the parent
      // alive, so DoDeferredDelete below handles any final reference drop.
      set_parent_locked(nullptr);
      parent_ptr->RemoveChild(this, guard.take());
      // Avoid recursing destructors when we delete our parent by using the deferred deletion
      // method.
      VmDeferredDeleter::DoDeferredDelete(VmObjectPhysical::into_vm_object(ktl::move(parent_ptr)));
    }
  }

  rust_vm_object_physical_state_destroy(&opaque_storage_);
}

Lock<CriticalMutex>* VmObjectPhysical::get_lock() const {
  return rust_vm_object_physical_state_get_lock(state());
}

bool VmObjectPhysical::is_slice() const {
  return rust_vm_object_physical_state_get_is_slice(state());
}

uint64_t VmObjectPhysical::parent_user_id() const {
  return rust_vm_object_physical_state_get_parent_user_id(state());
}

uint64_t VmObjectPhysical::size_locked() const {
  return rust_vm_object_physical_state_get_size(state());
}

fbl::RefPtr<VmObjectPhysical> VmObjectPhysical::parent_locked() const {
  return fbl::ImportFromRawPtr(rust_vm_object_physical_state_get_parent_locked(state()));
}

void VmObjectPhysical::set_parent_locked(fbl::RefPtr<VmObjectPhysical> parent) {
  rust_vm_object_physical_state_set_parent_locked(state(), fbl::ExportToRawPtr(&parent));
}

zx_status_t VmObjectPhysical::Create(paddr_t base, uint64_t size,
                                     fbl::RefPtr<VmObjectPhysical>* obj) {
  if (!IsPageRounded(base) || !IsPageRounded(size) || size == 0) {
    return ZX_ERR_INVALID_ARGS;
  }

  // check that base + size is a valid range
  paddr_t safe_base;
  if (add_overflow(base, size - 1, &safe_base)) {
    return ZX_ERR_INVALID_ARGS;
  }

  fbl::AllocChecker ac;

  auto vmo = fbl::AdoptRef<VmObjectPhysical>(
      new (&ac) VmObjectPhysical(base, size, /*is_slice=*/false, /*parent_user_id=*/0));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  // Physical VMOs should default to uncached access.
  vmo->SetMappingCachePolicy(ARCH_MMU_FLAG_UNCACHED);
  vmo->AddToGlobalList();

  *obj = ktl::move(vmo);

  return ZX_OK;
}

zx_status_t VmObjectPhysical::CreateChildSlice(uint64_t offset, uint64_t size, bool copy_name,
                                               fbl::RefPtr<VmObject>* child_vmo) {
  canary_.Assert();

  // Offset must be page aligned.
  if (!IsPageRounded(offset)) {
    return ZX_ERR_INVALID_ARGS;
  }

  // Make sure size is page aligned.
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  ValidateChildSliceResult result =
      rust_vm_object_physical_validate_child_slice_args(state(), offset, size);
  if (result.status != ZX_OK) {
    return result.status;
  }
  paddr_t child_base = result.base;

  // To mimic a slice we can just create a physical vmo with the correct region. This works since
  // nothing is resizable and the slice must be wholly contained.
  // We can read and store the user_id here since for a slice to be being created the dispatcher
  // side of this object must have completed, and hence the user_id has been set.
  fbl::AllocChecker ac;
  auto vmo = fbl::AdoptRef<VmObjectPhysical>(
      new (&ac) VmObjectPhysical(child_base, size, /*is_slice=*/true, user_id()));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  {
    Guard<CriticalMutex> guard{lock()};

    // Inherit the current cache policy
    vmo->cache_policy_ = self_locked()->GetMappingCachePolicyLocked();
    {
      Guard<CriticalMutex> child_guard{VmObject::ChildListLock::Get()};
      // Initialize parent
      vmo->set_parent_locked(fbl::RefPtr(this));
      // add the new vmo as a child.
      AddChildLocked(vmo.get());
    }

    if (copy_name) {
      vmo->name_ = name_;
    }
  }

  vmo->AddToGlobalList();

  *child_vmo = VmObjectPhysical::into_vm_object(ktl::move(vmo));

  return ZX_OK;
}

zx_status_t VmObjectPhysical::SetMappingCachePolicy(arch_mmu_flags_t cache_policy) {
  return rust_vm_object_physical_set_mapping_cache_policy(this, cache_policy);
}
