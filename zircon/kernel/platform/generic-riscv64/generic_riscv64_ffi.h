// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PLATFORM_GENERIC_RISCV64_GENERIC_RISCV64_FFI_H_
#define ZIRCON_KERNEL_PLATFORM_GENERIC_RISCV64_GENERIC_RISCV64_FFI_H_

#include <lib/zbi-format/driver-config.h>
#include <zircon/compiler.h>

__BEGIN_CDECLS

// The Rust platform's entry points behind <dev/init.h>.

void rust_platform_driver_handoff_early(const zbi_dcfg_riscv_plic_driver_t* plic_driver,
                                        const zbi_dcfg_riscv_generic_timer_driver_t* timer_driver);
void rust_platform_driver_handoff_post_vm(const zbi_dcfg_riscv_plic_driver_t* plic_driver);
void rust_platform_driver_handoff_late(const zbi_dcfg_riscv_plic_driver_t* plic_driver);

__END_CDECLS

#endif  // ZIRCON_KERNEL_PLATFORM_GENERIC_RISCV64_GENERIC_RISCV64_FFI_H_
