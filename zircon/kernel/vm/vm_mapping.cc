// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <assert.h>
#include <inttypes.h>
#include <lib/counters.h>
#include <trace.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <ktl/algorithm.h>
#include <ktl/utility.h>
#include <vm/vm_address_region.h>
#include <vm/vm_aspace.h>
#include <vm/vm_object.h>
#include <vm/vm_object_paged.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

namespace {

KCOUNTER(vm_mapping_attribution_queries, "vm.attributed_memory.mapping.queries")

}  // namespace

VmMapping::VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
                     uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
                     arch_mmu_flags_t first_mmu_flags,
                     btree::BTree<vaddr_t, arch_mmu_flags_t>&& ranges, Mergeable mergeable)
    : VmAddressRegionOrMapping(base, size, vmar_flags, parent.aspace().get(), &parent, true),
      rest_protection_ranges_(ktl::move(ranges)) {
  rust_vm_mapping_state_init(&opaque_storage_, fbl::ExportToRawPtr(&vmo), vmo_offset,
                             first_mmu_flags, private_clone, mergeable);
  LTRACEF("%p aspace %p base %#" PRIxPTR " size %#zx offset %#" PRIx64 "\n", this, aspace().get(),
          this->base(), this->size(), vmo_offset);
}

VmMapping::VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
                     uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
                     arch_mmu_flags_t arch_mmu_flags, Mergeable mergeable)
    : VmMapping(parent, private_clone, base, size, vmar_flags, ktl::move(vmo), vmo_offset,
                arch_mmu_flags, btree::BTree<vaddr_t, arch_mmu_flags_t>(), mergeable) {}

VmMapping::~VmMapping() { rust_vm_mapping_destruct(this); }

void VmMapping::fbl_recycle() { rust_vm_mapping_recycle(this); }

fbl::RefPtr<VmObject> VmMapping::vmo() const {
  return fbl::ImportFromRawPtr(rust_vm_mapping_vmo(this));
}

VmMapping::AttributionCounts VmMapping::GetAttributedMemoryLocked(
    Guard<CriticalMutex>& guard) const {
  AssertCanary();

  if (!IsAliveLocked()) {
    return AttributionCounts{};
  }

  vm_mapping_attribution_queries.Add(1);

  fbl::RefPtr<VmObject> vmo = object_locked();
  const uint64_t object_offset = this->object_offset();
  VmMapping::AttributionCounts page_counts;
  guard.CallUnlocked(
      [&]() { page_counts = vmo->GetAttributedMemoryInRange(object_offset, size()); });
  return page_counts;
}

VmMapping::AttributionCounts VmMapping::GetAttributedMemory() const {
  AssertCanary();

  Guard<CriticalMutex> guard{lock()};
  return GetAttributedMemoryLocked(guard);
}

zx_status_t VmMapping::DecommitRange(size_t offset, size_t len) {
  return rust_vm_mapping_decommit_range(this, offset, len);
}

zx_status_t VmMapping::DestroyLockedObject(DestroyUnmap unmap,
                                           DestroyRemoveFromParent remove_region) {
  return rust_vm_mapping_destroy_locked_object(this, unmap, remove_region);
}

void VmMapping::ActivateNoInsertLocked() { rust_vm_mapping_activate_no_insert_locked(this); }

template <bool SplitOnUnmap>
void VmMapping::SetMemoryPriorityLocked(VmAddressRegion::MemoryPriority priority) {
  if constexpr (SplitOnUnmap) {
    rust_vm_mapping_set_mem_priority_locked_split(this, priority);
  } else {
    rust_vm_mapping_set_mem_priority_locked(this, priority);
  }
}
template void VmMapping::SetMemoryPriorityLocked<false>(VmAddressRegion::MemoryPriority);
template void VmMapping::SetMemoryPriorityLocked<true>(VmAddressRegion::MemoryPriority);

template <>
void VmMapping::SetMemoryPriorityDefaultLockedObject<true>() {
  rust_vm_mapping_set_mem_priority_default_locked_object_split(this);
}

