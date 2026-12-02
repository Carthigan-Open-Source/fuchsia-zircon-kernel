// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_QUEUES_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_QUEUES_H_

#include <sys/types.h>

#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <vm/page.h>

class VmCowPages;
class PageQueues;

extern "C" {
void rust_page_queues_change_object_offset_array(PageQueues* queues, vm_page_t** pages,
                                                 VmCowPages* object, const uint64_t* offsets,
                                                 size_t count);

void rust_page_queues_remove_array_into_list(PageQueues* queues, vm_page_t** pages, size_t count,
                                             VmPageDoublyLinkedList* out_list);

void rust_page_queues_mark_accessed(PageQueues* queues, vm_page_t* page);
}  // extern "C"

// Allocated pages that are part of the cow pages in a VmObjectPaged can be placed in a page queue.
// The page queues provide a way to
//  * Classify and group pages across VMO boundaries
//  * Retrieve the VMO that a page is contained in (via a back reference stored in the vm_page_t)
// Once a page has been placed in a page queue its queue_node becomes owned by the page queue and
// must not be used until the page has been removed. It is not sufficient to call list_delete on
// the queue_node yourself as this operation is not atomic and needs to be performed whilst holding
// the PageQueues::lock_.
//
// This is an opaque handle to a PageQueues that is implemented, and owned, by Rust (see
// page_queues.rs). It has no state of its own, cannot be constructed from C++, and forwards all of
// its methods to Rust.
class PageQueues {
 public:
  PageQueues() = delete;
  ~PageQueues() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(PageQueues);

  // TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
  // Changes the backlink information for a page and should only be called by the page owner under
  // its lock (that is the VMO lock). The page must currently be in a valid page queue.
  FFI_ALWAYS_INLINE void ChangeObjectOffsetArray(vm_page_t** pages, VmCowPages* object,
                                                 uint64_t* offsets, size_t count) {
    rust_page_queues_change_object_offset_array(this, pages, object, offsets, count);
  }

  // Batched version of Remove that also places all the pages in the specified list
  FFI_ALWAYS_INLINE void RemoveArrayIntoList(vm_page_t** page, size_t count,
                                             VmPageDoublyLinkedList* out_list) {
    rust_page_queues_remove_array_into_list(this, page, count, out_list);
  }

  // Tells the page queue this page has been accessed, and it should have its position in the queues
  // updated.
  FFI_ALWAYS_INLINE void MarkAccessed(vm_page_t* page) {
    rust_page_queues_mark_accessed(this, page);
  }
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_PAGE_QUEUES_H_
