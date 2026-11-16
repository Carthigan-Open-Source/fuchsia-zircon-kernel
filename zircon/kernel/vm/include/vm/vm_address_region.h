// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_

#include <lib/btree.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/canary.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/intrusive_wavl_tree.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>
#include <vm/vm_address_region_observer.h>
#include <vm/vm_aspace.h>
#include <vm/vm_constants.h>
#include <vm/vm_cow_pages.h>
#include <vm/vm_object.h>
#include <vm/vm_page_list.h>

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

enum class VmAddressRegionOpChildren : bool {
  Yes,
  No,
};

// forward declarations
class VmAddressRegionOrMapping;
class VmAddressRegion;
class VmMapping;

extern "C" {
void* cpp_vm_address_region_or_mapping_state(VmAddressRegionOrMapping* region_or_mapping);
void* cpp_vm_address_region_state(VmAddressRegion* vmar);
void* cpp_vm_mapping_state(VmMapping* mapping);
}

class MultiPageRequest;

// A VmAddressRegion represents a contiguous region of the virtual address
// space.  It is partitioned by non-overlapping children of the following types:
// 1) child VmAddressRegion
// 2) child VmMapping (leafs that map VmObjects into the address space)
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
class VmAddressRegionOrMapping : public fbl::Recyclable<VmAddressRegionOrMapping> {
 public:
  void AddRef() const;
  bool Release() const;
  void Adopt() const;

  // If a VMO-mapping, unmap all pages and remove dependency on vm object it has a ref to.
  // Otherwise recursively destroy child VMARs and transition to the DEAD state.
  //
  // Returns ZX_OK on success, ZX_ERR_BAD_STATE if already dead, and other
  // values on error (typically unmap failure).
  zx_status_t Destroy();

  // accessors
  vaddr_t base() const;
  size_t size() const;
  uint32_t flags() const;
  const fbl::RefPtr<VmAspace>& aspace() const;

  // Subtype information and safe down-casting
  bool is_mapping() const;
  fbl::RefPtr<VmAddressRegion> as_vm_address_region();
  fbl::RefPtr<VmMapping> as_vm_mapping();

  // Expose our backing lock for annotation purposes.
  Lock<CriticalMutex>* lock() const TA_RET_CAP(aspace()->lock()) { return aspace()->lock(); }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(aspace()->lock()) {
    return aspace()->lock_ref();
  }
  Lock<CriticalMutex>* region_lock() const TA_RET_CAP(aspace()->region_lock()) {
    return aspace()->region_lock();
  }
  Lock<CriticalMutex>& region_lock_ref() const TA_RET_CAP(aspace()->region_lock()) {
    return aspace()->region_lock_ref();
  }

 private:
  friend class fbl::Recyclable<VmAddressRegionOrMapping>;
  friend void* ::cpp_vm_address_region_or_mapping_state(VmAddressRegionOrMapping*);
  void fbl_recycle();

 protected:
  // destructor, should only be invoked from fbl_recycle
  ~VmAddressRegionOrMapping();
  friend fbl::RefPtr<VmAddressRegionOrMapping>;

  VmAddressRegionOrMapping(vaddr_t base, size_t size, uint32_t flags, VmAspace* aspace,
                           VmAddressRegion* parent, bool is_mapping);

  zx_status_t DestroyLocked() TA_REQ(lock()) TA_REQ(region_lock());

  OpaqueStorage<kVmAddressRegionOrMappingStateSize, kVmAddressRegionOrMappingStateAlign>
      opaque_storage_;
};

