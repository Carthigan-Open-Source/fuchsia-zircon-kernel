// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_

// Offsets of riscv64_vector_state fields for use in assembly. These are
// statically asserted as correct below.
#define RISCV64_VECTOR_STATE_V 0x0
#define RISCV64_VECTOR_STATE_VCSR 0x200
#define RISCV64_VECTOR_STATE_VSTART 0x208
#define RISCV64_VECTOR_STATE_VL 0x210
#define RISCV64_VECTOR_STATE_VTYPE 0x218

#ifndef __ASSEMBLER__

#include <stddef.h>
#include <zircon/syscalls/debug.h>

// Vector register state at context switch time.
//
// We reuse zx_riscv64_thread_state_vector_regs_t out of convenience, and guard
// against unintended layout changes with the static assertions below.
using riscv64_vector_state = zx_riscv64_thread_state_vector_regs_t;

// Ensures that the above macro constants are correct.
static_assert(offsetof(riscv64_vector_state, v) == RISCV64_VECTOR_STATE_V);
static_assert(offsetof(riscv64_vector_state, vcsr) == RISCV64_VECTOR_STATE_VCSR);
static_assert(offsetof(riscv64_vector_state, vstart) == RISCV64_VECTOR_STATE_VSTART);
static_assert(offsetof(riscv64_vector_state, vl) == RISCV64_VECTOR_STATE_VL);
static_assert(offsetof(riscv64_vector_state, vtype) == RISCV64_VECTOR_STATE_VTYPE);
static_assert(sizeof(riscv64_vector_state) == 0x220);

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_VECTOR_H_
