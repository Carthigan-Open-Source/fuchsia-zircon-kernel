// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_REGS_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_REGS_H_

// Layout of `Iframe`, shared with `exceptions.S` and `uspace_entry.S`.
// Validated at compile time in `//zircon/kernel/arch/arm64/src/mod.rs`.
#define ARM64_IFRAME_OFFSET_R (0 * 8)
#define ARM64_IFRAME_OFFSET_ELR (30 * 8)
#define ARM64_IFRAME_OFFSET_LR (32 * 8)
#define ARM64_IFRAME_OFFSET_USP (33 * 8)
#define ARM64_IFRAME_SIZE ((30 + 4) * 8)
#define ARM64_IFRAME_ALIGN 8

#ifndef __ASSEMBLER__

// Provides `struct arch_exception_context` for arch-independent callers of `<arch/regs.h>` (such
// as `thread_dispatcher.cc`), matching `riscv64/include/arch/regs.h`.
#include <arch/arm64.h>  // IWYU pragma: export

// Opaque storage for `thread_dispatcher.cc`; layout is owned by `Iframe` in
// `//zircon/kernel/arch/arm64/src/mod.rs`.
struct alignas(ARM64_IFRAME_ALIGN) iframe_t {
  unsigned char bytes[ARM64_IFRAME_SIZE];
};

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_REGS_H_
