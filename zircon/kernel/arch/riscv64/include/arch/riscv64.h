// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_H_
#define ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_H_

// The remaining CSR definitions are those used by C++ and assembly code.  Rust
// code uses its own definitions in src/arch.rs.
#define RISCV64_CSR_SMODE_BITS (1 << 8)

#define RISCV64_CSR_SSTATUS (0x000 | RISCV64_CSR_SMODE_BITS)
#define RISCV64_CSR_SSCRATCH (0x040 | RISCV64_CSR_SMODE_BITS)

#define RISCV64_CSR_SSTATUS_SIE (1ul << 1)
#define RISCV64_CSR_SSTATUS_VS_CLEAN (2ul << 9)
#define RISCV64_CSR_SSTATUS_VS_DIRTY (3ul << 9)
#define RISCV64_CSR_SSTATUS_FS_CLEAN (2ul << 13)
#define RISCV64_CSR_SSTATUS_FS_DIRTY (3ul << 13)
#define RISCV64_CSR_SSTATUS_SUM (1ul << 18)

#define RISCV64_CSR_VTYPE_VILL (1ul << 63)

// LINT.IfChange(riscv64_context_switch_frame)
// Byte offsets corresponding to the fields of `Riscv64ContextSwitchFrame` in
// `zircon/kernel/arch/riscv64/src/thread.rs`.
#define CONTEXT_SWITCH_FRAME_OFFSET_RA (0 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_TP (1 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_GP (2 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S0 (3 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S1 (4 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S2 (5 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S3 (6 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S4 (7 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S5 (8 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S6 (9 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S7 (10 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S8 (11 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S9 (12 * 8)
#define CONTEXT_SWITCH_FRAME_OFFSET_S10 (13 * 8)

#define SIZEOF_CONTEXT_SWITCH_FRAME (14 * 8)
// LINT.ThenChange(//zircon/kernel/arch/riscv64/src/thread.rs:riscv64_context_switch_frame)

#ifndef __ASSEMBLER__

#include <sys/types.h>

static_assert(SIZEOF_CONTEXT_SWITCH_FRAME % 16u == 0u);

#define __ASM_STR(x) #x

#define riscv64_csr_clear(csr, bits)                                            \
  ({                                                                            \
    ulong __val = bits;                                                         \
    __asm__ volatile("csrc   " __ASM_STR(csr) ", %0" ::"rK"(__val) : "memory"); \
  })

#define riscv64_csr_read_clear(csr, bits)                 \
  ({                                                      \
    ulong __val = bits;                                   \
    ulong __val_out;                                      \
    __asm__ volatile("csrrc   %0, " __ASM_STR(csr) ", %1" \
                     : "=r"(__val_out)                    \
                     : "rK"(__val)                        \
                     : "memory");                         \
    __val_out;                                            \
  })

#define riscv64_csr_set(csr, bits)                                              \
  ({                                                                            \
    ulong __val = bits;                                                         \
    __asm__ volatile("csrs   " __ASM_STR(csr) ", %0" ::"rK"(__val) : "memory"); \
  })

#define riscv64_csr_read(csr)                                               \
  ({                                                                        \
    ulong __val;                                                            \
    __asm__ volatile("csrr   %0, " __ASM_STR(csr) : "=r"(__val)::"memory"); \
    __val;                                                                  \
  })

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_RISCV64_INCLUDE_ARCH_RISCV64_H_
