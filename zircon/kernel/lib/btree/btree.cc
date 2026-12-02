// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/btree.h>

// Trampolines into the Rust global btree slab allocators. The contracts of these functions are
// documented at their definitions in src/global_slab_allocator.rs.
extern "C" {
void* rust_btree_global_slab_allocator_allocate(size_t size_align);
void rust_btree_global_slab_allocator_deallocate(size_t size_align, void* ptr);
}  // extern "C"

namespace btree {

void* GlobalSlabAllocator::allocate(size_t size_align) {
  return rust_btree_global_slab_allocator_allocate(size_align);
}

void GlobalSlabAllocator::deallocate(size_t size_align, void* ptr) {
  rust_btree_global_slab_allocator_deallocate(size_align, ptr);
}

}  // namespace btree
