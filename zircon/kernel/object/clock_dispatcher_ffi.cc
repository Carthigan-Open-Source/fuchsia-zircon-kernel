// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <zircon/errors.h>

#include <kernel/ffi.h>
#include <object/clock_dispatcher.h>
#include <object/handle.h>

#include <ktl/enforce.h>

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE zx_status_t
cpp_clock_dispatcher_create(uint64_t options, zx_time_t backstop_time, VmObjectPaged* vmo,
                            ffi::Uninitialized<KernelHandle<ClockDispatcher>>* handle_out) {
  return ClockDispatcher::Create(options, backstop_time, vmo, handle_out);
}

}  // extern "C"
