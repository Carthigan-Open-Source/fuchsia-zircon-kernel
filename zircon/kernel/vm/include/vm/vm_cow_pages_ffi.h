// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_FFI_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_FFI_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <kernel/ffi.h>

#include "vm/discardable_vmo_tracker.h"
#include "vm/vm_cow_pages.h"
__BEGIN_CDECLS

FFI_ALWAYS_INLINE void* cpp_vm_cow_pages_state(VmCowPages* cow);

// The Rust `VmCowRange` in vm_cow_pages.rs mirrors this struct.
static_assert(sizeof(VmCowRange) == 16);
static_assert(alignof(VmCowRange) == 8);
static_assert(offsetof(VmCowRange, offset) == 0);
static_assert(offsetof(VmCowRange, len) == 8);

void* cpp_vm_cow_pages_get_ref_counted(const VmCowPages* cow);
// Allocates a new VmCowPages with no page source and no discardable tracker, in the Init state.
// Returns an owned pointer, which the caller must adopt, or nullptr if the allocation fails.
// TODO(https://fxbug.dev/531878739): Remove once VmCowPages creation is ported to Rust.
VmCowPages* cpp_vm_cow_pages_create(uint32_t options, uint32_t pmm_alloc_flags, uint64_t size,
                                    uint64_t lock_order);
void cpp_vm_cow_pages_free(VmCowPages* cow);
bool cpp_vm_cow_pages_lock_is_held(const VmCowPages* cow);
__PURE DiscardableVmoTracker* cpp_vm_cow_pages_discardable_tracker(const VmCowPages* cow);
void* cpp_vm_cow_pages_get_lock(const VmCowPages* cow);
// Invoke the VmCowPages::DebugForEachDescendantFunction that |visit_fn| points at.
zx_status_t cpp_vm_cow_pages_call_descendant_fn(void* visit_fn, VmCowPages* cow, uint32_t depth);
VmCowPages* cpp_vm_cow_pages_upgrade_from_raw(VmCowPages* cow);
__PURE VmObjectPaged* cpp_vm_cow_pages_get_paged_backlink_locked(const VmCowPages* cow);
void cpp_vm_cow_pages_set_paged_backlink_locked(VmCowPages* cow, VmObjectPaged* ref);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_FFI_H_
