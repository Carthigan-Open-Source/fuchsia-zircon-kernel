// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_

// RISC-V arch-specific declarations for VmAspace implementation.

#include <lib/page/size.h>
#include <zircon/types.h>

#include <arch/riscv64/aspace-constants.h>
#include <arch/riscv64/mmu.h>
#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>

enum class Riscv64AspaceType : uint8_t {
  kUser,    // Userspace address space.
  kKernel,  // Kernel address space.
  kGuest,   // Second-stage address space.
};

using Riscv64AspaceState =
    OpaqueStorage<kRiscv64ArchVmAspaceStateSize, kRiscv64ArchVmAspaceStateAlign>;
using Riscv64ICacheState = OpaqueStorage<kRiscv64VmICacheConsistencyManagerStateSize,
                                         kRiscv64VmICacheConsistencyManagerStateAlign>;

// Every `aspace` argument is the C++ object's `rust_aspace_` storage.
extern "C" {
void rust_riscv64_aspace_construct(Riscv64AspaceState* aspace, size_t base, size_t size,
                                   Riscv64AspaceType type,
                                   ArchVmAspaceInterface::page_alloc_fn_t paf);
void rust_riscv64_aspace_destruct(Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_destroy(Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_map(Riscv64AspaceState* aspace, size_t vaddr, const paddr_t* phys,
                                    size_t count, arch_mmu_flags_t mmu_flags,
                                    ArchVmAspaceInterface::ExistingEntryAction existing_action);
zx_status_t rust_riscv64_aspace_map_contiguous(Riscv64AspaceState* aspace, size_t vaddr,
                                               paddr_t paddr, size_t count,
                                               arch_mmu_flags_t mmu_flags);
zx_status_t rust_riscv64_aspace_unmap(Riscv64AspaceState* aspace, size_t vaddr, size_t count,
                                      uint8_t enlarge);
zx_status_t rust_riscv64_aspace_protect(Riscv64AspaceState* aspace, size_t vaddr, size_t count,
                                        arch_mmu_flags_t mmu_flags, uint8_t enlarge);
zx_status_t rust_riscv64_aspace_harvest_accessed(Riscv64AspaceState* aspace, size_t vaddr,
                                                 size_t count,
                                                 ArchVmAspaceInterface::TerminalAction terminal);
zx_status_t rust_riscv64_aspace_mark_accessed(Riscv64AspaceState* aspace, size_t vaddr,
                                              size_t count);
zx_status_t rust_riscv64_aspace_query(Riscv64AspaceState* aspace, size_t vaddr, paddr_t* paddr,
                                      arch_mmu_flags_t* mmu_flags);
paddr_t rust_riscv64_aspace_arch_table_phys(const Riscv64AspaceState* aspace);
uint16_t rust_riscv64_aspace_asid(const Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_init(Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_init_shared(Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_init_restricted(Riscv64AspaceState* aspace);
zx_status_t rust_riscv64_aspace_init_unified(Riscv64AspaceState* aspace, Riscv64AspaceState* shared,
                                             Riscv64AspaceState* restricted);
void rust_riscv64_aspace_context_switch(Riscv64AspaceState* old, Riscv64AspaceState* new_aspace);
bool rust_riscv64_aspace_accessed_since_last_check(Riscv64AspaceState* aspace, bool clear);
size_t rust_riscv64_aspace_pick_spot(Riscv64AspaceState* aspace, size_t base, size_t end,
                                     size_t align, size_t size, arch_mmu_flags_t mmu_flags);
Riscv64AspaceType rust_riscv64_aspace_type_from_flags(arch_mmu_flags_t mmu_flags);

void rust_riscv64_icache_sync_addr(Riscv64ICacheState& state, vaddr_t start, size_t len);
void rust_riscv64_icache_finish(Riscv64ICacheState& state);
}  // extern "C"

// The Rust side mirrors these as `#[repr(u8)]` enums and they are passed across the
// FFI boundary unconverted, so their widths are part of the ABI.  A scoped enum with
// no fixed underlying type would be `int`.
static_assert(sizeof(Riscv64AspaceType) == 1);
static_assert(sizeof(ArchVmAspaceInterface::ExistingEntryAction) == 1);
static_assert(sizeof(ArchVmAspaceInterface::TerminalAction) == 1);

class Riscv64ArchVmAspace final : public ArchVmAspaceInterface {
 public:
  Riscv64ArchVmAspace(vaddr_t base, size_t size, Riscv64AspaceType type,
                      page_alloc_fn_t test_paf = nullptr) {
    rust_riscv64_aspace_construct(&rust_aspace_, base, size, type, test_paf);
  }
  Riscv64ArchVmAspace(vaddr_t base, size_t size, arch_mmu_flags_t mmu_flags,
                      page_alloc_fn_t test_paf = nullptr) {
    rust_riscv64_aspace_construct(&rust_aspace_, base, size,
                                  rust_riscv64_aspace_type_from_flags(mmu_flags), test_paf);
  }
  virtual ~Riscv64ArchVmAspace() { rust_riscv64_aspace_destruct(&rust_aspace_); }

  Riscv64ArchVmAspace(const Riscv64ArchVmAspace&) = delete;
  Riscv64ArchVmAspace& operator=(const Riscv64ArchVmAspace&) = delete;

  using ArchVmAspaceInterface::page_alloc_fn_t;

  // See comments on `ArchVmAspaceInterface` where these methods are declared.
  zx_status_t Init() override { return rust_riscv64_aspace_init(&rust_aspace_); }
  zx_status_t InitShared() override { return rust_riscv64_aspace_init_shared(&rust_aspace_); }
  zx_status_t InitRestricted() override {
    return rust_riscv64_aspace_init_restricted(&rust_aspace_);
  }
  zx_status_t InitUnified(ArchVmAspaceInterface& shared,
                          ArchVmAspaceInterface& restricted) override {
    auto& shared_aspace = static_cast<Riscv64ArchVmAspace&>(shared);
    auto& restricted_aspace = static_cast<Riscv64ArchVmAspace&>(restricted);
    return rust_riscv64_aspace_init_unified(&rust_aspace_, &shared_aspace.rust_aspace_,
                                            &restricted_aspace.rust_aspace_);
  }

  void DisableUpdates() override {
    // TODO-rvbringup: add machinery for this and the update checker logic
  }

  zx_status_t Destroy() override {
    // Tears down the page tables and releases the ASID.  The Rust aspace object
    // itself is dropped by the destructor.
    return rust_riscv64_aspace_destroy(&rust_aspace_);
  }

  // main methods
  zx_status_t Map(vaddr_t vaddr, const paddr_t* phys, size_t count, arch_mmu_flags_t mmu_flags,
                  ExistingEntryAction existing_action) override {
    return rust_riscv64_aspace_map(&rust_aspace_, vaddr, phys, count, mmu_flags, existing_action);
  }
  zx_status_t MapContiguous(vaddr_t vaddr, paddr_t paddr, size_t count,
                            arch_mmu_flags_t mmu_flags) override {
    return rust_riscv64_aspace_map_contiguous(&rust_aspace_, vaddr, paddr, count, mmu_flags);
  }

  zx_status_t Unmap(vaddr_t vaddr, size_t count, ArchUnmapOptions enlarge) override {
    return rust_riscv64_aspace_unmap(&rust_aspace_, vaddr, count, static_cast<uint8_t>(enlarge));
  }
  // riscv does not document any restrictions on manipulating page tables such that duplicate TLB
  // entries could exist, as long as sfence.vma gets called, so unmap is safe to split large pages
  // without enlarging.
  bool UnmapOnlyEnlargeOnOom() const override { return true; }

  zx_status_t Protect(vaddr_t vaddr, size_t count, arch_mmu_flags_t mmu_flags,
                      ArchUnmapOptions enlarge) override {
    return rust_riscv64_aspace_protect(&rust_aspace_, vaddr, count, mmu_flags,
                                       static_cast<uint8_t>(enlarge));
  }

  zx_status_t Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags) override {
    return rust_riscv64_aspace_query(&rust_aspace_, vaddr, paddr, mmu_flags);
  }

  vaddr_t PickSpot(vaddr_t base, vaddr_t end, vaddr_t align, size_t size,
                   arch_mmu_flags_t mmu_flags) override {
    return rust_riscv64_aspace_pick_spot(&rust_aspace_, base, end, align, size, mmu_flags);
  }

  zx_status_t MarkAccessed(vaddr_t vaddr, size_t count) override {
    return rust_riscv64_aspace_mark_accessed(&rust_aspace_, vaddr, count);
  }

  zx_status_t HarvestAccessed(vaddr_t vaddr, size_t count, NonTerminalAction non_terminal_action,
                              TerminalAction terminal_action) override {
    return rust_riscv64_aspace_harvest_accessed(&rust_aspace_, vaddr, count, terminal_action);
  }

  bool AccessedSinceLastCheck(bool clear) override {
    return rust_riscv64_aspace_accessed_since_last_check(&rust_aspace_, clear);
  }

  paddr_t arch_table_phys() const override {
    return rust_riscv64_aspace_arch_table_phys(&rust_aspace_);
  }
  uint16_t asid() const { return rust_riscv64_aspace_asid(&rust_aspace_); }

  static void ContextSwitch(Riscv64ArchVmAspace* from, Riscv64ArchVmAspace* to) {
    rust_riscv64_aspace_context_switch(from ? &from->rust_aspace_ : nullptr,
                                       to ? &to->rust_aspace_ : nullptr);
  }

  static constexpr bool HasNonTerminalAccessedFlag() { return false; }

  static constexpr vaddr_t NextUserPageTableOffset(vaddr_t va) {
    // Work out the virtual address the next page table would start at by first masking the va down
    // to determine its index, then adding 1 and turning it back into a virtual address.
    const uint pt_bits = (kPageShift - 3);
    const uint page_pt_shift = kPageShift + pt_bits;
    return ((va >> page_pt_shift) + 1) << page_pt_shift;
  }

 private:
  // The Rust `Riscv64ArchVmAspace` that backs this object, constructed in place by
  // the constructor and dropped by the destructor.  Opaque to C++: every operation
  // forwards to `rust_riscv64_aspace_*`.
  Riscv64AspaceState rust_aspace_;
};

class Riscv64VmICacheConsistencyManager final : public ArchVmICacheConsistencyManagerInterface {
 public:
  Riscv64VmICacheConsistencyManager() = default;
  ~Riscv64VmICacheConsistencyManager() override { Finish(); }
  void SyncAddr(vaddr_t start, size_t len) override {
    rust_riscv64_icache_sync_addr(rust_state_, start, len);
  }
  void Finish() override { rust_riscv64_icache_finish(rust_state_); }

  void* rust_state() { return &rust_state_; }

 private:
  Riscv64ICacheState rust_state_ = {};
};

using ArchVmAspace = Riscv64ArchVmAspace;
using ArchVmICacheConsistencyManager = Riscv64VmICacheConsistencyManager;
#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_
