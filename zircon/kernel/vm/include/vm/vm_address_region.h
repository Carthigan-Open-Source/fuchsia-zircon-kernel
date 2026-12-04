// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <ktl/utility.h>
#include <vm/vm_aspace.h>
#include <vm/vm_object.h>

// Creation flags for VmAddressRegion and VmMappings

// When randomly allocating subregions, reduce sprawl by placing allocations
// near each other.
#define VMAR_FLAG_COMPACT (1 << 0)
// Request that the new region be at the specified offset in its parent region.
#define VMAR_FLAG_SPECIFIC (1 << 1)
// Like VMAR_FLAG_SPECIFIC, but permits overwriting existing mappings.  This
// flag will not overwrite through a subregion.
#define VMAR_FLAG_SPECIFIC_OVERWRITE (1 << 2)
// Allow VmMappings to be created inside the new region with the SPECIFIC or
// OFFSET_IS_UPPER_LIMIT flag.
#define VMAR_FLAG_CAN_MAP_SPECIFIC (1 << 3)
// When on a VmAddressRegion, allow VmMappings to be created inside the region
// with read permissions.  When on a VmMapping, controls whether or not the
// mapping can gain this permission.
#define VMAR_FLAG_CAN_MAP_READ (1 << 4)
// When on a VmAddressRegion, allow VmMappings to be created inside the region
// with write permissions.  When on a VmMapping, controls whether or not the
// mapping can gain this permission.
#define VMAR_FLAG_CAN_MAP_WRITE (1 << 5)
// When on a VmAddressRegion, allow VmMappings to be created inside the region
// with execute permissions.  When on a VmMapping, controls whether or not the
// mapping can gain this permission.
#define VMAR_FLAG_CAN_MAP_EXECUTE (1 << 6)
// Require that VMO backing the mapping is non-resizable.
#define VMAR_FLAG_REQUIRE_NON_RESIZABLE (1 << 7)
// Allow VMO backings that could result in faults.
#define VMAR_FLAG_ALLOW_FAULTS (1 << 8)
// Treat the offset as an upper limit when allocating a VMO or child VMAR.
#define VMAR_FLAG_OFFSET_IS_UPPER_LIMIT (1 << 9)
// Opt this VMAR out of certain debugging checks. This allows for kernel mappings that have a more
// dynamic management strategy, that the regular checks would otherwise spuriously trip on.
#define VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING (1 << 10)
// Memory accesses past the stream size rounded up to the page boundary will fault.
#define VMAR_FLAG_FAULT_BEYOND_STREAM_SIZE (1 << 11)

#define VMAR_CAN_RWX_FLAGS \
  (VMAR_FLAG_CAN_MAP_READ | VMAR_FLAG_CAN_MAP_WRITE | VMAR_FLAG_CAN_MAP_EXECUTE)

// forward declarations
class VmAddressRegionOrMapping;
class VmAddressRegion;
class VmMapping;

// A VmAddressRegion represents a contiguous region of the virtual address
// space.  It is partitioned by non-overlapping children of the following types:
// 1) child VmAddressRegion
// 2) child VmMapping (leaves that map VmObjects into the address space)
// 3) gaps (logical, not actually objects).
//
// VmAddressRegionOrMapping represents a tagged union of the two types.
//
// A VmAddressRegion/VmMapping may be in one of two states: ALIVE or DEAD.  If
// it is ALIVE, then the VmAddressRegion is a description of the virtual memory
// mappings of the address range it represents in its parent VmAspace.  If it is
// DEAD, then the VmAddressRegion is invalid and has no meaning.
//
// All VmAddressRegion and VmMapping state is protected by the aspace lock.
class alignas(8) VmAddressRegionOrMapping : public fbl::RefCounted<VmAddressRegionOrMapping>,
                                            public fbl::Recyclable<VmAddressRegionOrMapping> {
 public:
  // accessors
  vaddr_t base() const;
  size_t size() const;

 private:
  VmAddressRegionOrMapping() = delete;
  ~VmAddressRegionOrMapping() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmAddressRegionOrMapping);

  friend class fbl::Recyclable<VmAddressRegionOrMapping>;
  void fbl_recycle();
};

extern "C" {
void rust_vm_address_region_or_mapping_recycle(VmAddressRegionOrMapping* region_or_mapping);
vaddr_t rust_vm_address_region_or_mapping_base(const VmAddressRegionOrMapping* region_or_mapping);
size_t rust_vm_address_region_or_mapping_size(const VmAddressRegionOrMapping* region_or_mapping);
}

inline void VmAddressRegionOrMapping::fbl_recycle() {
  rust_vm_address_region_or_mapping_recycle(this);
}

inline vaddr_t VmAddressRegionOrMapping::base() const {
  return rust_vm_address_region_or_mapping_base(this);
}
inline size_t VmAddressRegionOrMapping::size() const {
  return rust_vm_address_region_or_mapping_size(this);
}

// A representation of a contiguous range of virtual address space
class VmAddressRegion final : public fbl::RefCounted<VmAddressRegion>,
                              public fbl::Recyclable<VmAddressRegion> {
 private:
  VmAddressRegion() = delete;
  ~VmAddressRegion() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmAddressRegion);

  friend class fbl::Recyclable<VmAddressRegion>;
  void fbl_recycle();
};

extern "C" {
void rust_vm_address_region_recycle(VmAddressRegion* vmar);
}

inline void VmAddressRegion::fbl_recycle() { rust_vm_address_region_recycle(this); }

// A representation of the mapping of a VMO into the address space
class VmMapping final {
 public:
  // accessors
  size_t size() const;

  // Accessors for VMO-mapping state
  // These can be read under either lock (both locks being held for writing).
  uint64_t object_offset() const;

 private:
  VmMapping() = delete;
  ~VmMapping() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmMapping);
};

extern "C" {
size_t rust_vm_mapping_size(const VmMapping* mapping);
uint64_t rust_vm_mapping_object_offset(const VmMapping* mapping);
}

inline size_t VmMapping::size() const { return rust_vm_mapping_size(this); }
inline uint64_t VmMapping::object_offset() const { return rust_vm_mapping_object_offset(this); }

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_
