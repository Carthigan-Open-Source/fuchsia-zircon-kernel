// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_RISCV64_INIT_INFO_H_
#define ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_RISCV64_INIT_INFO_H_

#include <lib/arch/riscv64/feature.h>
#include <stdint.h>

// This is data that physboot et al might need from phys early start-up.
// It's initialized in physboot and then referred to by reference elsewhere.
struct ArchInitInfo {
  // The lowest common denominator of all supported features/extensions across
  // all harts.
  arch::RiscvFeatures cpu_features;
};

// Returns the boot hart ID passed in `a0` to `_start`. Valid throughout phys
// execution.
//
// Defined by `phys-runtime`.
extern "C" [[gnu::const]] uint64_t rust_riscv_boot_hart_id();

#endif  // ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_RISCV64_INIT_INFO_H_
