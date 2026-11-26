// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_FFI_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <arch/aspace.h>
#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>

#include "vm/vm_object.h"

// Size and alignment of the singleton `VmDeferredDeleter` lock owned by Rust (vm_object.rs),
// which C++ uses as `Lock<CriticalMutex>`. Rust asserts both values.
constexpr size_t kVmDeferredDeleteLockSize = sizeof(Lock<CriticalMutex>);
constexpr size_t kVmDeferredDeleteLockAlign = alignof(Lock<CriticalMutex>);

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
__BEGIN_CDECLS

FFI_ALWAYS_INLINE void* cpp_vm_object_get_ref_counted(const VmObject* vmo);
FFI_ALWAYS_INLINE void cpp_vm_object_free(VmObject* vmo);
FFI_ALWAYS_INLINE void cpp_vm_object_assert_canary(const VmObject* vmo);
FFI_ALWAYS_INLINE bool cpp_vm_object_is_paged(const VmObject* vmo);
FFI_ALWAYS_INLINE uint32_t cpp_vm_object_options(const VmObject* vmo);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_set_name(VmObject* vmo, const char* name, size_t len);
FFI_ALWAYS_INLINE void cpp_vm_object_get_name(const VmObject* vmo, char* out_name, size_t len);
FFI_ALWAYS_INLINE void cpp_vm_object_get_name_locked(const VmObject* vmo, char* out_name,
                                                     size_t len);
FFI_ALWAYS_INLINE void cpp_vm_object_set_child_observer(VmObject* vmo,
                                                        VmObjectChildObserver* child_observer);
FFI_ALWAYS_INLINE arch_mmu_flags_t cpp_vm_object_get_mapping_cache_policy(const VmObject* vmo);
FFI_ALWAYS_INLINE arch_mmu_flags_t
cpp_vm_object_get_mapping_cache_policy_locked(const VmObject* vmo);
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_add_mapping_locked(VmObject* vmo, VmMapping* mapping);
FFI_ALWAYS_INLINE void cpp_vm_object_remove_mapping_locked(VmObject* vmo, VmMapping* mapping);
FFI_ALWAYS_INLINE void cpp_vm_object_set_user_id(VmObject* vmo, uint64_t user_id);
FFI_ALWAYS_INLINE uint64_t cpp_vm_object_user_id(const VmObject* vmo);
FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_children(const VmObject* vmo);
FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_mappings(const VmObject* vmo);
FFI_ALWAYS_INLINE uint32_t cpp_vm_object_num_mappings_locked(const VmObject* vmo);
FFI_ALWAYS_INLINE uint32_t cpp_vm_object_share_count(const VmObject* vmo);

// Takes ownership of the reference count carried by |vmo| (as produced by fbl::ExportToRawPtr or
// Rust's RefPtr::into_raw) and passes it to VmDeferredDeleter::DoDeferredDelete.
FFI_ALWAYS_INLINE void cpp_vm_deferred_deleter_do_deferred_delete(VmObject* vmo);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_FFI_H_
