// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_STREAM_SIZE_MANAGER_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_STREAM_SIZE_MANAGER_H_

#include <zircon/compiler.h>

#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <kernel/ffi.h>

class StreamSizeManager;

__BEGIN_CDECLS

void rust_stream_size_manager_recycle(StreamSizeManager* stream_size_manager);

__END_CDECLS

class StreamSizeManager : public fbl::RefCounted<StreamSizeManager>,
                          public fbl::Recyclable<StreamSizeManager> {
 public:
  // TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
  FFI_ALWAYS_INLINE void fbl_recycle() { rust_stream_size_manager_recycle(this); }

 private:
  StreamSizeManager() = default;
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_STREAM_SIZE_MANAGER_H_
