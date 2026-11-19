// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_

extern "C" {

// Implemented in Rust (arch.rs); backs ArchIdlePowerThread::EnterIdleState().
void arch_enter_idle_state();

}  // extern "C"

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_ARM64_FFI_H_
