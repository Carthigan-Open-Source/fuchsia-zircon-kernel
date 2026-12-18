// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_THREAD_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_THREAD_H_

// Layout of `ArchThread`, validated at compile time in
// `//zircon/kernel/arch/riscv64/src/thread.rs`.
// NOLINTBEGIN(modernize-macro-to-enum)
#define ARCH_THREAD_SIZE 856
#define ARCH_THREAD_ALIGN 8
#define ARCH_THREAD_TP_OFFSET 16
// NOLINTEND(modernize-macro-to-enum)

#ifndef __ASSEMBLER__

// Opaque storage for `ArchThread`, embedded in `Thread`.
struct alignas(ARCH_THREAD_ALIGN) arch_thread {
  unsigned char bytes[ARCH_THREAD_SIZE];
};

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_ARCH_THREAD_H_
