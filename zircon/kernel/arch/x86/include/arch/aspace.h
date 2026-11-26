// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_

#include <lib/page/size.h>
#include <zircon/types.h>

#include <arch/x86/aspace-constants.h>
#include <arch/x86/mmu.h>
#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>

// TODO(https://fxbug.dev/565800638): Remove once mmu_tests.cc is ported to Rust.
using ArchUnmapOptions = ArchVmAspaceInterface::ArchUnmapOptions;

using X86AspaceState = OpaqueStorage<kX86ArchVmAspaceStateSize, kX86ArchVmAspaceStateAlign>;
using X86ICacheState = OpaqueStorage<kX86VmICacheConsistencyManagerStateSize,
                                     kX86VmICacheConsistencyManagerStateAlign>;

extern "C" {

void rust_x86_aspace_construct(X86AspaceState* aspace, vaddr_t base, size_t size,
                               arch_mmu_flags_t mmu_flags,
                               ArchVmAspaceInterface::page_alloc_fn_t paf);
void rust_x86_aspace_destruct(X86AspaceState* aspace);
zx_status_t rust_x86_aspace_init(const X86AspaceState& aspace);
zx_status_t rust_x86_aspace_init_restricted(const X86AspaceState& aspace);
zx_status_t rust_x86_aspace_init_shared(const X86AspaceState& aspace);
zx_status_t rust_x86_aspace_init_unified(const X86AspaceState& aspace, const X86AspaceState& shared,
                                         const X86AspaceState& restricted);
zx_status_t rust_x86_aspace_destroy(const X86AspaceState& aspace);
zx_status_t rust_x86_aspace_map(const X86AspaceState& aspace, vaddr_t vaddr, const paddr_t* phys,
                                size_t count, arch_mmu_flags_t mmu_flags,
                                ArchVmAspaceInterface::ExistingEntryAction existing_action);
zx_status_t rust_x86_aspace_map_contiguous(const X86AspaceState& aspace, vaddr_t vaddr,
                                           paddr_t paddr, size_t count, arch_mmu_flags_t mmu_flags);
zx_status_t rust_x86_aspace_unmap(const X86AspaceState& aspace, vaddr_t vaddr, size_t count,
                                  uint8_t enlarge);
zx_status_t rust_x86_aspace_protect(const X86AspaceState& aspace, vaddr_t vaddr, size_t count,
                                    arch_mmu_flags_t mmu_flags, uint8_t enlarge);
zx_status_t rust_x86_aspace_query(const X86AspaceState& aspace, vaddr_t vaddr, paddr_t* paddr,
                                  arch_mmu_flags_t* mmu_flags);
vaddr_t rust_x86_aspace_pick_spot(const X86AspaceState& aspace, vaddr_t base, vaddr_t end,
                                  vaddr_t align, size_t size, arch_mmu_flags_t mmu_flags);
zx_status_t rust_x86_aspace_harvest_accessed(
    const X86AspaceState& aspace, vaddr_t vaddr, size_t count,
    ArchVmAspaceInterface::NonTerminalAction non_terminal_action,
    ArchVmAspaceInterface::TerminalAction terminal_action);
bool rust_x86_aspace_accessed_since_last_check(const X86AspaceState& aspace, bool clear);
paddr_t rust_x86_aspace_arch_table_phys(const X86AspaceState& aspace);
// TODO(https://fxbug.dev/565800638): Remove once mmu_tests.cc is ported to Rust.
paddr_t rust_x86_aspace_pt_phys(const X86AspaceState& aspace);
void rust_x86_aspace_context_switch(const X86AspaceState* from, const X86AspaceState* to);

void rust_x86_icache_sync_addr(X86ICacheState& state, vaddr_t start, size_t len);
void rust_x86_icache_finish(X86ICacheState& state);

}  // extern "C"

// The Rust side mirrors these as `#[repr(u8)]` enums / `u8` flags: the action enums are passed
// across the FFI boundary unconverted, and `ArchUnmapOptions` (`enlarge`) is cast to `uint8_t`,
// so all four widths are part of the ABI.
static_assert(sizeof(ArchVmAspaceInterface::ExistingEntryAction) == 1);
static_assert(sizeof(ArchVmAspaceInterface::NonTerminalAction) == 1);
static_assert(sizeof(ArchVmAspaceInterface::TerminalAction) == 1);
static_assert(sizeof(ArchVmAspaceInterface::ArchUnmapOptions) == 1);

class X86ArchVmAspace final : public ArchVmAspaceInterface {
 public:
  X86ArchVmAspace(vaddr_t base, size_t size, arch_mmu_flags_t mmu_flags,
                  page_alloc_fn_t test_paf = nullptr) {
    rust_x86_aspace_construct(&rust_aspace_, base, size, mmu_flags, test_paf);
  }
  ~X86ArchVmAspace() override { rust_x86_aspace_destruct(&rust_aspace_); }

  X86ArchVmAspace(const X86ArchVmAspace&) = delete;
  X86ArchVmAspace& operator=(const X86ArchVmAspace&) = delete;

  using ArchVmAspaceInterface::page_alloc_fn_t;

  zx_status_t Init() override { return rust_x86_aspace_init(rust_aspace_); }
  zx_status_t InitRestricted() override { return rust_x86_aspace_init_restricted(rust_aspace_); }
  zx_status_t InitShared() override { return rust_x86_aspace_init_shared(rust_aspace_); }
  zx_status_t InitUnified(ArchVmAspaceInterface& shared,
                          ArchVmAspaceInterface& restricted) override {
    return rust_x86_aspace_init_unified(rust_aspace_,
                                        static_cast<X86ArchVmAspace&>(shared).rust_aspace_,
                                        static_cast<X86ArchVmAspace&>(restricted).rust_aspace_);
  }

