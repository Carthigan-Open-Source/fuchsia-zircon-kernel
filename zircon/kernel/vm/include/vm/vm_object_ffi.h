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

#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>

#include "vm/vm_mapping_observer.h"
#include "vm/vm_object.h"

// Size and alignment of `VmObject::ChildListLock` (`Lock<CriticalMutex>`), bridged from C++ to
// Rust (`vm_object.rs`) via `cpp_vm_object_child_list_lock()`. Rust asserts both values.
constexpr size_t kVmObjectChildListLockSize = sizeof(Lock<CriticalMutex>);
constexpr size_t kVmObjectChildListLockAlign = alignof(Lock<CriticalMutex>);

using VmObjectMappingTree = VmObject::MappingTree;
using VmObjectMappingTreeCursor = VmObject::MappingTree::const_iterator;
constexpr size_t kVmObjectMappingTreeCursorSize = sizeof(VmObjectMappingTreeCursor);
constexpr size_t kVmObjectMappingTreeCursorAlign = alignof(VmObjectMappingTreeCursor);
using VmMappingObserverState = VmMappingObserver::State;

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
__BEGIN_CDECLS

FFI_ALWAYS_INLINE void* cpp_vm_object_child_list_lock();
FFI_ALWAYS_INLINE void cpp_vm_object_child_observer_on_zero_child(VmObjectChildObserver* observer);

FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_construct(
    ffi::Uninitialized<VmObjectMappingTree>* tree);
FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_destroy(VmObjectMappingTree* tree);
FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_insert(VmObjectMappingTree* tree,
                                                         uint64_t object_offset,
                                                         VmMapping* mapping);
FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_erase(VmObjectMappingTree* tree,
                                                        uint64_t object_offset,
                                                        const VmMapping* mapping);
FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_begin(
    const VmObjectMappingTree* tree, ffi::Uninitialized<VmObjectMappingTreeCursor>* out_cursor);
// TODO(https://fxbug.dev/528405969): Remove cfi_unchecked_callee once cross-language
// CFI between Clang C++ and rustc is supported in the kernel.
FFI_ALWAYS_INLINE zx_status_t cpp_vm_object_mapping_tree_walk(
    const VmObjectMappingTree* tree,
    zx_status_t (*subtree)(const VmMappingObserverState* state, void* ctx)
        [[clang::cfi_unchecked_callee]],
    zx_status_t (*leaf)(const VmMappingObserverState* state, const VmObjectMappingTreeCursor* first,
                        const VmObjectMappingTreeCursor* last, void* ctx)
        [[clang::cfi_unchecked_callee]],
    void* ctx);
FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_cursor_is_valid(
    const VmObjectMappingTreeCursor* cursor);
FFI_ALWAYS_INLINE const VmMapping* cpp_vm_object_mapping_tree_cursor_get(
    const VmObjectMappingTreeCursor* cursor);
FFI_ALWAYS_INLINE void cpp_vm_object_mapping_tree_cursor_next(VmObjectMappingTreeCursor* cursor);
FFI_ALWAYS_INLINE bool cpp_vm_object_mapping_tree_cursor_eq(const VmObjectMappingTreeCursor* cursor,
                                                            const VmObjectMappingTreeCursor* other);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_FFI_H_
