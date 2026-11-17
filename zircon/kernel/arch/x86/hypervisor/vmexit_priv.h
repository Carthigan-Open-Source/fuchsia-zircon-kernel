// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMEXIT_PRIV_H_
#define ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMEXIT_PRIV_H_

#include <lib/zx/result.h>
#include <zircon/types.h>

typedef struct zx_port_packet zx_port_packet_t;

class AutoVmcs;
struct GuestState;
struct LocalApicState;
struct PvClockState;

namespace hypervisor {
class GuestPhysicalAspace;
class TrapMap;
}  // namespace hypervisor

// Implemented in Rust in arch/x86/hypervisor/vmexit.rs; exported from vmexit_ffi.rs.
//
// TODO(https://fxbug.dev/576430432): Remove once vcpu.cc is ported to Rust.
extern "C" {
zx_status_t rust_vmexit_handler(AutoVmcs* vmcs, GuestState* guest_state,
                                LocalApicState* local_apic_state, PvClockState* pv_clock,
                                const hypervisor::GuestPhysicalAspace* gpa,
                                const hypervisor::TrapMap* traps, zx_port_packet_t* packet);
}  // extern "C"

inline zx::result<> vmexit_handler(AutoVmcs& vmcs, GuestState& guest_state,
                                   LocalApicState& local_apic_state, PvClockState& pv_clock,
                                   const hypervisor::GuestPhysicalAspace& gpa,
                                   const hypervisor::TrapMap& traps, zx_port_packet_t& packet) {
  return zx::make_result(rust_vmexit_handler(&vmcs, &guest_state, &local_apic_state, &pv_clock,
                                             &gpa, &traps, &packet));
}

#endif  // ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_VMEXIT_PRIV_H_
