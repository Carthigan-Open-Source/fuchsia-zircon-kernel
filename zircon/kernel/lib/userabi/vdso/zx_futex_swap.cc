// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/errors.h>

#include "private.h"

__EXPORT zx_status_t _zx_futex_swap(const zx_futex_t* wake_ptr, const zx_futex_t* wait_ptr,
                                    int32_t current_value, zx_handle_t new_futex_owner,
                                    zx_instant_mono_t deadline) {
  // An interruption before the wake on `wake_ptr` restarts the whole swap. An interruption after
  // the wake (`ZX_ERR_INTERNAL_INTR_RETRY`) resumes only the wait: retrying the swap would wake a
  // second waiter on `wake_ptr`, whereas `zx_futex_wait` re-checks `*wait_ptr == current_value`.
  zx_status_t status;
  do {
    status =
        SYSCALL_zx_futex_swap_noretry(wake_ptr, wait_ptr, current_value, new_futex_owner, deadline);
  } while (unlikely(status == ZX_ERR_INTERNAL_INTR_SWAP_RESTART));
  while (unlikely(status == ZX_ERR_INTERNAL_INTR_RETRY)) {
    status = SYSCALL_zx_futex_wait(wait_ptr, current_value, new_futex_owner, deadline);
  }
  return status;
}

VDSO_INTERFACE_FUNCTION(zx_futex_swap);
