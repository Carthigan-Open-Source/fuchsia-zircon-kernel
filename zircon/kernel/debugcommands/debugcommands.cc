// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2012 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <stddef.h>
#include <stdio.h>
#include <string.h>

#include "debugcommands_ffi.h"

extern "C" {

// Remains in C++ because it tests Clang's compiler-inserted stack protector (`__stack_chk_fail`);
// kernel Rust is not currently compiled with `-Zstack-protector`.
int cpp_crash_stack_guard() {
  printf("attempting to crash\n");
  // Attempt to crash by overwriting the compiler-inserted stack guard.
  constexpr size_t kSize = 128;
  // alloca should never be used outside of test code.
  char* p = static_cast<char*>(__builtin_alloca(kSize));
  // Hide the buffer's size from the optimizer, which would otherwise delete the overflowing
  // stores.
  __asm__("" : "+r"(p));
  memset(p, 0x45, 2 * kSize);
  return -1;
}

}  // extern "C"
