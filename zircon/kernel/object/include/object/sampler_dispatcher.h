// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SAMPLER_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SAMPLER_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class SamplerDispatcher;
extern "C" {
zx_status_t cpp_sampler_dispatcher_create(
    ffi::Uninitialized<KernelHandle<SamplerDispatcher>>* handle_out);
}

// A Sampler manages sampling threads and writing the results out to per cpu buffers.
class SamplerDispatcher final : public Dispatcher, public fbl::Recyclable<SamplerDispatcher> {
 public:
  ~SamplerDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<SamplerDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_sampler_dispatcher_create(
      ffi::Uninitialized<KernelHandle<SamplerDispatcher>>*);
  SamplerDispatcher();

  OpaqueStorage<kSamplerDispatcherStateSize, kSamplerDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SAMPLER_DISPATCHER_H_
