// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_address_region.h"

#include <assert.h>
#include <trace.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <vm/vm_address_region_enumerator.h>
#include <vm/vm_object.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

VmAddressRegion::VmAddressRegion(VmAspace& aspace, vaddr_t base, size_t size, uint32_t vmar_flags)
    : VmAddressRegionOrMapping(base, size, vmar_flags | VMAR_CAN_RWX_FLAGS, &aspace, nullptr,
                               false) {
  // We add in CAN_RWX_FLAGS above, since an address space can't usefully
  // contain a process without all of these.

  rust_vm_address_region_state_init(&opaque_storage_, "root");
  LTRACEF("%p '%s'\n", this, name());
}

VmAddressRegion::VmAddressRegion(VmAddressRegion& parent, vaddr_t base, size_t size,
                                 uint32_t vmar_flags, const char* name)
    : VmAddressRegionOrMapping(base, size, vmar_flags, parent.aspace().get(), &parent, false) {
  rust_vm_address_region_state_init(&opaque_storage_, name);
  LTRACEF("%p '%s'\n", this, this->name());
}

VmAddressRegion::~VmAddressRegion() { rust_vm_address_region_destruct(&opaque_storage_); }

void VmAddressRegion::fbl_recycle() { rust_vm_address_region_recycle(this); }

zx_status_t VmAddressRegion::CreateRootLocked(VmAspace& aspace, uint32_t vmar_flags,
                                              fbl::RefPtr<VmAddressRegion>* out) {
  VmAddressRegion* vmar;
  zx_status_t status = rust_vm_address_region_create_root_locked(&aspace, vmar_flags, &vmar);
  if (status != ZX_OK) {
    return status;
  }
  *out = fbl::ImportFromRawPtr(vmar);
  return ZX_OK;
}

zx_status_t VmAddressRegion::CreateSubVmar(size_t offset, size_t size, uint8_t align_pow2,
                                           uint32_t vmar_flags, const char* name,
                                           fbl::RefPtr<VmAddressRegion>* out) {
  VmAddressRegion* vmar;
  zx_status_t status = rust_vm_address_region_create_sub_vmar(this, offset, size, align_pow2,
                                                              vmar_flags, name, &vmar);
  if (status != ZX_OK) {
    return status;
  }
  *out = fbl::ImportFromRawPtr(vmar);
  return ZX_OK;
}

zx::result<VmAddressRegion::MapResult> VmAddressRegion::CreateVmMapping(
    size_t mapping_offset, size_t size, uint8_t align_pow2, uint32_t vmar_flags,
    fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset, arch_mmu_flags_t arch_mmu_flags,
    const char* name) {
  vaddr_t base;
  VmMapping* mapping;
  zx_status_t status = rust_vm_address_region_create_vm_mapping(
      this, mapping_offset, size, align_pow2, vmar_flags, fbl::ExportToRawPtr(&vmo), vmo_offset,
      arch_mmu_flags, &base, &mapping);
  if (status != ZX_OK) {
    return zx::error{status};
  }
  return zx::ok(MapResult{fbl::ImportFromRawPtr(mapping), base});
}

fbl::RefPtr<VmAddressRegionOrMapping> VmAddressRegion::FindRegion(vaddr_t addr) {
  return fbl::ImportFromRawPtr(rust_vm_address_region_find_region(this, addr));
}

VmObject::AttributionCounts VmAddressRegion::GetAttributedMemory() const {
  AttributionCounts counts;
  rust_vm_address_region_get_attributed_memory(this, &counts);
  return counts;
}

zx_status_t VmAddressRegion::EnumerateChildren(VmEnumerator* ve) {
  AssertCanary();
  DEBUG_ASSERT(ve != nullptr);
  Guard<CriticalMutex> guard{lock()};
  if (state_locked() != LifeCycleState::ALIVE) {
    return ZX_ERR_BAD_STATE;
  }
  zx_status_t status = ve->OnVmAddressRegion(this, 0, guard);
  if (status != ZX_ERR_NEXT) {
    if (status == ZX_ERR_STOP) {
      return ZX_OK;
    }
    return status;
  }
  VmAddressRegionEnumerator<VmAddressRegionEnumeratorType::VmarsAndMappings, VmAddressRegion>
      enumerator(*this, 0, UINT64_MAX);
  AssertHeld(enumerator.lock_ref());
  while (auto result = enumerator.next()) {
    enumerator.pause();
    if (VmMapping* mapping = result->region_or_mapping->as_vm_mapping_ptr(); mapping) {
      DEBUG_ASSERT(mapping != nullptr);
      AssertHeld(mapping->lock_ref());
      status = ve->OnVmMapping(mapping, this, result->depth, guard);
    } else {
      VmAddressRegion* vmar = result->region_or_mapping->as_vm_address_region_ptr();
      DEBUG_ASSERT(vmar != nullptr);
      AssertHeld(vmar->lock_ref());
      status = ve->OnVmAddressRegion(vmar, result->depth, guard);
    }
    if (status != ZX_ERR_NEXT) {
      if (status == ZX_ERR_STOP) {
        return ZX_OK;
      }
      return status;
    }
    enumerator.resume();
  }
  return ZX_OK;
}

zx_status_t VmAddressRegion::Unmap(vaddr_t base, size_t size,
                                   VmAddressRegionOpChildren op_children) {
  return rust_vm_address_region_unmap(this, base, size, op_children);
}

zx_status_t VmAddressRegion::Protect(vaddr_t base, size_t size, arch_mmu_flags_t new_arch_mmu_flags,
                                     VmAddressRegionOpChildren op_children) {
  return rust_vm_address_region_protect(this, base, size, new_arch_mmu_flags, op_children);
}

zx_status_t VmAddressRegion::ReserveSpace(const char* name, vaddr_t base, size_t size,
                                          arch_mmu_flags_t arch_mmu_flags) {
  return rust_vm_address_region_reserve_space(this, name, base, size, arch_mmu_flags);
}
