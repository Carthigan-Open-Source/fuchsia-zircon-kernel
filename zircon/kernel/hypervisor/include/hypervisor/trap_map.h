// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_TRAP_MAP_H_
#define ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_TRAP_MAP_H_

#ifdef ARCH_X86
#error "<hypervisor/trap_map.h> is not available on x86, where only Rust code uses trap maps."
#endif

#include <lib/zx/result.h>
#include <zircon/syscalls/port.h>

#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/spinlock.h>
#include <object/port_dispatcher.h>

namespace hypervisor {

// Describes a single trap within a guest.
class Trap {
 public:
  Trap() = delete;
  ~Trap() = delete;
  Trap(const Trap&) = delete;
  Trap& operator=(const Trap&) = delete;

  zx::result<> Queue(const zx_port_packet_t& packet) const;
  bool HasPort() const;
  uint32_t kind() const;
  uint64_t key() const;
};

// Contains all the traps within a guest.
//
// This is a facade over the Rust `TrapMap` in trap_map.rs. It is not available on
// x86, where only Rust code uses trap maps.
class TrapMap {
 public:
  TrapMap();
  ~TrapMap();
  TrapMap(const TrapMap&) = delete;
  TrapMap& operator=(const TrapMap&) = delete;

  zx::result<> InsertTrap(uint32_t kind, zx_gpaddr_t addr, size_t len,
                          fbl::RefPtr<PortDispatcher> port, uint64_t key);
  zx::result<Trap*> FindTrap(uint32_t kind, zx_gpaddr_t addr) const;

 private:
  using LockType = DECLARE_SPINLOCK(TrapMap);
  static constexpr size_t kLockSize = (sizeof(LockType) + 7) & ~size_t{7};
  static constexpr size_t kStorageSize = kLockSize + 24;

  [[maybe_unused]] OpaqueStorage<kStorageSize, 8> storage_{};
};

static_assert(alignof(TrapMap) == 8);

}  // namespace hypervisor

#endif  // ZIRCON_KERNEL_HYPERVISOR_INCLUDE_HYPERVISOR_TRAP_MAP_H_
