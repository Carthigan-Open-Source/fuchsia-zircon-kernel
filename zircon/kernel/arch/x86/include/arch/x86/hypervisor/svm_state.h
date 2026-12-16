// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_SVM_STATE_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_SVM_STATE_H_

// LINT.IfChange(svm_state_offsets)
#define SVM_HS_VMCB_PA 0
#define SVM_HS_XCR0 (SVM_HS_VMCB_PA + 8)

#define SVM_GS_VMCB_PA (SVM_HS_XCR0 + 8)
#define SVM_GS_RCX (SVM_GS_VMCB_PA + 8)
#define SVM_GS_RDX (SVM_GS_RCX + 8)
#define SVM_GS_RBX (SVM_GS_RDX + 8)
#define SVM_GS_RBP (SVM_GS_RBX + 8)
#define SVM_GS_RSI (SVM_GS_RBP + 8)
#define SVM_GS_RDI (SVM_GS_RSI + 8)
#define SVM_GS_R8 (SVM_GS_RDI + 8)
#define SVM_GS_R9 (SVM_GS_R8 + 8)
#define SVM_GS_R10 (SVM_GS_R9 + 8)
#define SVM_GS_R11 (SVM_GS_R10 + 8)
#define SVM_GS_R12 (SVM_GS_R11 + 8)
#define SVM_GS_R13 (SVM_GS_R12 + 8)
#define SVM_GS_R14 (SVM_GS_R13 + 8)
#define SVM_GS_R15 (SVM_GS_R14 + 8)
// LINT.ThenChange(//zircon/kernel/arch/x86/hypervisor/svm/state.rs:svm_state_offsets)

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_SVM_STATE_H_
