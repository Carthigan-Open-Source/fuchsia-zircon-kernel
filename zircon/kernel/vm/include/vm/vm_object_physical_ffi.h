// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_FFI_H_

#include <stdint.h>
#include <sys/types.h>
#include <zircon/compiler.h>

#include <kernel/ffi.h>

#include "vm/vm_object_physical.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
__BEGIN_CDECLS

FFI_ALWAYS_INLINE void cpp_vm_object_physical_free(VmObjectPhysical* vmo);
FFI_ALWAYS_INLINE VmObjectPhysical* cpp_vm_object_physical_alloc(paddr_t base, uint64_t size,
                                                                 bool is_slice,
                                                                 uint64_t parent_user_id);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_FFI_H_
