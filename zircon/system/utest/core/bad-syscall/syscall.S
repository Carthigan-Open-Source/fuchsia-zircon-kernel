// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// zx_status_t bad_syscall(uint64_t num)
.global bad_syscall
.type bad_syscall, STT_FUNC
bad_syscall:

#if defined(__aarch64__)
    // LINT.IfChange(arm64_syscall_abi)
    mov x16, x0
    svc #0
    // LINT.ThenChange(//zircon/kernel/arch/arm64/src/exceptions.rs:arm64_syscall_abi)
    ret
#elif defined(__riscv)
    // LINT.IfChange(riscv64_syscall_abi)
    mv t0, a0
    ecall
    // LINT.ThenChange(//zircon/kernel/arch/riscv64/src/exceptions.rs:riscv64_syscall_abi)
    ret
#elif defined(__x86_64__)
    // LINT.IfChange(x86_syscall_abi)
    mov %rdi, %rax
    syscall
    // LINT.ThenChange(//zircon/kernel/arch/x86/src/exceptions.rs:x86_syscall_abi)
    ret
#else
#error "Unsupported arch"
#endif
