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

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARCH_THREAD_H_
