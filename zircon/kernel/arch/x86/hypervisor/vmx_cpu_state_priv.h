// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMX_CPU_STATE_PRIV_H_
#define ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMX_CPU_STATE_PRIV_H_

#include <lib/zx/result.h>
#include <zircon/types.h>

#include <arch/hypervisor.h>

// clang-format off

#define X86_MSR_IA32_VMX_CR0_FIXED0         0x0486 // CR0 bits fixed to 1 in VMX (if 1)
#define X86_MSR_IA32_VMX_CR0_FIXED1         0x0487 // CR0 bits fixed to 0 in VMX (if 0)
#define X86_MSR_IA32_VMX_CR4_FIXED0         0x0488 // CR4 bits fixed to 1 in VMX (if 1)
#define X86_MSR_IA32_VMX_CR4_FIXED1         0x0489 // CR4 bits fixed to 0 in VMX (if 0)

// clang-format on

struct VmxInfo;

// Implemented in Rust in arch/x86/hypervisor/vmx_cpu_state.rs; exported from vmx_cpu_state_ffi.rs.
// TODO(https://fxbug.dev/576430432): Remove these once vcpu.cc and vmx_test.cc are ported to Rust.
extern "C" {
void rust_vmx_info_init(VmxInfo* info);
zx_status_t rust_alloc_vmx_state();
void rust_free_vmx_state();
bool rust_cr_is_invalid(uint64_t cr_value, uint32_t fixed0_msr, uint32_t fixed1_msr);
}  // extern "C"

/* Stores VMX info from the IA32_VMX_BASIC MSR. */
struct VmxInfo {
  uint32_t revision_id;
  uint16_t region_size;
  bool write_back;
  bool io_exit_info;
  bool vmx_controls;

  // Initialized by the Rust `VmxInfo::new`, which this is layout-compatible with.
  VmxInfo() { rust_vmx_info_init(this); }
};

/* VMX region to be used with both VMXON and VMCS. */
struct VmxRegion {
  uint32_t revision_id;
};

inline zx::result<> alloc_vmx_state() { return zx::make_result(rust_alloc_vmx_state()); }
inline void free_vmx_state() { rust_free_vmx_state(); }
inline bool cr_is_invalid(uint64_t cr_value, uint32_t fixed0_msr, uint32_t fixed1_msr) {
  return rust_cr_is_invalid(cr_value, fixed0_msr, fixed1_msr);
}

#endif  // ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMX_CPU_STATE_PRIV_H_
