// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/arch/asm.h>

// LINT.IfChange(riscv64_syscall_abi)
.macro zircon_syscall num, name, caller
  li t0, \num
  ecall
// LINT.ThenChange(//zircon/kernel/arch/riscv64/src/exceptions.rs:riscv64_syscall_abi)

  // This symbol at the return address identifies this as an approved call
  // site.
  .label CODE_SYSRET_\name\()_VIA_\caller, global
.endm
