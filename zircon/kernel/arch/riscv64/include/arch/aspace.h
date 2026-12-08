// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_

// RISC-V arch-specific declarations for icache consistency.

#include <zircon/types.h>

#include <arch/riscv64/aspace-constants.h>
#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>

using Riscv64ICacheState = OpaqueStorage<kRiscv64VmICacheConsistencyManagerStateSize,
                                         kRiscv64VmICacheConsistencyManagerStateAlign>;

extern "C" {
void rust_riscv64_icache_sync_addr(Riscv64ICacheState& state, vaddr_t start, size_t len);
void rust_riscv64_icache_finish(Riscv64ICacheState& state);
}  // extern "C"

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

using ArchVmICacheConsistencyManager = Riscv64VmICacheConsistencyManager;

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ASPACE_H_
