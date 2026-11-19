// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_PV_PRIV_H_
#define ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_PV_PRIV_H_

struct PvClockState;

// Implemented in Rust in arch/x86/hypervisor/pv.rs; exported from pv_ffi.rs.
//
// TODO(https://fxbug.dev/576430432): Remove once vcpu.cc is ported to Rust.
extern "C" {
void rust_pv_clock_update_system_time(PvClockState* pv_clock);
}  // extern "C"

// Updates guest system time. If updates disabled does nothing.
inline void pv_clock_update_system_time(PvClockState* pv_clock) {
  rust_pv_clock_update_system_time(pv_clock);
}

#endif  // ZIRCON_KERNEL_ARCH_X86_HYPERVISOR_PV_PRIV_H_