extern "C" {
void rust_vm_address_region_or_mapping_state_init(void* storage, vaddr_t base, size_t size,
                                                  uint32_t flags, VmAspace* aspace,
                                                  VmAddressRegion* parent, bool is_mapping);
void rust_vm_address_region_or_mapping_destruct(VmAddressRegionOrMapping* region_or_mapping);
void rust_vm_address_region_or_mapping_recycle(VmAddressRegionOrMapping* region_or_mapping);
zx_status_t rust_vm_address_region_or_mapping_destroy(VmAddressRegionOrMapping* region_or_mapping);
zx_status_t rust_vm_address_region_or_mapping_destroy_locked(
    VmAddressRegionOrMapping* region_or_mapping);
vaddr_t rust_vm_address_region_or_mapping_base(const VmAddressRegionOrMapping* region_or_mapping);
size_t rust_vm_address_region_or_mapping_size(const VmAddressRegionOrMapping* region_or_mapping);
uint32_t rust_vm_address_region_or_mapping_flags(const VmAddressRegionOrMapping* region_or_mapping);
const fbl::RefPtr<VmAspace>* rust_vm_address_region_or_mapping_aspace(
    const VmAddressRegionOrMapping* region_or_mapping);
VmAddressRegion* rust_vm_address_region_or_mapping_as_vm_address_region(
    VmAddressRegionOrMapping* region_or_mapping);
VmMapping* rust_vm_address_region_or_mapping_as_vm_mapping(
    VmAddressRegionOrMapping* region_or_mapping);
bool rust_vm_address_region_or_mapping_is_mapping(
    const VmAddressRegionOrMapping* region_or_mapping);
fbl::RefCounted<VmAddressRegionOrMapping>* rust_vm_address_region_or_mapping_ref_counted(
    const VmAddressRegionOrMapping* region_or_mapping);
}

inline VmAddressRegionOrMapping::VmAddressRegionOrMapping(vaddr_t base, size_t size, uint32_t flags,
                                                          VmAspace* aspace, VmAddressRegion* parent,
                                                          bool is_mapping) {
  rust_vm_address_region_or_mapping_state_init(&opaque_storage_, base, size, flags, aspace, parent,
                                               is_mapping);
}
inline VmAddressRegionOrMapping::~VmAddressRegionOrMapping() {
  rust_vm_address_region_or_mapping_destruct(this);
}
inline void VmAddressRegionOrMapping::fbl_recycle() {
  rust_vm_address_region_or_mapping_recycle(this);
}
inline zx_status_t VmAddressRegionOrMapping::Destroy() {
  return rust_vm_address_region_or_mapping_destroy(this);
}
inline zx_status_t VmAddressRegionOrMapping::DestroyLocked() {
  return rust_vm_address_region_or_mapping_destroy_locked(this);
}
inline void VmAddressRegionOrMapping::AddRef() const {
  rust_vm_address_region_or_mapping_ref_counted(this)->AddRef();
}
inline bool VmAddressRegionOrMapping::Release() const {
  return rust_vm_address_region_or_mapping_ref_counted(this)->Release();
}
inline void VmAddressRegionOrMapping::Adopt() const {
  rust_vm_address_region_or_mapping_ref_counted(this)->Adopt();
}

inline vaddr_t VmAddressRegionOrMapping::base() const {
  return rust_vm_address_region_or_mapping_base(this);
}
inline size_t VmAddressRegionOrMapping::size() const {
  return rust_vm_address_region_or_mapping_size(this);
}
inline uint32_t VmAddressRegionOrMapping::flags() const {
  return rust_vm_address_region_or_mapping_flags(this);
}
inline const fbl::RefPtr<VmAspace>& VmAddressRegionOrMapping::aspace() const {
  return *rust_vm_address_region_or_mapping_aspace(this);
}
inline bool VmAddressRegionOrMapping::is_mapping() const {
  return rust_vm_address_region_or_mapping_is_mapping(this);
}

using VmAddressRegionSubregions =
    btree::BTree<vaddr_t, fbl::RefPtr<VmAddressRegionOrMapping>, VmAddressRegionObserver>;

using VmMappingProtectionRanges = btree::BTree<vaddr_t, arch_mmu_flags_t>;

extern "C" {
void cpp_vm_address_region_destruct(VmAddressRegion* vmar);
VmAddressRegionSubregions* cpp_vm_address_region_subregions(VmAddressRegion* vmar);
VmMappingProtectionRanges* cpp_vm_mapping_rest_protection_ranges(VmMapping* mapping);
const VmMappingProtectionRanges* cpp_vm_mapping_rest_protection_ranges_const(
    const VmMapping* mapping);
}

