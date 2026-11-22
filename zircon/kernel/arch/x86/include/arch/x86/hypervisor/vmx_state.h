// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_VMX_STATE_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_VMX_STATE_H_

// LINT.IfChange(vmx_state_offsets)
#define VS_RESUME 0

#define HS_RSP (VS_RESUME + 8)
#define HS_XCR0 (HS_RSP + 8)

#define GS_RAX (HS_XCR0 + 8)
#define GS_RCX (GS_RAX + 8)
#define GS_RDX (GS_RCX + 8)
#define GS_RBX (GS_RDX + 8)
#define GS_RBP (GS_RBX + 8)
#define GS_RSI (GS_RBP + 8)
#define GS_RDI (GS_RSI + 8)
#define GS_R8 (GS_RDI + 8)
#define GS_R9 (GS_R8 + 8)
#define GS_R10 (GS_R9 + 8)
#define GS_R11 (GS_R10 + 8)
#define GS_R12 (GS_R11 + 8)
#define GS_R13 (GS_R12 + 8)
#define GS_R14 (GS_R13 + 8)
#define GS_R15 (GS_R14 + 8)
#define GS_CR2 (GS_R15 + 8)
// LINT.ThenChange(//zircon/kernel/arch/x86/hypervisor/vmx_state.rs:vmx_state_offsets)

#ifndef __ASSEMBLER__

// Implemented in Rust in arch/x86/hypervisor/vmx_cpu_state.rs; exported from vmx_cpu_state_ffi.rs.
extern "C" bool rust_vmx_ept_supports_large_pages();

inline bool vmx_ept_supports_large_pages() { return rust_vmx_ept_supports_large_pages(); }

#endif  // __ASSEMBLER__

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_HYPERVISOR_VMX_STATE_H_
