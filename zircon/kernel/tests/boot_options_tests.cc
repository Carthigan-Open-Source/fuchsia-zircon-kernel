// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-options/boot-options.h>

#include <kernel/ffi.h>
#include <ktl/type_traits.h>

#include <ktl/enforce.h>

// Constructs a default C++ `BootOptions` at `opts`. Used by
// `boot_options_tests.rs`.
//
// TODO(https://fxbug.dev/576429247): Remove once the Rust is the source of
// truth and there are no C++ defaults to check against.
static_assert(ktl::is_trivially_destructible_v<BootOptions>);
extern "C" void cpp_boot_options_init_default(ffi::Uninitialized<BootOptions>* opts) {
  static_assert(alignof(ffi::Uninitialized<BootOptions>) >= alignof(BootOptions));
  opts->Initialize();
}
