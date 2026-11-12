// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_

#include <zircon/types.h>

#include "vm/vm_aspace.h"

extern "C" {

fbl::RefCounted<VmAspace>* cpp_vm_aspace_get_ref_counted(VmAspace* aspace);
void* cpp_vm_aspace_state(VmAspace* aspace);
void* cpp_vm_aspace_canary(VmAspace* aspace);
VmAspace* cpp_vm_aspace_create(VmAspace::Type type, const char* name);
VmAspace* cpp_vm_aspace_create_with_opts(vaddr_t base, size_t size, VmAspace::Type type,
                                         const char* name, VmAspace::ShareOpt share_opt);
VmAspace* cpp_vm_aspace_create_unified(VmAspace* shared, VmAspace* restricted, const char* name);
VmAspace* cpp_vm_aspace_kernel_aspace();
void cpp_vm_aspace_kernel_aspace_init_pre_heap();
zx_status_t cpp_vm_aspace_destroy(VmAspace* aspace);
zx_status_t cpp_vm_aspace_get_memory_usage(VmAspace* aspace, VmAspace::vm_usage_t* usage);
void cpp_vm_aspace_drop_all_user_page_tables();
void cpp_vm_aspace_dump_all_aspaces(bool verbose);
void cpp_vm_aspace_harvest_all_user_accessed_bits(
    ArchVmAspaceInterface::NonTerminalAction non_terminal_action,
    ArchVmAspaceInterface::TerminalAction terminal_action);
void cpp_vm_aspace_free(VmAspace* aspace);
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_
