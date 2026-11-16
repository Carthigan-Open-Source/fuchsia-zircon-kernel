// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VMM_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VMM_FFI_H_

#include <stdint.h>
#include <sys/types.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

class VmAspace;

__BEGIN_CDECLS

zx_status_t cpp_vmm_page_fault_handler(vaddr_t addr, uint32_t pf_flags);
void cpp_vmm_set_active_aspace(VmAspace* aspace);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VMM_FFI_H_
