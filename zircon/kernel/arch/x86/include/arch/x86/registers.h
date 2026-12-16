// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_

// clang-format off

// This header is intended to be included in both C and ASM
#define X86_CR0_PE 0x00000001               /* protected mode enable */
#define X86_CR0_NW 0x20000000               /* not write-through */
#define X86_CR0_CD 0x40000000               /* cache disable */
#define X86_CR0_PG 0x80000000               /* enable paging */
#define X86_CR4_PAE 0x00000020              /* PAE paging */
#define X86_CR4_PGE 0x00000080              /* page global enable */
#define X86_CR3_BASE_MASK (((1ull << 39) - 1) << 12)
#define X86_EFER_LME 0x00000100             /* long mode enable */
#define X86_EFER_NXE 0x00000800             /* to enable execute disable bit */
#define X86_MSR_IA32_EFER 0xc0000080        /* EFER */
#define X86_FLAGS_IF (1 << 9)              /* interrupt enable */

// clang-format on

#ifndef __ASSEMBLER__

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#include <zircon/compiler.h>

// Maximum buffer size needed for xsave and variants.
#define X86_MAX_EXTENDED_REGISTER_SIZE 1024

__BEGIN_CDECLS

struct x86_xsave_legacy_area {
  uint16_t fcw; /* FPU control word. */
  uint16_t fsw; /* FPU status word. */
  uint8_t ftw;  /* Abridged FPU tag word (not the same as the FTW register, see
                 * Intel manual sec 10.5.1.1: "x87 State". */
  uint8_t reserved;
  uint16_t fop;   /* FPU opcode. */
  uint64_t fip;   /* FPU instruction pointer. */
  uint64_t fdp;   /* FPU data pointer. */
  uint32_t mxcsr; /* SSE control status register. */
  uint32_t mxcsr_mask;

  /* The x87/MMX state. For x87 each "st" entry has the low 80 bits used for the register
   * contents. For MMX, the low 64 bits are used. The higher bits are unused. */
  struct {
    uint64_t low;
    uint64_t high;
  } st[8];

  /* SSE registers. */
  struct {
    uint64_t low;
    uint64_t high;
  } xmm[16];
};

#ifdef __cplusplus
static_assert(sizeof(x86_xsave_legacy_area) == 416);
static_assert(alignof(x86_xsave_legacy_area) == 8);
static_assert(offsetof(x86_xsave_legacy_area, mxcsr) == 24);
static_assert(offsetof(x86_xsave_legacy_area, mxcsr_mask) == 28);
static_assert(offsetof(x86_xsave_legacy_area, st) == 32);
static_assert(offsetof(x86_xsave_legacy_area, xmm) == 160);
#endif

// Format described in Intel 3A section 13.4. Defined in this header alongside
// x86_xsave_legacy_area so C++ static_asserts and Rust bindgen layout tests verify the 576-byte
// XSAVE header offsets (xstate_bv, xcomp_bv) from a single source of truth.
struct x86_xsave_area {
  // Always valid, even when using the older fxsave.
  struct x86_xsave_legacy_area legacy;

  uint8_t reserved1[96];

  // The xsave header. It and the extended regions are only valid when using xsave, not fxsave.
  uint64_t xstate_bv;
  uint64_t xcomp_bv;
  uint8_t reserved2[48];
};

#ifdef __cplusplus
static_assert(offsetof(x86_xsave_area, xstate_bv) == 512);
static_assert(offsetof(x86_xsave_area, xcomp_bv) == 520);
#endif

/* Kernel tracking of the current state of the x86 debug registers for a particular thread */
typedef struct x86_debug_state {
  uint64_t dr[4];
  uint64_t dr6;
  uint64_t dr7;
} x86_debug_state_t;

#ifdef __cplusplus
static_assert(sizeof(x86_debug_state_t) == 48);
static_assert(alignof(x86_debug_state_t) == 8);
#endif

__END_CDECLS

#endif  // !__ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_
