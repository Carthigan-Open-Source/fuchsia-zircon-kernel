// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_ARCH_EXCEPTION_H_
#define ZIRCON_KERNEL_INCLUDE_ARCH_EXCEPTION_H_

#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

struct Thread;
typedef struct arch_exception_context arch_exception_context_t;

extern "C" {
// Dispatches an exception that was raised by a syscall using
// thread_signal_policy_exception() (see <kernel/thread.h>), causing
// dispatch_user_exception() to be called with the current context. Implemented
// by arch code. |policy_exception_code| is information about the policy error
// which is stored into the zx_exception_report_t.
zx_status_t arch_dispatch_user_policy_exception(uint32_t policy_exception_code,
                                                uint32_t policy_exception_data);

// Record registers in |context| as being available to |zx_thread_read_state(),
// zx_thread_write_state()|.
//
// This is called prior to the thread stopping in an exception, and must be matched with a
// corresponding call to |arch_remove_exception_context()| prior to the thread resuming execution if
// it returns true.
__WARN_UNUSED_RESULT
bool arch_install_exception_context(Thread* thread, const arch_exception_context_t* context);

// Undo a previous call to |arch_install_exception_context()|.
void arch_remove_exception_context(Thread* thread);
}

#endif  // ZIRCON_KERNEL_INCLUDE_ARCH_EXCEPTION_H_
