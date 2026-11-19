// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_aspace.h"

#include <zircon/types.h>

#include <vm/vm_address_region.h>

#include <ktl/enforce.h>

fbl::RefPtr<VmAspace> VmAspace::Create(vaddr_t base, size_t size, Type type, const char* name,
                                       ShareOpt share_opt) {
  return fbl::ImportFromRawPtr(rust_vm_aspace_create_with_opts(base, size, type, name, share_opt));
}

fbl::RefPtr<VmAspace> VmAspace::Create(Type type, const char* name) {
  return fbl::ImportFromRawPtr(rust_vm_aspace_create(type, name));
}

fbl::RefPtr<VmAddressRegion> VmAspace::RootVmar() {
  return fbl::ImportFromRawPtr(rust_vm_aspace_root_vmar(this));
}

zx_status_t VmAspace::Destroy() { return rust_vm_aspace_destroy(this); }

bool VmAspace::is_destroyed() const { return rust_vm_aspace_is_destroyed(this); }

zx_status_t VmAspace::AllocPhysical(const char* name, size_t size, void** ptr, uint8_t align_pow2,
                                    paddr_t paddr, uint vmm_flags,
                                    arch_mmu_flags_t arch_mmu_flags) {
  return rust_vm_aspace_alloc_physical(this, name, size, ptr, align_pow2, paddr, vmm_flags,
                                       arch_mmu_flags);
}

fbl::RefPtr<VmAddressRegionOrMapping> VmAspace::FindRegion(vaddr_t va) {
  return fbl::ImportFromRawPtr(rust_vm_aspace_find_region(this, va));
}