  void DisableUpdates() final {
    // This method is no-op on x86 as the feature is only needed on arm64.  See
    // https://fxbug.dev/42159319.
  }

  zx_status_t Destroy() override { return rust_x86_aspace_destroy(rust_aspace_); }

  // main methods
  zx_status_t MapContiguous(vaddr_t vaddr, paddr_t paddr, size_t count,
                            arch_mmu_flags_t mmu_flags) override {
    return rust_x86_aspace_map_contiguous(rust_aspace_, vaddr, paddr, count, mmu_flags);
  }
  using ArchUnmapOptions = ArchVmAspaceInterface::ArchUnmapOptions;
  zx_status_t Map(vaddr_t vaddr, paddr_t* phys, size_t count, arch_mmu_flags_t mmu_flags,
                  ExistingEntryAction existing_action) override {
    return rust_x86_aspace_map(rust_aspace_, vaddr, phys, count, mmu_flags, existing_action);
  }
  zx_status_t Unmap(vaddr_t vaddr, size_t count, ArchUnmapOptions enlarge) override {
    return rust_x86_aspace_unmap(rust_aspace_, vaddr, count, static_cast<uint8_t>(enlarge));
  }
  // x86 may generate duplicate TLB entries if changing the translation size of mapping, but this
  // does not lead to any incorrectness as long as we invalidate the TLB (which we do),
  // therefore unmap is safe to split large pages without enlarging.
  bool UnmapOnlyEnlargeOnOom() const override { return true; }
  zx_status_t Protect(vaddr_t vaddr, size_t count, arch_mmu_flags_t mmu_flags,
                      ArchUnmapOptions enlarge) override {
    return rust_x86_aspace_protect(rust_aspace_, vaddr, count, mmu_flags,
                                   static_cast<uint8_t>(enlarge));
  }
  zx_status_t Query(vaddr_t vaddr, paddr_t* paddr, arch_mmu_flags_t* mmu_flags) override {
    return rust_x86_aspace_query(rust_aspace_, vaddr, paddr, mmu_flags);
  }

  vaddr_t PickSpot(vaddr_t base, vaddr_t end, vaddr_t align, size_t size,
                   arch_mmu_flags_t mmu_flags) override {
    return rust_x86_aspace_pick_spot(rust_aspace_, base, end, align, size, mmu_flags);
  }

  // On x86 the hardware can always set the accessed bit so we do not need to support the software
  // fault method.
  zx_status_t MarkAccessed(vaddr_t vaddr, size_t count) override { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t HarvestAccessed(vaddr_t vaddr, size_t count, NonTerminalAction non_terminal_action,
                              TerminalAction terminal_action) override {
    return rust_x86_aspace_harvest_accessed(rust_aspace_, vaddr, count, non_terminal_action,
                                            terminal_action);
  }

  bool AccessedSinceLastCheck(bool clear) override {
    return rust_x86_aspace_accessed_since_last_check(rust_aspace_, clear);
  }

  paddr_t arch_table_phys() const override { return rust_x86_aspace_arch_table_phys(rust_aspace_); }
  // TODO(https://fxbug.dev/565800638): Remove once mmu_tests.cc is ported to Rust.
  paddr_t pt_phys() const { return rust_x86_aspace_pt_phys(rust_aspace_); }

  const X86AspaceState& rust_aspace() const { return rust_aspace_; }

  static void ContextSwitch(X86ArchVmAspace* from, X86ArchVmAspace* to) {
    rust_x86_aspace_context_switch(from ? &from->rust_aspace_ : nullptr,
                                   to ? &to->rust_aspace_ : nullptr);
  }

  static constexpr vaddr_t NextUserPageTableOffset(vaddr_t va) {
    // This logic only works for 'regular' page sizes that match the hardware page sizes.
    static_assert(kPageShift == 12 || kPageShift == 21);

    const uint pt_bits = 9;
    const uint page_pt_shift = kPageShift + pt_bits;
    return ((va >> page_pt_shift) + 1) << page_pt_shift;
  }

 private:
  // The Rust `X86ArchVmAspace` that backs this object, constructed in place by
  // the constructor and dropped by the destructor. Opaque to C++: every
  // operation forwards to `rust_x86_aspace_*`.
  X86AspaceState rust_aspace_;
};

class X86VmICacheConsistencyManager final : public ArchVmICacheConsistencyManagerInterface {
 public:
  X86VmICacheConsistencyManager() = default;
  ~X86VmICacheConsistencyManager() override { Finish(); }

  X86VmICacheConsistencyManager(const X86VmICacheConsistencyManager&) = delete;
  X86VmICacheConsistencyManager& operator=(const X86VmICacheConsistencyManager&) = delete;
  X86VmICacheConsistencyManager(X86VmICacheConsistencyManager&&) = delete;
  X86VmICacheConsistencyManager& operator=(X86VmICacheConsistencyManager&&) = delete;

  void SyncAddr(vaddr_t start, size_t len) override {
    rust_x86_icache_sync_addr(rust_state_, start, len);
  }

  void Finish() override { rust_x86_icache_finish(rust_state_); }

 private:
  X86ICacheState rust_state_ = {};
};

using ArchVmAspace = X86ArchVmAspace;
using ArchVmICacheConsistencyManager = X86VmICacheConsistencyManager;

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_