// A representation of a contiguous range of virtual address space
class VmAddressRegion final : public VmAddressRegionOrMapping,
                              public fbl::Recyclable<VmAddressRegion> {
 public:
  // Creates a root region.  This will span the entire aspace
  static zx_status_t CreateRootLocked(VmAspace& aspace, uint32_t vmar_flags,
                                      fbl::RefPtr<VmAddressRegion>* out)
      TA_REQ(aspace.region_lock()) TA_REQ(aspace.lock());
  // Creates a subregion of this region
  zx_status_t CreateSubVmar(size_t offset, size_t size, uint8_t align_pow2, uint32_t vmar_flags,
                            const char* name, fbl::RefPtr<VmAddressRegion>* out);
  // Creates a VmMapping within this region. To avoid leaks, this should be paired with a call to
  // VmMapping::Destroy if desired; dropping `MapResult::mapping` will *not* destroy the mapping.
  struct MapResult {
    // This will never be null
    fbl::RefPtr<VmMapping> mapping;
    // Represents the virtual address of |mapping| at the time of creation, which is equivalent to
    // |mapping->base_locking()|.
    vaddr_t base;
  };
  zx::result<MapResult> CreateVmMapping(size_t mapping_offset, size_t size, uint8_t align_pow2,
                                        uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo,
                                        uint64_t vmo_offset, arch_mmu_flags_t arch_mmu_flags,
                                        const char* name);

  // Finds the child region that contains the given addr.  If addr is in a gap,
  // returns nullptr.  This is a non-recursive search.
  fbl::RefPtr<VmAddressRegionOrMapping> FindRegion(vaddr_t addr);

  // Change protections on a subset of the region of memory in the containing
  // address space. If the requested range overlaps with a subregion and op_children is No,
  // Protect() will fail, otherwise the mapping permissions in the sub-region may only be reduced.
  zx_status_t Protect(vaddr_t base, size_t size, arch_mmu_flags_t new_arch_mmu_flags,
                      VmAddressRegionOpChildren op_children);

  // Reserve a memory region within this VMAR. This region is already mapped in the page table with
  // |arch_mmu_flags|. VMAR should create a VmMapping for this region even though no physical pages
  // need to be allocated for this region.
  zx_status_t ReserveSpace(const char* name, vaddr_t base, size_t size,
                           arch_mmu_flags_t arch_mmu_flags);

  bool has_parent() const;

  // Recursively compute the amount of attributed memory within this region
  using AttributionCounts = VmObject::AttributionCounts;
  AttributionCounts GetAttributedMemory() const;

 protected:
  friend class VmAspace;
  friend lazy_init::Access;

  // Should be considered private and Create...() should be used instead.
  VmAddressRegion(vaddr_t base, size_t size, uint32_t vmar_flags, VmAspace* aspace,
                  VmAddressRegion* parent, const char* name, size_t name_len);

  ~VmAddressRegion();
  friend void ::cpp_vm_address_region_destruct(VmAddressRegion*);
  friend void* ::cpp_vm_address_region_state(VmAddressRegion*);
  friend VmAddressRegionSubregions* ::cpp_vm_address_region_subregions(VmAddressRegion*);

 private:
  friend class fbl::Recyclable<VmAddressRegion>;
  void fbl_recycle();

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmAddressRegion);

  OpaqueStorage<kVmAddressRegionStateSize, kVmAddressRegionStateAlign> opaque_storage_;

  // list of memory regions, indexed by base address.
  VmAddressRegionSubregions subregions_ TA_GUARDED(lock()) TA_GUARDED(region_lock());
};

extern "C" {
void rust_vm_address_region_state_init(void* storage, const char* name, size_t name_len);
void rust_vm_address_region_destruct(void* storage);
bool rust_vm_address_region_has_parent(const VmAddressRegion* vmar);
zx_status_t rust_vm_address_region_create_root_locked(VmAspace* aspace, uint32_t vmar_flags,
                                                      VmAddressRegion** out);
zx_status_t rust_vm_address_region_reserve_space(VmAddressRegion* vmar, const char* name,
                                                 vaddr_t base, size_t size,
                                                 arch_mmu_flags_t arch_mmu_flags);
zx_status_t rust_vm_address_region_create_sub_vmar(VmAddressRegion* vmar, size_t offset,
                                                   size_t size, uint8_t align_pow2,
                                                   uint32_t vmar_flags, const char* name,
                                                   VmAddressRegion** out);
zx_status_t rust_vm_address_region_create_vm_mapping(VmAddressRegion* vmar, size_t mapping_offset,
                                                     size_t size, uint8_t align_pow2,
                                                     uint32_t vmar_flags, VmObject* vmo,
                                                     uint64_t vmo_offset,
                                                     arch_mmu_flags_t arch_mmu_flags,
                                                     vaddr_t* out_base, VmMapping** out_mapping);
void rust_vm_address_region_recycle(VmAddressRegion* vmar);
zx_status_t rust_vm_address_region_protect(VmAddressRegion* vmar, vaddr_t base, size_t size,
                                           arch_mmu_flags_t new_arch_mmu_flags,
                                           VmAddressRegionOpChildren op_children);
VmAddressRegion* rust_vm_address_region_kernel_root_init(VmAspace* kernel_aspace);
VmAddressRegionOrMapping* rust_vm_address_region_find_region(VmAddressRegion* vmar, vaddr_t addr);
void rust_vm_address_region_get_attributed_memory(const VmAddressRegion* vmar,
                                                  VmObject::AttributionCounts* out_counts);
}

