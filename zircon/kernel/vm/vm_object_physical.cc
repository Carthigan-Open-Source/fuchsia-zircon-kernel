// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object_physical.h"

#include <assert.h>
#include <inttypes.h>
#include <lib/page/size.h>
#include <stdint.h>
#include <sys/types.h>
#include <trace.h>

#include <fbl/ref_ptr.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <ktl/utility.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

extern "C" {
void rust_vm_object_physical_init(VmObjectPhysical* vmo, paddr_t base, uint64_t size, bool is_slice,
                                  uint64_t parent_user_id);
void rust_vm_object_physical_destroy(VmObjectPhysical* vmo);
Lock<CriticalMutex>* rust_vm_object_physical_get_lock(const VmObjectPhysical* vmo);
uint64_t rust_vm_object_physical_get_size(const VmObjectPhysical* vmo);
bool rust_vm_object_physical_get_is_slice(const VmObjectPhysical* vmo);
uint64_t rust_vm_object_physical_get_parent_user_id(const VmObjectPhysical* vmo);
VmObjectPhysical* rust_vm_object_physical_take_parent_locked(VmObjectPhysical* vmo);
}

VmObjectPhysical::VmObjectPhysical(paddr_t base, uint64_t size, bool is_slice,
                                   uint64_t parent_user_id)
    : VmObject(0) {
  LTRACEF("%p, size %#" PRIx64 "\n", this, size);

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  static_assert(offsetof(VmObjectPhysical, canary_) == offsetof(VmObject, canary_),
                "VmObject base subobject must be at offset 0 of VmObjectPhysical");
  static_assert(offsetof(VmObjectPhysical, opaque_storage_) == sizeof(VmObject),
                "opaque_storage_ must immediately follow VmObject base");
#pragma GCC diagnostic pop

  DEBUG_ASSERT(IsPageRounded(size));

  rust_vm_object_physical_init(this, base, size, is_slice, parent_user_id);
  rust_vm_object_expose_provenance(this);
}

VmObjectPhysical::~VmObjectPhysical() {
  canary_.Assert();
  LTRACEF("%p\n", this);
  RemoveFromGlobalList();

  {
    Guard<CriticalMutex> guard{VmObject::ChildListLock::Get()};
    fbl::RefPtr<VmObjectPhysical> parent_ptr = take_parent_locked();
    if (parent_ptr) {
      parent_ptr->RemoveChild(this, guard.take());
      // Avoid recursing destructors when we delete our parent by using the deferred deletion
      // method.
      VmDeferredDeleter::DoDeferredDelete(VmObjectPhysical::into_vm_object(ktl::move(parent_ptr)));
    }
  }

  rust_vm_object_physical_destroy(this);
}

Lock<CriticalMutex>* VmObjectPhysical::get_lock() const {
  return rust_vm_object_physical_get_lock(this);
}

bool VmObjectPhysical::is_slice() const { return rust_vm_object_physical_get_is_slice(this); }

uint64_t VmObjectPhysical::parent_user_id() const {
  return rust_vm_object_physical_get_parent_user_id(this);
}

uint64_t VmObjectPhysical::size_locked() const { return rust_vm_object_physical_get_size(this); }

fbl::RefPtr<VmObjectPhysical> VmObjectPhysical::take_parent_locked() {
  return fbl::ImportFromRawPtr(rust_vm_object_physical_take_parent_locked(this));
}
