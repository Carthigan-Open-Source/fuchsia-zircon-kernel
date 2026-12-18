// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_THREAD_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_THREAD_H_

// Offsets of fields of `ArchThread` relative to `TPIDR_EL1` (`ArchThread::sp`).
// Validated at compile time in `//zircon/kernel/arch/arm64/src/thread.rs`.
#define CURRENT_PERCPU_PTR_OFFSET 16
#define CURRENT_SCSP_OFFSET 24
#define CURRENT_MDSCR_OFFSET 56
#define CURRENT_FPSTATE_OFFSET 64

// Offsets of fields of `Fpstate`.
// Validated at compile time in `//zircon/kernel/arch/arm64/src/fpu.rs`.
#define FPSTATE_REGS_OFFSET 0
#define FPSTATE_FPCR_OFFSET 512
#define FPSTATE_FPSR_OFFSET 516
#define FPSTATE_P_REGS_OFFSET 520
#define FPSTATE_FFR_OFFSET 552

// Layout of `ArchThread`, shared with C++ `Thread` and `arch_get_current_thread()`.
// Validated at compile time in `//zircon/kernel/arch/arm64/src/thread.rs`.
// NOLINTBEGIN(modernize-macro-to-enum)
#define ARCH_THREAD_SIZE 1184
#define ARCH_THREAD_ALIGN 16
#define ARCH_THREAD_TP_OFFSET 16
// NOLINTEND(modernize-macro-to-enum)

#ifndef __ASSEMBLER__

// Opaque storage for `Thread::arch_`; layout is owned by `ArchThread` in
// `//zircon/kernel/arch/arm64/src/thread.rs`.
struct alignas(ARCH_THREAD_ALIGN) arch_thread {
  unsigned char bytes[ARCH_THREAD_SIZE];
};

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_THREAD_H_
