// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_NEW_H_
#define ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_NEW_H_

#include <lib/memalloc/range.h>
#include <lib/trivial-allocator/basic-leaky-allocator.h>
#include <lib/trivial-allocator/new.h>
#include <lib/trivial-allocator/page-allocator.h>

#include <ktl/type_traits.h>
#include <phys/address-space/address-space.h>
#include <phys/allocation/allocation.h>

// This makes it possible to do `new (PhysNew<memalloc::Type::kFoo>(), ac) T`
// and the like.  Each allocator object lives for the lifetime of physboot.
// Any space each one may have allocated during its lifetime will either be
// completely reused after handoff or it will be preserved for a particular
// handoff purpose, depending on its memalloc::Type.

template <memalloc::Type Type>
auto& PhysNew() {
  // This is function-local so it can be non-constinit.
  static trivial_allocator::BasicLeakyAllocator allocator(
      trivial_allocator::PageAllocator<TypedMemoryAllocation<Type>>{AddressSpace::PageSize()});
  static_assert(ktl::is_trivially_destructible_v<decltype(allocator)>);
  return allocator;
}

#endif  // ZIRCON_KERNEL_PHYS_MEMORY_INCLUDE_PHYS_MEMORY_NEW_H_
