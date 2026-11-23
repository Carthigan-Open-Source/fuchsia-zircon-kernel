// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_OPS_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_OPS_H_

#ifndef __ASSEMBLER__

#include <stdint.h>
#include <zircon/features.h>

#include <arch/arch_interrupt.h>
#include <arch/riscv64/feature.h>
#include <arch/riscv64/mp.h>

inline uint32_t arch_cpu_features() { return 0; }

constexpr uint32_t arch_cpu_sve_features() { return 0; }

inline uint32_t arch_dcache_line_size() { return rust_riscv64_feature_cbom_size(); }

constexpr uint32_t arch_icache_line_size() { return 64; }

constexpr uint32_t arch_vm_features() { return ZX_VM_FEATURE_CAN_MAP_XOM; }

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_OPS_H_
