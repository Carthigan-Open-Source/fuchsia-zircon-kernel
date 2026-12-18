// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2016 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <asm.h>
#include <arch/x86/mp.h>
#include <lib/code-patching/asm.h>
#include <arch/code-patches/case-id-asm.h>

#define DW_REG_rsp        0x7
#define DW_REG_rip        0x10

.macro cfi_outermost_frame
    // TODO(dje): IWBN to use .cfi_undefined here, but gdb didn't properly
    // handle initial attempts. Need to try again (or file gdb bug).
    cfi_register_is_zero DW_REG_rsp
    cfi_register_is_zero DW_REG_rip
.endm

.text

    // kernel side of the SYSCALL instruction
    // state on entry:
    // RCX holds user RIP
    // R11 holds user RFLAGS
    // RSP still holds user stack
    // CS loaded with kernel CS from IA32_STAR
    // SS loaded with kernel CS + 8 from IA32_STAR

    // LINT.IfChange(x86_syscall_abi)
    // args passed:
    //  rax - syscall # and return
    //  rbx - saved
    //  rcx - modified as part of syscall instruction
    //  rdx - arg 3
    //  rsi - arg 2
    //  rdi - arg 1
    //  rbp - saved
    //  rsp - saved
    //  r8  - arg 5
    //  r9  - arg 6
    //  r10 - arg 4
    //  r11 - modified as part of syscall instruction
    //  r12 - arg 7
    //  r13 - arg 8
    //  r14 - saved
    //  r15 - saved
    // LINT.ThenChange(//zircon/kernel/arch/x86/src/exceptions.rs:x86_syscall_abi)
    //
.balign 16
FUNCTION_LABEL(x86_syscall)
    .cfi_startproc simple
    // CFI tracking here doesn't (currently) try to support backtracing from
    // kernel space to user space. This is left for later. For now just say
    // %rsp and %rip of the previous frame are zero, mark all the other
    // registers as undefined, and have all register push/pop just specify
    // stack adjustments and not how to find the register's value.
    cfi_outermost_frame
    // The default for caller-saved regs is "undefined", but for completeness
    // sake mark them all as undefined.
    ALL_CFI_UNDEFINED

    // swap to the kernel GS register
    swapgs

    // save the user stack pointer
    mov     %rsp, %gs:PERCPU_SAVED_USER_SP_OFFSET

    // load the kernel stack pointer
    mov     %gs:PERCPU_KERNEL_SP_OFFSET, %rsp
    .cfi_def_cfa %rsp, 0

    // Save all the general purpose registers in a syscall_regs_t
    // struct on the kernel's stack.
    //
    // By saving (and later restoring) all of the registers rather than just
    // the bare minimum, we ensure that kernel data is not inadvertently
    // leaked back to user mode.
    push_value %gs:PERCPU_SAVED_USER_SP_OFFSET  // User stack
    push_value %r11  // RFLAGS
    push_value %rcx  // RIP
    push_value %r15
    push_value %r14
    push_value %r13
    push_value %r12
    push_value $0    // R11 was trashed by the syscall instruction.
    push_value %r10
    push_value %r9
    push_value %r8
    push_value %rbp
    push_value %rdi
    push_value %rsi
    push_value %rdx
    push_value $0    // RCX was trashed by the syscall instruction.
    push_value %rbx
    push_value %rax

    // At this point:
    //   rsp points at a syscall_regs_t struct
    //   rsp is 16-byte aligned

    // check to see if we're in restricted mode
    cmpl    $0, %gs:PERCPU_IN_RESTRICTED_MODE
    jne     .Lrestricted_syscall

    // Zero registers holding user values that the kernel does not need, to
    // constrain speculative execution in the syscall path with user-controlled
    // values.  The syscall number, arguments and return address are all read
    // from the syscall_regs_t.
    xorl    %eax, %eax
    xorl    %ebx, %ebx
    xorl    %ecx, %ecx
    xorl    %edx, %edx
    xorl    %esi, %esi
    xorl    %ebp, %ebp
    xorq    %r8, %r8
    xorq    %r9, %r9
    xorq    %r10, %r10
    xorq    %r11, %r11
    xorq    %r12, %r12
    xorq    %r13, %r13
    xorq    %r14, %r14
    xorq    %r15, %r15

    // The Rust dispatcher reads the syscall number, arguments and return
    // address from the syscall_regs_t, writes the result back into it, and
    // processes any pending signals.  It returns with interrupts disabled.
    mov     %rsp, %rdi
    call    syscall_dispatch

    // At this point:
    //   rsp = address of syscall_regs_t, holding the syscall result in rax
    //   interrupts are disabled and pending signals have been processed

    // Spectre V1: If the syscall is going to return certain errors, flush the L1D$
    // TODO(https://fxbug.dev/42108888): Can this be folded together w/ MD_CLEAR below?
    movq    (%rsp), %rdi
    test    %rdi, %rdi
    jz      1f
    call    x86_cpu_maybe_l1d_flush
1:

#if LK_DEBUGLEVEL > 2
    // Ensure that interrupts are disabled on all paths to here.
    // If they are not, enter a spinloop.
    pushf
    popq    %rax
    bt      $9, %rax  // RFLAGS.IF
0:
    jc      0b       // Loop if we found RFLAGS.IF set (interrupts enabled)
#endif

    // If we are affected by the MDS speculative execution vulnerability, flush microarchitectural
    // buffers via mds_buff_overwrite(). Patching will NOP out the flush where it is not required.
.global syscall_maybe_mds_buff_overwrite
syscall_maybe_mds_buff_overwrite:
    // Mitigates MDS/TAA bugs. See <arch/code-patches/case-id.h>
    .code_patching.start CASE_ID_MDS_TAA_MITIGATION
    call mds_buff_overwrite
    .code_patching.end

    .cfi_remember_state

    // Restore general purpose registers just before returning.
    //
    // It is critical that all registers are reset.  The callee-saved registers must be restored per
    // the ABI.  The other registers might contain private kernel data that must not be leaked to
    // user mode.  To ensure data is not leaked in call-clobbered registers, we restored them to
    // their previous values.  Alternatively, we could simply zero them out to ensure data is not
    // leaked.   However, this code path is shared with the path taken by a thread returning to user
    // mode after its registers have been modified by a debugger so we restore them all to keep it
    // simple (except for RCX and R11 which are clobbered by the SYSRET instruction).
    //
    // TODO(https://fxbug.dev/42141222): Make the restored register state completely capture the thread's state
    // and make syscalls act more like atomic instructions.
    pop_value %rax
    pop_value %rbx
    pop_value %rcx  // Will be overwritten with RIP later on.
    pop_value %rdx
    pop_value %rsi
    pop_value %rdi
    pop_value %rbp
    pop_value %r8
    pop_value %r9
    pop_value %r10
    pop_value %r11  // Will be overwritten with RFLAGS later on.
    pop_value %r12
    pop_value %r13
    pop_value %r14
    pop_value %r15
    pop_value %rcx  // RIP
    pop_value %r11  // RFLAGS
    pop_value %rsp  // User stack

    // put the user gs back
    swapgs

    // This will fault if the return address is non-canonical.  See
    // docs/sysret_problem.md for how we avoid that.
    sysretq

.Lrestricted_syscall:
    .cfi_restore_state
    mov     %rsp, %rdi
    call    syscall_from_restricted
    // There is no path that returns from this call, but if it did, trap.
    ud2

END_FUNCTION(x86_syscall)