inline VmAddressRegion::VmAddressRegion(vaddr_t base, size_t size, uint32_t vmar_flags,
                                        VmAspace* aspace, VmAddressRegion* parent, const char* name,
                                        size_t name_len)
    : VmAddressRegionOrMapping(base, size, vmar_flags, aspace, parent, false) {
  rust_vm_address_region_state_init(&opaque_storage_, name, name_len);
}
inline VmAddressRegion::~VmAddressRegion() { rust_vm_address_region_destruct(&opaque_storage_); }
inline void VmAddressRegion::fbl_recycle() { rust_vm_address_region_recycle(this); }
inline zx_status_t VmAddressRegion::CreateRootLocked(VmAspace& aspace, uint32_t vmar_flags,
                                                     fbl::RefPtr<VmAddressRegion>* out) {
  VmAddressRegion* vmar;
  zx_status_t status = rust_vm_address_region_create_root_locked(&aspace, vmar_flags, &vmar);
  if (status != ZX_OK) {
    return status;
  }
  *out = fbl::ImportFromRawPtr(vmar);
  return ZX_OK;
}
inline zx_status_t VmAddressRegion::CreateSubVmar(size_t offset, size_t size, uint8_t align_pow2,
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
inline zx::result<VmAddressRegion::MapResult> VmAddressRegion::CreateVmMapping(
    size_t mapping_offset, size_t size, uint8_t align_pow2, uint32_t vmar_flags,
    fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset, arch_mmu_flags_t arch_mmu_flags,
    const char* /*name*/) {
  vaddr_t base;
  VmMapping* mapping;
  zx_status_t status = rust_vm_address_region_create_vm_mapping(
      this, mapping_offset, size, align_pow2, vmar_flags, fbl::ExportToRawPtr(&vmo), vmo_offset,
      arch_mmu_flags, &base, &mapping);
  if (status != ZX_OK) {
    return zx::error{status};
  }
  return zx::ok(MapResult{.mapping = fbl::ImportFromRawPtr(mapping), .base = base});
}
inline fbl::RefPtr<VmAddressRegionOrMapping> VmAddressRegion::FindRegion(vaddr_t addr) {
  return fbl::ImportFromRawPtr(rust_vm_address_region_find_region(this, addr));
}
inline VmAddressRegion::AttributionCounts VmAddressRegion::GetAttributedMemory() const {
  AttributionCounts counts;
  rust_vm_address_region_get_attributed_memory(this, &counts);
  return counts;
}
inline zx_status_t VmAddressRegion::Protect(vaddr_t base, size_t size,
                                            arch_mmu_flags_t new_arch_mmu_flags,
                                            VmAddressRegionOpChildren op_children) {
  return rust_vm_address_region_protect(this, base, size, new_arch_mmu_flags, op_children);
}
inline zx_status_t VmAddressRegion::ReserveSpace(const char* name, vaddr_t base, size_t size,
                                                 arch_mmu_flags_t arch_mmu_flags) {
  return rust_vm_address_region_reserve_space(this, name, base, size, arch_mmu_flags);
}
inline bool VmAddressRegion::has_parent() const { return rust_vm_address_region_has_parent(this); }

extern "C" {
void cpp_vm_mapping_destruct(VmMapping* mapping);
}

// A representation of the mapping of a VMO into the address space
class VmMapping final : public VmAddressRegionOrMapping, public fbl::Recyclable<VmMapping> {
 public:
  enum class Mergeable : bool { YES = true, NO = false };

  // Accessors for VMO-mapping state
  // These can be read under either lock (both locks being held for writing).
  arch_mmu_flags_t arch_mmu_flags_locked(vaddr_t offset) const TA_REQ(lock());
  uint64_t object_offset() const;

  // Convenience wrapper for VmObject::DecommitRange() with the necessary
  // offset modification and locking.
  zx_status_t DecommitRange(size_t offset, size_t len) TA_EXCL(lock());

  // Map in pages from the underlying vm object, optionally committing pages as it goes.
  // |ignore_existing| controls whether existing hardware mappings in the specified range should be
  // ignored or treated as an error. |ignore_existing| should only be set to true for user mappings
  // where populating mappings may already be racy with multiple threads, and where we are already
  // tolerant of mappings being arbitrarily created and destroyed.
  zx_status_t MapRange(size_t offset, size_t len, bool commit, bool ignore_existing = false)
      TA_EXCL(lock());

  using AttributionCounts = VmObject::AttributionCounts;
  AttributionCounts GetAttributedMemory() const;

  // Unlocked convenience wrapper of UnmapLocked for testing.
  zx_status_t DebugUnmap(vaddr_t base, size_t size) TA_EXCL(lock());

  // Unlocked convenience wrapper of ProtectLocked for testing.
  zx_status_t DebugProtect(vaddr_t base, size_t size, arch_mmu_flags_t new_arch_mmu_flags)
      TA_EXCL(lock());

  // Convenience wrapper around `VmMapping::page_fault` that can be called with the aspace lock
  // held and will never return ZX_ERR_UNAVAILABLE.
  ktl::pair<zx_status_t, uint32_t> PageFaultLocked(vaddr_t va, uint pf_flags,
                                                   size_t additional_pages,
                                                   MultiPageRequest* page_request) TA_REQ(lock());

  // Apis intended for use by VmObject

  // |assert_object_lock| exists to satisfy clang capability analysis since there are circumstances
  // when the object lock is actually being held, but it was not acquired by dereferencing the
  // object. In this scenario we need to explain to the analysis that the lock held is actually the
  // same as the object lock, and even though we otherwise have no intention of using the object,
  // the only way to do this is to notionally dereferencing it to compare the lock.
  // Since this is asserting that the lock is held, and not just returning a reference to the lock,
  // this method is logically correct since the object pointer itself is only modified if the
  // object lock is held.
  void assert_object_lock() const TA_ASSERT(object_locked()->lock()) TA_NO_THREAD_SAFETY_ANALYSIS {
    AssertHeld(object_locked()->lock_ref());
  }

  enum UnmapOptions : uint8_t {
    kNone = 0u,
    OnlyHasZeroPages = (1u << 0),
    Harvest = (1u << 1),
  };

  // Unmap any pages that map the passed in vmo range from the arch aspace.
  // May not intersect with this range.
  // If |only_has_zero_pages| is true then the caller is asserting that it knows that any mappings
  // in the region will only be for the shared zero page.
  void AspaceUnmapLockedObject(uint64_t offset, uint64_t len, UnmapOptions options) const
      TA_REQ(object_locked()->lock());

  // Removes any writeable mappings for the passed in vmo range from the arch aspace.
  // May fall back to unmapping pages from the arch aspace if necessary.
  void AspaceRemoveWriteLockedObject(uint64_t offset, uint64_t len) const
      TA_REQ(object_locked()->lock());

  // Checks if this is a kernel mapping within the given VMO range, which would be an error to be
  // unpinning.
  void AspaceDebugUnpinLockedObject(uint64_t offset, uint64_t len) const
      TA_REQ(object_locked()->lock());

  // Marks this mapping as being a candidate for merging, and will immediately attempt to merge with
  // any neighboring mappings. Making a mapping mergeable essentially indicates that you will no
  // longer use this specific VmMapping instance to refer to the referenced region, and will access
  // the region via the parent vmar in the future, and so the region merely needs to remain valid
  // through some VmMapping.
  // For this the function requires you to hand in your last remaining refptr to the mapping.
  static void MarkMergeable(fbl::RefPtr<VmMapping> mapping);

  // The maximum number of pages that a page fault can optimistically extend the fault to include.
  // This is defined and exposed here for the purposes of unittests.
  static constexpr uint64_t kPageFaultMaxOptimisticPages = kVmMappingPageFaultMaxOptimisticPages;

 protected:
  ~VmMapping();
  friend void ::cpp_vm_mapping_destruct(VmMapping*);
  friend void* ::cpp_vm_mapping_state(VmMapping*);
  friend VmMappingProtectionRanges* ::cpp_vm_mapping_rest_protection_ranges(VmMapping*);
  friend const VmMappingProtectionRanges* ::cpp_vm_mapping_rest_protection_ranges_const(
      const VmMapping*);

 private:
  friend class fbl::Recyclable<VmMapping>;
  friend lazy_init::Access;
  void fbl_recycle();

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmMapping);

  OpaqueStorage<kVmMappingStateSize, kVmMappingStateAlign> opaque_storage_;

  const fbl::RefPtr<VmObject>& object_locked() const TA_REQ(lock());

  // private constructors, use VmAddressRegion::Create...() instead
  VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
            uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
            arch_mmu_flags_t arch_mmu_flags, Mergeable mergeable);
  VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
            uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
            arch_mmu_flags_t first_mmu_flags, btree::BTree<vaddr_t, arch_mmu_flags_t>&& ranges,
            Mergeable mergeable);

  // The protection flags of this mapping are tracked as a series of contiguous
  // virtual address ranges. Since the base address of the mapping is known (`base()`),
  // we only need to store the flags for the first range, and then the start address
  // and flags for any subsequent ranges where the protections change.
  //
  // The first region's flags are the MMU flags for the interval starting
  // exactly at `base()`. If `protection_ranges_` is empty, these flags apply to the
  // entire mapping: [base(), base() + size()).
  //
  // `protection_ranges_` is a B-Tree that records any transitions in protection.
  // Each entry consists of a `vaddr_t` key and an `arch_mmu_flags_t` value.
  // A node (addr, flags) means that the range starting at `addr` has the protections
  // `flags`, up until the address of the next node in the tree, or `base() + size()`
  // if it is the last node.
  //
  // This can be read with either lock held, but requires both locks to write it.
  btree::BTree<vaddr_t, arch_mmu_flags_t> rest_protection_ranges_ TA_GUARDED(lock())
      TA_GUARDED(object_locked()->lock());
};

