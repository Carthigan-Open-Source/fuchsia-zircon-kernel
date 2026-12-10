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
// Only the methods still called from C++ are exposed here (`Query` in
// `zircon/kernel/arch/riscv64/mp.cc`).
class ArchVmAspace {
 public:
#ifdef __riscv
  zx_status_t Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags);
#endif

 private:
  ArchVmAspace() = delete;
  ~ArchVmAspace() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(ArchVmAspace);
};

#ifdef __riscv
extern "C" {
zx_status_t rust_arch_vm_aspace_query(ArchVmAspace* aspace, vaddr_t vaddr, paddr_t* paddr,
                                      arch_mmu_flags_t* mmu_flags);
}  // extern "C"

inline zx_status_t ArchVmAspace::Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags) {
  return rust_arch_vm_aspace_query(this, vaddr, paddr, mmu_flags);
}
#endif

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_ARCH_VM_ASPACE_H_
