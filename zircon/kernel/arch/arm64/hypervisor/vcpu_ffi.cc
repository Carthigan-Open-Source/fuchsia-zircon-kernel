// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <arch/hypervisor.h>
#include <kernel/ffi.h>

extern "C" {

// TODO(https://fxbug.dev/572853263): Remove this FFI shim once GichState and vcpu.cc are ported
// to Rust.
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_gich_state_is_using_list_register(const GichState* gich_state) {
  return gich_state->IsUsingListRegister();
}

}  // extern "C"
