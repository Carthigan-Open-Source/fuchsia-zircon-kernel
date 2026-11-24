// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_HYPERVISOR_VMEXIT_PRIV_H_
#define ZIRCON_KERNEL_ARCH_ARM64_HYPERVISOR_VMEXIT_PRIV_H_

#include <lib/zx/result.h>
#include <stdint.h>
#include <zircon/syscalls/port.h>
#include <zircon/types.h>

#include <hypervisor/aspace.h>
#include <hypervisor/trap_map.h>

struct GuestState;
class GichState;

// TODO(https://fxbug.dev/572853263): Remove these FFI shims once vcpu.cc and GichState are ported
// to Rust.
extern "C" {

void rust_timer_maybe_interrupt(const GuestState* guest_state, GichState* gich_state);
zx_status_t rust_vmexit_handler(uint64_t* hcr, GuestState* guest_state, GichState* gich_state,
                                const hypervisor::GuestPhysicalAspace* gpa,
                                const hypervisor::TrapMap* traps, zx_port_packet_t* packet);

}  // extern "C"

// TODO(https://fxbug.dev/572853263): Remove once vcpu.cc is ported to Rust.
inline void timer_maybe_interrupt(const GuestState* guest_state, GichState* gich_state) {
  rust_timer_maybe_interrupt(guest_state, gich_state);
}

// TODO(https://fxbug.dev/572853263): Remove once vcpu.cc is ported to Rust.
inline zx::result<> vmexit_handler(uint64_t* hcr, GuestState* guest_state, GichState* gich_state,
                                   const hypervisor::GuestPhysicalAspace* gpa,
                                   const hypervisor::TrapMap* traps, zx_port_packet_t* packet) {
  return zx::make_result(rust_vmexit_handler(hcr, guest_state, gich_state, gpa, traps, packet));
}

#endif  // ZIRCON_KERNEL_ARCH_ARM64_HYPERVISOR_VMEXIT_PRIV_H_
