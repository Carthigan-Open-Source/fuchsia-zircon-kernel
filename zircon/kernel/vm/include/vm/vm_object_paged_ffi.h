// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_

#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <kernel/ffi.h>

#include "vm/vm_object_paged.h"

__BEGIN_CDECLS

FFI_ALWAYS_INLINE void* cpp_vm_object_paged_alloc_uninit();
FFI_ALWAYS_INLINE void cpp_vm_object_paged_free_uninit(void* mem);
FFI_ALWAYS_INLINE VmObjectPaged* cpp_vm_object_paged_init_in_place(void* mem, uint32_t options,
                                                                   VmCowPages* cow_pages);
FFI_ALWAYS_INLINE void cpp_vm_object_paged_free(VmObjectPaged* vmo);
VmObjectPaged* cpp_vm_object_paged_new(uint32_t options, VmCowPages* cow_pages,
                                       uint64_t range_offset, uint64_t range_len);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_FFI_H_
