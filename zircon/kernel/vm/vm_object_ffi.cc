// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_object_ffi.h"

#include <kernel/ffi.h>

#include "vm/vm_object.h"

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" {

FFI_ALWAYS_INLINE void cpp_vm_object_child_observer_on_zero_child(VmObjectChildObserver* observer) {
  observer->OnZeroChild();
}

}  // extern "C"