extern "C" {
void rust_vm_mapping_state_init(void* storage, VmObject* vmo, uint64_t vmo_offset,
                                arch_mmu_flags_t first_mmu_flags, bool private_clone,
                                VmMapping::Mergeable mergeable);
void rust_vm_mapping_destruct(VmMapping* mapping);
const fbl::RefPtr<VmObject>* rust_vm_mapping_object(const VmMapping* mapping);
uint64_t rust_vm_mapping_object_offset(const VmMapping* mapping);
arch_mmu_flags_t rust_vm_mapping_arch_mmu_flags_locked(const VmMapping* mapping, vaddr_t offset);
void rust_vm_mapping_recycle(VmMapping* mapping);
zx_status_t rust_vm_mapping_decommit_range(VmMapping* mapping, size_t offset, size_t len);
zx_status_t rust_vm_mapping_map_range(VmMapping* mapping, size_t offset, size_t len, bool commit,
                                      bool ignore_existing);
zx_status_t rust_vm_mapping_page_fault_locked(VmMapping* mapping, vaddr_t va, uint pf_flags,
                                              size_t additional_pages,
                                              MultiPageRequest* page_request, uint32_t* out_mapped);
zx_status_t rust_vm_mapping_debug_protect(VmMapping* mapping, vaddr_t base, size_t size,
                                          arch_mmu_flags_t new_arch_mmu_flags);
void rust_vm_mapping_aspace_unmap_locked_object(const VmMapping* mapping, uint64_t offset,
                                                uint64_t len, VmMapping::UnmapOptions options);
void rust_vm_mapping_aspace_remove_write_locked_object(const VmMapping* mapping, uint64_t offset,
                                                       uint64_t len);
void rust_vm_mapping_aspace_debug_unpin_locked_object(const VmMapping* mapping, uint64_t offset,
                                                      uint64_t len);
zx_status_t rust_vm_mapping_debug_unmap(VmMapping* mapping, vaddr_t base, size_t size);
void rust_vm_mapping_mark_mergeable(VmMapping* mapping);
void rust_vm_mapping_get_attributed_memory(const VmMapping* mapping,
                                           VmObject::AttributionCounts* out_counts);
}

