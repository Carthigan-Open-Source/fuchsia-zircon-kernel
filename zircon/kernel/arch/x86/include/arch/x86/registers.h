// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_

// clang-format off

// This header is intended to be included in both C and ASM.
// Validated at compile time in `//zircon/kernel/arch/x86/src/registers.rs`.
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

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_H_
