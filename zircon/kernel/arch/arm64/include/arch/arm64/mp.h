// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_

// Offsets of fields of `Arm64Percpu` (pointed to by `x20`), used by assembly.
// Validated at compile time in `//zircon/kernel/arch/arm64/src/mp.rs`.
#define PERCPU_IN_RESTRICTED_MODE 32

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_MP_H_