inline VmMapping::VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
                            uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
                            arch_mmu_flags_t first_mmu_flags,
                            btree::BTree<vaddr_t, arch_mmu_flags_t>&& ranges, Mergeable mergeable)
    : VmAddressRegionOrMapping(base, size, vmar_flags, parent.aspace().get(), &parent, true),
      rest_protection_ranges_(ktl::move(ranges)) {
  rust_vm_mapping_state_init(&opaque_storage_, fbl::ExportToRawPtr(&vmo), vmo_offset,
                             first_mmu_flags, private_clone, mergeable);
}
inline VmMapping::VmMapping(VmAddressRegion& parent, bool private_clone, vaddr_t base, size_t size,
                            uint32_t vmar_flags, fbl::RefPtr<VmObject> vmo, uint64_t vmo_offset,
                            arch_mmu_flags_t arch_mmu_flags, Mergeable mergeable)
    : VmMapping(parent, private_clone, base, size, vmar_flags, ktl::move(vmo), vmo_offset,
                arch_mmu_flags, btree::BTree<vaddr_t, arch_mmu_flags_t>(), mergeable) {}
inline VmMapping::~VmMapping() { rust_vm_mapping_destruct(this); }
inline void VmMapping::fbl_recycle() { rust_vm_mapping_recycle(this); }
inline VmMapping::AttributionCounts VmMapping::GetAttributedMemory() const {
  AttributionCounts counts;
  rust_vm_mapping_get_attributed_memory(this, &counts);
  return counts;
}
inline zx_status_t VmMapping::DecommitRange(size_t offset, size_t len) {
  return rust_vm_mapping_decommit_range(this, offset, len);
}
inline const fbl::RefPtr<VmObject>& VmMapping::object_locked() const {
  return *rust_vm_mapping_object(this);
}
inline uint64_t VmMapping::object_offset() const { return rust_vm_mapping_object_offset(this); }
inline arch_mmu_flags_t VmMapping::arch_mmu_flags_locked(vaddr_t offset) const {
  return rust_vm_mapping_arch_mmu_flags_locked(this, offset);
}
inline ktl::pair<zx_status_t, uint32_t> VmMapping::PageFaultLocked(vaddr_t va, uint pf_flags,
                                                                   size_t additional_pages,
                                                                   MultiPageRequest* page_request) {
  __UNINITIALIZED uint32_t mapped;
  zx_status_t status = rust_vm_mapping_page_fault_locked(this, va, pf_flags, additional_pages,
                                                         page_request, &mapped);
  return {status, mapped};
}
inline zx_status_t VmMapping::MapRange(size_t offset, size_t len, bool commit,
                                       bool ignore_existing) {
  return rust_vm_mapping_map_range(this, offset, len, commit, ignore_existing);
}
inline zx_status_t VmMapping::DebugProtect(vaddr_t base, size_t size,
                                           arch_mmu_flags_t new_arch_mmu_flags) {
  return rust_vm_mapping_debug_protect(this, base, size, new_arch_mmu_flags);
}
inline void VmMapping::AspaceUnmapLockedObject(uint64_t offset, uint64_t len,
                                               UnmapOptions options) const {
  rust_vm_mapping_aspace_unmap_locked_object(this, offset, len, options);
}
inline void VmMapping::AspaceRemoveWriteLockedObject(uint64_t offset, uint64_t len) const {
  rust_vm_mapping_aspace_remove_write_locked_object(this, offset, len);
}
inline void VmMapping::AspaceDebugUnpinLockedObject(uint64_t offset, uint64_t len) const {
  rust_vm_mapping_aspace_debug_unpin_locked_object(this, offset, len);
}
inline zx_status_t VmMapping::DebugUnmap(vaddr_t base, size_t size) {
  return rust_vm_mapping_debug_unmap(this, base, size);
}
inline void VmMapping::MarkMergeable(fbl::RefPtr<VmMapping> mapping) {
  rust_vm_mapping_mark_mergeable(fbl::ExportToRawPtr(&mapping));
}

// Now that all the sub-classes are defined finish declaring some inline VmAddressRegionOrMapping
// methods.
inline fbl::RefPtr<VmAddressRegion> VmAddressRegionOrMapping::as_vm_address_region() {
  return fbl::RefPtr<VmAddressRegion>(rust_vm_address_region_or_mapping_as_vm_address_region(this));
}

inline fbl::RefPtr<VmMapping> VmAddressRegionOrMapping::as_vm_mapping() {
  return fbl::RefPtr<VmMapping>(rust_vm_address_region_or_mapping_as_vm_mapping(this));
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ADDRESS_REGION_H_
