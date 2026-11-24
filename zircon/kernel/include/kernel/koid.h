// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_KOID_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_KOID_H_

#include <stddef.h>
#include <zircon/types.h>

extern "C" {

zx_koid_t rust_koid_generate();
zx_koid_t rust_koid_generate_range(size_t count);

}  // extern "C"

// Generates unique 64bit ids for kernel objects.
class KernelObjectId {
 public:
  // Allocates and returns a KOID.
  static zx_koid_t Generate() { return rust_koid_generate(); }

  // Allocates a range of sequential KOIDs and returns the first KOID in the range.
  static zx_koid_t GenerateRange(size_t count) { return rust_koid_generate_range(count); }
};

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_KOID_H_
