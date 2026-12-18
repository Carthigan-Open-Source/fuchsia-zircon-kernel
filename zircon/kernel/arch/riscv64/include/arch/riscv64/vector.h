// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_

// Offsets of `Riscv64VectorState` fields for use in assembly. Validated at compile time in
// `//zircon/kernel/arch/riscv64/src/thread.rs`.
#define RISCV64_VECTOR_STATE_V 0x0
#define RISCV64_VECTOR_STATE_VCSR 0x200
#define RISCV64_VECTOR_STATE_VSTART 0x208
#define RISCV64_VECTOR_STATE_VL 0x210
#define RISCV64_VECTOR_STATE_VTYPE 0x218

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_
