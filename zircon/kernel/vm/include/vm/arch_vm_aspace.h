// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_ARCH_VM_ASPACE_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_ARCH_VM_ASPACE_H_

#include <stdint.h>
#include <sys/types.h>
#include <zircon/types.h>

#include <fbl/enum_bits.h>
#include <fbl/macros.h>

using arch_mmu_flags_t = uint8_t;
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_CACHED = (0u << 0);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_UNCACHED = (1u << 0);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_UNCACHED_DEVICE =
    (2u << 0);  // Only exists on some arches, otherwise UNCACHED
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_WRITE_COMBINING =
    (3u << 0);  // Only exists on some arches, otherwise UNCACHED
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_CACHE_MASK = (3u << 0);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_PERM_USER = (1u << 2);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_PERM_READ = (1u << 3);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_PERM_WRITE = (1u << 4);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_PERM_EXECUTE = (1u << 5);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_PERM_RWX_MASK =
    (ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE);
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_NS = (1u << 6);  // NON-SECURE
static constexpr arch_mmu_flags_t ARCH_MMU_FLAG_INVALID =
    (1u << 7);  // Indicates that flags are not specified

static constexpr arch_mmu_flags_t ARCH_ASPACE_FLAG_KERNEL = (1u << 0);
static constexpr arch_mmu_flags_t ARCH_ASPACE_FLAG_GUEST = (1u << 1);

constexpr bool arch_mmu_flags_uncached(arch_mmu_flags_t mmu_flags) {
  return (mmu_flags & (ARCH_MMU_FLAG_UNCACHED | ARCH_MMU_FLAG_UNCACHED_DEVICE)) != 0;
}

// Opaque handle to the Rust-owned `ArchVmAspace` (zircon/kernel/vm/arch_vm_aspace.rs).
//
// Only the methods still called from C++ are exposed here (`Unmap` in
// `zircon/kernel/vm/vm_object_paged.cc` and `Query` in `zircon/kernel/arch/riscv64/mp.cc`).
class ArchVmAspace {
 public:
  // Options for unmapping the given virtual address range.
  // ArchUnmapOptions::Enlarge controls whether the unmap region can be extended to be larger, or if
  // only the exact region may be unmapped. The unmap region might be extended, even if only
  // temporarily, if large pages need to be split.
  //
  // ArchUnmapOptions::Harvest requests that the accessed bit be harvested, and the page queues
  // updated.
  enum class ArchUnmapOptions : uint8_t {
    None = 0,
    Enlarge = (1u << 0),
    Harvest = (1u << 1),
  };

  zx_status_t Unmap(vaddr_t vaddr, size_t count, ArchUnmapOptions enlarge);
#ifdef __riscv
  zx_status_t Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags);
#endif

 private:
  ArchVmAspace() = delete;
  ~ArchVmAspace() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(ArchVmAspace);
};

FBL_ENABLE_ENUM_BITS(ArchVmAspace::ArchUnmapOptions)

extern "C" {
zx_status_t rust_arch_vm_aspace_unmap(ArchVmAspace* aspace, vaddr_t vaddr, size_t count,
                                      uint8_t enlarge);
#ifdef __riscv
zx_status_t rust_arch_vm_aspace_query(ArchVmAspace* aspace, vaddr_t vaddr, paddr_t* paddr,
                                      arch_mmu_flags_t* mmu_flags);
#endif
}  // extern "C"

inline zx_status_t ArchVmAspace::Unmap(vaddr_t vaddr, size_t count, ArchUnmapOptions enlarge) {
  return rust_arch_vm_aspace_unmap(this, vaddr, count, static_cast<uint8_t>(enlarge));
}
#ifdef __riscv
inline zx_status_t ArchVmAspace::Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags) {
  return rust_arch_vm_aspace_query(this, vaddr, paddr, mmu_flags);
}
#endif

// Per arch base class API to encapsulate routines for maintaining icache consistency.
class ArchVmICacheConsistencyManagerInterface {
 public:
  ArchVmICacheConsistencyManagerInterface() = default;
  virtual ~ArchVmICacheConsistencyManagerInterface() = default;

  // Indicate that the given kernel address range may have modified data. The given range is not
  // actually guaranteed to be synced until |Finish| is called. All aliases of the given range are
  // guaranteed to be consistent after |Finish|.
  virtual void SyncAddr(vaddr_t start, size_t len) = 0;

  // Perform any final synchronization operations. This may be used by an implementation to
  // efficiently batch operations, and no addresses should be considered actually synchronized
  // until this returns.
  // This is automatically called on destruction.
  virtual void Finish() = 0;
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_ARCH_VM_ASPACE_H_
