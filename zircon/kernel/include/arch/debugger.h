// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_ARCH_DEBUGGER_H_
#define ZIRCON_KERNEL_INCLUDE_ARCH_DEBUGGER_H_

#include <arch.h>
#include <sys/types.h>
#include <zircon/types.h>

extern "C" {
vaddr_t arch_get_instruction_pointer(GeneralRegsSource source, void* gregs);
zx_status_t arch_set_return_instruction_pointer(GeneralRegsSource source, void* gregs, vaddr_t ip);
}

#endif  // ZIRCON_KERNEL_INCLUDE_ARCH_DEBUGGER_H_
