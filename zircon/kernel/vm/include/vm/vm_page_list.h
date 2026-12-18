// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_

#include <align.h>
#include <assert.h>
#include <bits.h>
#include <lib/page/size.h>
#include <stdint.h>

#include <vm/vm_constants.h>

// The page list is implemented in Rust (//zircon/kernel/vm/vm_page_list.rs). Only the definitions
// that C++ still uses remain here.

class VmPageOrMarker {
 public:
  // Minimal wrapper around a uint32_t to provide stronger typing in code to prevent accidental
  // mixing of references and other values.
  class ReferenceValue {
   public:
    // The number of low bits in a reference that must be zero so that the page list can use them
    // for its type tag.
    static constexpr int kAlignBits = kVmPageListTypeBits;

    explicit constexpr ReferenceValue(uint32_t raw) : value_(raw) {
      DEBUG_ASSERT((value_ & BIT_MASK32(kAlignBits)) == 0);
    }

    uint32_t value() const { return value_; }

   private:
    uint32_t value_;
  };
};

class VmPageList {
 public:
  // Allow the implementation to use a one-past-the-end for VmPageListNode offsets.
  static constexpr uint64_t MAX_SIZE = ROUNDDOWN(UINT64_MAX, kVmPageListFanOut* kPageSize);
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_
