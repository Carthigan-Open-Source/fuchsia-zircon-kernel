// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/timer_dispatcher.h"

#include <zircon/errors.h>

#include <fbl/alloc_checker.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>

#include <ktl/enforce.h>

zx_status_t cpp_timer_dispatcher_create(
    uint32_t options, zx_clock_t clock_id,
    ffi::Uninitialized<KernelHandle<TimerDispatcher>>* handle_out) {
  fbl::AllocChecker ac;
  auto disp = fbl::AdoptRef(new (&ac) TimerDispatcher(options, clock_id));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  handle_out->Initialize(ktl::move(disp));
  return ZX_OK;
}

TimerDispatcher::TimerDispatcher(uint32_t options, zx_clock_t clock_id)
    : dispatcher_storage_(DispatcherKind::kTimer, 0u) {
  DISPATCHER_VERIFY_OFFSET(TimerDispatcher, kTimerDispatcherStateOffset);
  rust_timer_dispatcher_state_init(&opaque_storage_, this, options, clock_id);
}

IMPLEMENT_DISPATCHER_RUST_STATE(TimerDispatcher, rust_timer_dispatcher_state_destroy)

IMPLEMENT_DISPATCHER_DELETE(TimerDispatcher, cpp_timer_dispatcher_delete)
