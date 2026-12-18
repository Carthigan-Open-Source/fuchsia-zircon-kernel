// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_REGS_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_REGS_H_

#define RISCV64_IFRAME_OFFSET_STATUS (0 * 8)
#define RISCV64_IFRAME_OFFSET_PC (1 * 8)    // in the x0 slot
#define RISCV64_IFRAME_OFFSET_RA (2 * 8)    // x1
#define RISCV64_IFRAME_OFFSET_SP (3 * 8)    // x2
#define RISCV64_IFRAME_OFFSET_GP (4 * 8)    // x3
#define RISCV64_IFRAME_OFFSET_TP (5 * 8)    // x4
#define RISCV64_IFRAME_OFFSET_T0 (6 * 8)    // x5
#define RISCV64_IFRAME_OFFSET_T1 (7 * 8)    // x6
#define RISCV64_IFRAME_OFFSET_T2 (8 * 8)    // x7
#define RISCV64_IFRAME_OFFSET_S0 (9 * 8)    // x8
#define RISCV64_IFRAME_OFFSET_S1 (10 * 8)   // x9
#define RISCV64_IFRAME_OFFSET_A0 (11 * 8)   // x10
#define RISCV64_IFRAME_OFFSET_A1 (12 * 8)   // x11
#define RISCV64_IFRAME_OFFSET_A2 (13 * 8)   // x12
#define RISCV64_IFRAME_OFFSET_A3 (14 * 8)   // x13
#define RISCV64_IFRAME_OFFSET_A4 (15 * 8)   // x14
#define RISCV64_IFRAME_OFFSET_A5 (16 * 8)   // x15
#define RISCV64_IFRAME_OFFSET_A6 (17 * 8)   // x16
#define RISCV64_IFRAME_OFFSET_A7 (18 * 8)   // x17
#define RISCV64_IFRAME_OFFSET_S2 (19 * 8)   // x18
#define RISCV64_IFRAME_OFFSET_S3 (20 * 8)   // x19
#define RISCV64_IFRAME_OFFSET_S4 (21 * 8)   // x20
#define RISCV64_IFRAME_OFFSET_S5 (22 * 8)   // x21
#define RISCV64_IFRAME_OFFSET_S6 (23 * 8)   // x22
#define RISCV64_IFRAME_OFFSET_S7 (24 * 8)   // x23
#define RISCV64_IFRAME_OFFSET_S8 (25 * 8)   // x24
#define RISCV64_IFRAME_OFFSET_S9 (26 * 8)   // x25
#define RISCV64_IFRAME_OFFSET_S10 (27 * 8)  // x26
#define RISCV64_IFRAME_OFFSET_S11 (28 * 8)  // x27
#define RISCV64_IFRAME_OFFSET_T3 (29 * 8)   // x28
#define RISCV64_IFRAME_OFFSET_T4 (30 * 8)   // x29
#define RISCV64_IFRAME_OFFSET_T5 (31 * 8)   // x30
#define RISCV64_IFRAME_OFFSET_T6 (32 * 8)   // x31
#define RISCV64_IFRAME_SIZE ((32 + 2) * 8)
#define RISCV64_IFRAME_ALIGN 16

#ifndef __ASSEMBLER__

#include <stdint.h>

// Opaque storage matching `Iframe` in `//zircon/kernel/arch/riscv64/src/restricted.rs`, where the
// size, alignment, and `RISCV64_IFRAME_OFFSET_*` values above are validated at compile time.
struct alignas(RISCV64_IFRAME_ALIGN) iframe_t {
  unsigned char bytes[RISCV64_IFRAME_SIZE];
};

struct arch_exception_context {
  iframe_t* frame;
  int64_t cause;
  uint64_t tval;
  uint32_t user_synth_code;
  uint32_t user_synth_data;
};

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_REGS_H_