zx::result<fbl::RefPtr<VmMapping>> VmMapping::ForceWritable() {
  AssertCanary();
  // Take a ref to ourselves in case we drop the last one when removing from our parent.
  fbl::RefPtr<VmMapping> self(this);
  Guard<CriticalMutex> region_guard{region_lock()};
  Guard<CriticalMutex> guard{lock()};
  if (state_locked() != LifeCycleState::ALIVE) {
    return zx::error{ZX_ERR_BAD_STATE};
  }
  DEBUG_ASSERT(object_locked());
  DEBUG_ASSERT(parent_locked());

  // Never allow writes to the vdso.
  if (aspace()->vdso_code_mapping_.get() == this) {
    return zx::error(ZX_ERR_ACCESS_DENIED);
  }
  // If we have already re-directed to a private clone then there is no need to do so again.
  if (private_clone()) {
    return zx::ok(ktl::move(self));
  }
  // If the mapping is already possible to write to (even if disabled by current protections), then
  // writing is already safe.
  if (is_valid_mapping_flags(ARCH_MMU_FLAG_PERM_WRITE)) {
    return zx::ok(ktl::move(self));
  }
  // A physical VMO cannot be cloned and so we cannot make this safe, just allow the write.
  if (!object_locked()->is_paged()) {
    return zx::ok(ktl::move(self));
  }

  // Create a clone of our VMO that covers the size of our mapping.
  fbl::RefPtr<VmMapping> writable;
  {
    fbl::RefPtr<VmObject> clone;
    zx_status_t status = object_locked()->CreateClone(
        Resizability::NonResizable, SnapshotType::OnWrite, object_offset(), size(), true, &clone);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    if (flags() & VMAR_FLAG_FAULT_BEYOND_STREAM_SIZE) {
      VmObjectPaged* paged = DownCastVmObject<VmObjectPaged>(object_locked().get());
      DEBUG_ASSERT(paged);
      uint64_t original_stream_size;
      {
        Guard<CriticalMutex> object_guard{AliasedLock, paged->lock(), object_lock()};
        ktl::optional<uint64_t> stream_size = paged->user_stream_size_locked();
        DEBUG_ASSERT(stream_size.has_value());
        original_stream_size = *stream_size;
      }
      const uint64_t stream_size_over_offset =
          ktl::max(original_stream_size, object_offset()) - object_offset();
      const uint64_t stream_size_limited_by_map_size = ktl::min(stream_size_over_offset, size());
      zx::result<fbl::RefPtr<StreamSizeManager>> result =
          StreamSizeManager::Create(stream_size_limited_by_map_size);
      if (result.is_error()) {
        return zx::error(result.error_value());
      }
      clone->SetUserStreamSize(ktl::move(*result));
    }
    // TODO(https://fxbug.dev/503042881) Support a more efficient deep copy.
    btree::BTree<vaddr_t, arch_mmu_flags_t> protection_ranges;
    for (auto [key, value] : rest_protection_ranges_locked()) {
      auto result = protection_ranges.insert(key, value);
      if (!result) {
        return zx::error(ZX_ERR_NO_MEMORY);
      }
    }

    // We created the clone starting at our object offset in the old object, so that makes the
    // equivalent start offset be 0 in the clone.
    writable = fbl::ImportFromRawPtr(rust_vm_mapping_create_with_ranges(
        parent_locked(), true, base(), size(), flags(), fbl::ExportToRawPtr(&clone), 0,
        first_region_arch_mmu_flags_locked(), &protection_ranges, mergeable_locked()));
    if (!writable) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    // First transfer any memory priority from the current mapping to the new mapping.
    AssertHeld(writable->lock_ref());
    AssertHeld(writable->region_lock_ref());
    // Use SplitOnUnmap=true because writable hasn't been activated yet.
    writable->SetMemoryPriorityLocked</*SplitOnUnmap=*/true>(memory_priority_locked());

    Guard<CriticalMutex> object_guard{writable->object_lock()};
    status = writable->object_locked()->AddMappingLocked(writable.get());
    if (status != ZX_OK) {
      writable->SetMemoryPriorityDefaultLockedObject</*SplitOnUnmap=*/true>();
      return zx::error(status);
    }

    AssertHeld(parent_locked()->lock_ref());
    AssertHeld(parent_locked()->region_lock_ref());
    parent_locked()->subregions_.ReplaceRegion(
        this, fbl::RefPtr<VmAddressRegionOrMapping>(writable.get()));
    writable->ActivateNoInsertLocked();
  }
  // Now acquire the original object lock and destroy ourself.
  {
    // Keep a refptr to the object so we know our lock remains valid.
    fbl::RefPtr<VmObject> object(object_locked());
    Guard<CriticalMutex> object_guard{object_lock()};
    zx_status_t status = DestroyLockedObject(DestroyUnmap::Yes, DestroyRemoveFromParent::No);
    ASSERT(status == ZX_OK);
  }
  return zx::ok(ktl::move(writable));
}
