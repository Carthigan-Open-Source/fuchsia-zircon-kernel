// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PROFILE_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PROFILE_DISPATCHER_H_

#include <lib/object-constants.h>
#include <zircon/types.h>

#include <kernel/ffi.h>
#include <object/dispatcher.h>
#include <object/handle.h>

class ProfileDispatcher;

extern "C" zx_status_t cpp_profile_dispatcher_create(
    void* parsed_info, ffi::Uninitialized<KernelHandle<ProfileDispatcher>>* handle_out);

class ProfileDispatcher final : public Dispatcher, public fbl::Recyclable<ProfileDispatcher> {
 public:
  ~ProfileDispatcher() final;

 protected:
  Lock<CriticalMutex>* get_lock() const final;

 private:
  friend class fbl::Recyclable<ProfileDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  friend zx_status_t cpp_profile_dispatcher_create(
      void* parsed_info, ffi::Uninitialized<KernelHandle<ProfileDispatcher>>* handle_out);
  explicit ProfileDispatcher(void* parsed_info);

  OpaqueStorage<kProfileDispatcherStateSize, kProfileDispatcherStateAlign> opaque_storage_;
};

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_PROFILE_DISPATCHER_H_
