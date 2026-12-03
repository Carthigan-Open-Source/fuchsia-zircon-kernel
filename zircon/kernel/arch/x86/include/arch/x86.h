// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2015 Intel Corporation
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_H_

#include <sys/types.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <arch/x86/registers.h>
#include <kernel/cpu.h>

struct iframe_t;

struct arch_exception_context {
  struct iframe_t* frame;
  uint64_t cr2;
  // The |user_synth_code| and |user_synth_data| fields have different values depending on the
  // exception type.
  //
  // 1) For ZX_EXCP_POLICY_ERROR, |user_synth_code| contains the type of the policy error (a
  // ZX_EXCP_POLICY_CODE_* value), and |user_synth_data| contains additional information relevant to
  // the policy error (e.g. the syscall number for ZX_EXCP_POLICY_CODE_BAD_SYSCALL).
  //
  // 2) For ZX_EXCP_FATAL_PAGE_FAULT, |user_synth_code| contains the |zx_status_t| error code
  // returned by the page fault handler, typecast to |uint32_t|. |user_synth_data| is 0.
  //
  // 3) For all other exception types, |user_synth_code| and |user_synth_data| are both set to 0.
  uint32_t user_synth_code;
  uint32_t user_synth_data;
  bool is_page_fault;
};

static_assert(sizeof(arch_exception_context) == 32);
static_assert(alignof(arch_exception_context) == 8);

#define IO_BITMAP_BITS 65536
#define IO_BITMAP_BYTES (IO_BITMAP_BITS / 8)

/*
 * x86-64 TSS structure
 */
typedef struct {
  uint32_t rsvd0;
  uint64_t rsp0;
  uint64_t rsp1;
  uint64_t rsp2;
  uint32_t rsvd1;
  uint32_t rsvd2;
  uint64_t ist1;
  uint64_t ist2;
  uint64_t ist3;
  uint64_t ist4;
  uint64_t ist5;
  uint64_t ist6;
  uint64_t ist7;
  uint32_t rsvd3;
  uint32_t rsvd4;
  uint16_t rsvd5;
  uint16_t iomap_base;

  uint8_t tss_bitmap[IO_BITMAP_BYTES + 1];
} __PACKED tss_64_t;

typedef tss_64_t tss_t;

static inline void x86_cli() { __asm__ __volatile__("cli"); }

static inline uint64_t x86_read_gs_offset64(uintptr_t offset) {
  uint64_t ret;
  __asm__("movq  %%gs:%1, %0" : "=r"(ret) : "m"(*(uint64_t*)(offset)));
  return ret;
}

static inline void x86_write_gs_offset64(uintptr_t offset, uint64_t val) {
  __asm__("movq  %0, %%gs:%1" : : "ir"(val), "m"(*(uint64_t*)(offset)) : "memory");
}

static inline uint32_t x86_read_gs_offset32(uintptr_t offset) {
  uint32_t ret;
  __asm__("movl  %%gs:%1, %0" : "=r"(ret) : "m"(*(uint32_t*)(offset)));
  return ret;
}

static inline void x86_write_gs_offset32(uintptr_t offset, uint32_t val) {
  __asm__("movl   %0, %%gs:%1" : : "ir"(val), "m"(*(uint32_t*)(offset)) : "memory");
}

typedef uint64_t x86_flags_t;

static inline uint64_t x86_save_flags() {
  // This is marked uninitialized since although it is declared as an output only (i.e. not an
  // input+output) operand the compiler may still decide to pattern fill it. Specifically if this
  // method got inlined such that the flags are going to get saved directly to memory that target
  // memory will get pattern filled, then immediately overwritten by the popq.
  // Alternatively if the output operand were marked as reg only, instead of reg+mem the compiler
  // would realize it never needs to pattern fill, however it produces slightly worse code gen as,
  // in scenarios where the final flags do want to get stored to memory, it forces an intermediate
  // register to be used.
  uint64_t __UNINITIALIZED state;

  __asm__ volatile(
      "pushfq;"
      "popq %0"
      : "=rm"(state)::"memory");

  return state;
}

static inline void x86_restore_flags(uint64_t flags) {
  __asm__ volatile(
      "pushq %0;"
      "popfq" ::"g"(flags)
      : "memory", "cc");
}

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_H_
