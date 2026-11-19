// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_

#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#include <fbl/ref_counted.h>
#include <kernel/ffi.h>

#include "vm/vm_aspace.h"

extern "C" {

fbl::RefCounted<VmAspace>* cpp_vm_aspace_get_ref_counted(VmAspace* aspace);
void cpp_vm_aspace_construct(ffi::Uninitialized<VmAspace>* storage, vaddr_t base, size_t size,
                             uint8_t type, const char* name, size_t name_len);
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_FFI_H_
