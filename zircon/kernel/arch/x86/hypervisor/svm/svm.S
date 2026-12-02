// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <asm.h>

#include <arch/x86/hypervisor/svm_state.h>

.text

/* void svm_enter_asm(SvmState* svm_state, bool fill_ras) */
FUNCTION(svm_enter_asm)
    // Save callee-saved host registers and flags onto the host stack.
    push_reg %rbx
    push_reg %rbp
    push_reg %r15
    push_reg %r14
    push_reg %r13
    push_reg %r12
    pushf
    .cfi_adjust_cfa_offset 8

    // Save `fill_ras` (`%sil`) and `svm_state` (`%rdi`) on the host stack so we can
    // recover them on #VMEXIT. Hardware saves host RSP to VM_HSAVE_PA on VMRUN and
    // restores it on #VMEXIT. Pushing both values ensures `%rsp` is 16-byte aligned
    // right after popping `svm_state` and `fill_ras`, before calling `x86_ras_fill`.
    movzbl %sil, %esi
    push_value %rsi
    push_value %rdi

    // Block all interrupts (GIF = 0) while switching between host and guest state.
    // VMRUN atomically sets GIF = 1 on guest entry, and #VMEXIT atomically clears
    // GIF = 0 on exit.
    clgi

    // With V_INTR_MASKING = 1 in the guest VMCB, AMD SVM uses the host RFLAGS.IF
    // saved at VMRUN time to control physical INTR recognition while the guest runs
    // (AMD APM Vol. 2, Section 15.21.1). Callers enter with host RFLAGS.IF = 0 under
    // AutoVmcb, so set IF = 1 here (well before `vmrun` so `vmrun` is not in AMD's
    // 1-instruction STI shadow) while GIF = 0 keeps host interrupts strictly blocked.
    // On #VMEXIT, hardware restores host RFLAGS (IF = 1) with GIF = 0, and `popf` +
    // `cli` below restore IF = 0 before `stgi`.
    sti

    // Save additional host state (FS, GS, TR, LDTR, KERNEL_GS_BASE, STAR, LSTAR,
    // CSTAR, SFMASK, SYSENTER_*) into the per-CPU host VMCB page (distinct from HSAVE).
    mov SVM_HS_VMCB_PA(%rdi), %rax
    vmsave %rax

    // Load additional guest state from the guest VMCB page.
    mov SVM_GS_VMCB_PA(%rdi), %rax
    vmload %rax

    // Load guest GPRs not managed by VMRUN/VMEXIT (`RAX`, `RSP`, `RIP`, `RFLAGS`, and
    // `CR2` live in the guest VMCB). `%rax` remains `guest_vmcb_pa` for `vmrun`, and
    // `%rdi` is loaded last since it holds `svm_state`.
    mov SVM_GS_RCX(%rdi), %rcx
    mov SVM_GS_RDX(%rdi), %rdx
    mov SVM_GS_RBX(%rdi), %rbx
    mov SVM_GS_RBP(%rdi), %rbp
    mov SVM_GS_RSI(%rdi), %rsi
    mov SVM_GS_R8(%rdi), %r8
    mov SVM_GS_R9(%rdi), %r9
    mov SVM_GS_R10(%rdi), %r10
    mov SVM_GS_R11(%rdi), %r11
    mov SVM_GS_R12(%rdi), %r12
    mov SVM_GS_R13(%rdi), %r13
    mov SVM_GS_R14(%rdi), %r14
    mov SVM_GS_R15(%rdi), %r15
    mov SVM_GS_RDI(%rdi), %rdi

    // Enter the guest. On #VMEXIT, hardware restores host RSP and host RAX
    // (= guest_vmcb_pa) from HSAVE, clears GIF = 0, and resumes at the next instruction.
    vmrun %rax

    // Save additional guest state back into the guest VMCB while `%rax` still holds
    // `guest_vmcb_pa` (restored from HSAVE by #VMEXIT).
    vmsave %rax

    // Recover `svm_state` from the host stack into `%rax` (guest RAX is already saved
    // in the guest VMCB by hardware) and save the remaining guest GPRs.
    mov (%rsp), %rax
    mov %rcx, SVM_GS_RCX(%rax)
    mov %rdx, SVM_GS_RDX(%rax)
    mov %rbx, SVM_GS_RBX(%rax)
    mov %rbp, SVM_GS_RBP(%rax)
    mov %rsi, SVM_GS_RSI(%rax)
    mov %rdi, SVM_GS_RDI(%rax)
    mov %r8, SVM_GS_R8(%rax)
    mov %r9, SVM_GS_R9(%rax)
    mov %r10, SVM_GS_R10(%rax)
    mov %r11, SVM_GS_R11(%rax)
    mov %r12, SVM_GS_R12(%rax)
    mov %r13, SVM_GS_R13(%rax)
    mov %r14, SVM_GS_R14(%rax)
    mov %r15, SVM_GS_R15(%rax)

    // Pop `svm_state` into `%rdi` and restore additional host state from the per-CPU
    // host VMCB page.
    pop_value %rdi
    mov SVM_HS_VMCB_PA(%rdi), %rax
    vmload %rax

    // Zero guest-controlled GPRs to prevent speculative execution from observing
    // guest-controlled values after #VMEXIT (and before restoring host registers / GIF).
    xor %eax, %eax
    xor %ebx, %ebx
    xor %ecx, %ecx
    xor %edx, %edx
    xor %esi, %esi
    xor %edi, %edi
    xor %ebp, %ebp
    xor %r8d, %r8d
    xor %r9d, %r9d
    xor %r10d, %r10d
    xor %r11d, %r11d
    xor %r12d, %r12d
    xor %r13d, %r13d
    xor %r14d, %r14d
    xor %r15d, %r15d

    // Pop `fill_ras` (restoring 16-byte stack alignment) and, if requested, overwrite
    // the return address stack before `stgi` and `ret` so neither a pending NMI
    // delivered at `stgi` nor `svm_enter_asm`'s own `ret` can use guest-poisoned RSB
    // entries. `x86_ras_fill` preserves all GPRs and clobbers only RFLAGS (restored by
    // `popf` below).
    pop_value %rax
    testb %al, %al
    jz .Lskip_ras_fill
    call x86_ras_fill
.Lskip_ras_fill:
    xor %eax, %eax

    // Restore host flags (saved before `sti`, so IF = 0) and callee-saved registers
    // before re-enabling GIF so any pending NMI delivered at `stgi` sees the full host
    // frame and accurate frame-pointer / DWARF unwinding.
    popf
    .cfi_adjust_cfa_offset -8
    pop_reg %r12
    pop_reg %r13
    pop_reg %r14
    pop_reg %r15
    pop_reg %rbp
    pop_reg %rbx

    // Ensure local interrupts remain masked (RFLAGS.IF = 0) before setting GIF = 1 so
    // pending maskable interrupts remain deferred until the caller handles them or
    // drops AutoVmcb, while pending NMIs are delivered immediately upon STGI with the
    // host frame and RAS restored.
    cli
    stgi

    RET_AND_SPECULATION_POSTFENCE
END_FUNCTION(svm_enter_asm)
