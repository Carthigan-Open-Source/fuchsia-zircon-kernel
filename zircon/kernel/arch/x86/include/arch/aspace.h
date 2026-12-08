// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_

#include <zircon/types.h>

#include <arch/x86/aspace-constants.h>
#include <kernel/ffi.h>
#include <vm/arch_vm_aspace.h>

using X86ICacheState = OpaqueStorage<kX86VmICacheConsistencyManagerStateSize,
                                     kX86VmICacheConsistencyManagerStateAlign>;

extern "C" {

void rust_x86_icache_sync_addr(X86ICacheState& state, vaddr_t start, size_t len);
void rust_x86_icache_finish(X86ICacheState& state);

}  // extern "C"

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

  void* rust_state() { return &rust_state_; }

 private:
  X86ICacheState rust_state_ = {};
};

using ArchVmICacheConsistencyManager = X86VmICacheConsistencyManager;

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ASPACE_H_
