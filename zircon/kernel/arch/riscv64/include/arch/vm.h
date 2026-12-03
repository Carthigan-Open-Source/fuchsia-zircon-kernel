// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_VM_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_VM_H_

#include <sys/types.h>

#include <arch/kernel_aspace.h>

constexpr bool is_kernel_address(vaddr_t va) {
  return (va >= (vaddr_t)KERNEL_ASPACE_BASE &&
          va - (vaddr_t)KERNEL_ASPACE_BASE < (vaddr_t)KERNEL_ASPACE_SIZE);
}

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_VM_H_
