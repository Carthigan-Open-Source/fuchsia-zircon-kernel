// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_

// Offsets into `X86Percpu` (pointed to by `gs:` in the kernel), used by assembly and C++.
// Validated at compile time in `//zircon/kernel/arch/x86/src/mp.rs`.
#define PERCPU_CURRENT_THREAD_OFFSET 0x8
//      ZX_TLS_STACK_GUARD_OFFSET      0x10
//      ZX_TLS_UNSAFE_SP_OFFSET        0x18
#define PERCPU_SAVED_USER_SP_OFFSET 0x20
#define PERCPU_IN_RESTRICTED_MODE 0x28
#define PERCPU_GPF_RETURN_OFFSET 0x50
#define PERCPU_DEFAULT_TSS_OFFSET 0x70
#define PERCPU_INTERRUPT_STACKS_NMI_OFFSET 0x20e0

// offset of default_tss.rsp0
#define PERCPU_KERNEL_SP_OFFSET (PERCPU_DEFAULT_TSS_OFFSET + 4)

#define INTERRUPT_STACK_SIZE (4096)

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_MP_H_
