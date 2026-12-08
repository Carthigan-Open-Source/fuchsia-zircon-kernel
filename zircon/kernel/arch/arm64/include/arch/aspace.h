// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2015-2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ASPACE_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ASPACE_H_

#include <zircon/types.h>

#include <arch/arm64/aspace-constants.h>
#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>

using ArmICacheState = OpaqueStorage<kArm64VmICacheConsistencyManagerStateSize,
                                     kArm64VmICacheConsistencyManagerStateAlign>;

extern "C" {

void rust_arm64_icache_sync_addr(ArmICacheState& state, vaddr_t start, size_t len);
void rust_arm64_icache_finish(ArmICacheState& state);

}  // extern "C"

class ArmVmICacheConsistencyManager final : public ArchVmICacheConsistencyManagerInterface {
 public:
  ArmVmICacheConsistencyManager() = default;
  ~ArmVmICacheConsistencyManager() override { Finish(); }

  void SyncAddr(vaddr_t start, size_t len) override {
    rust_arm64_icache_sync_addr(rust_state_, start, len);
  }
  void Finish() override { rust_arm64_icache_finish(rust_state_); }

  void* rust_state() { return &rust_state_; }

 private:
  ArmICacheState rust_state_ = {};
};

using ArchVmICacheConsistencyManager = ArmVmICacheConsistencyManager;

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ASPACE_H_
