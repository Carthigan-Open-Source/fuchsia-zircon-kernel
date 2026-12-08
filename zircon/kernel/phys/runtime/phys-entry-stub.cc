// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <phys/runtime/main.h>

// TODO(https://fxbug.dev/583899526): A shim between the asm and main C++
// entry points, to be replaced with a Rust implementation.
extern "C" [[noreturn]] void phys_entry(void* bootloader_data,
                                        arch::EarlyTicks ticks) PHYS_SINGLETHREAD {
  CppPhysMain(bootloader_data, ticks);
}
