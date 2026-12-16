// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/process.h>
#include <lib/zx/suspend_token.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>

#include <string_view>

#include <zxtest/zxtest.h>

namespace {

constexpr std::string_view kThreadName = "exceptions-suspend-crash-thread";

// This test verifies that a thread can be suspended after it has crashed and
// triggered an exception.
TEST(ExceptionsTest, Suspend) {
  zx::thread crash_thread;
  ASSERT_OK(zx::thread::create(*zx::process::self(), kThreadName.data(), kThreadName.size(), 0,
                               &crash_thread));

  // Set up to receive thread exceptions for the new thread.
  zx::channel exception_channel;
  ASSERT_OK(crash_thread.create_exception_channel(0, &exception_channel));

  // Start it running with an invalid PC and SP so it crashes.
  ASSERT_OK(crash_thread.start(0, 0, 0, 0));

  // Wait for the exception channel to be readable. This will happen when the
  // new thread crashes and triggers the exception.
  zx_signals_t pending;
  ASSERT_OK(exception_channel.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                       zx::time::infinite(), &pending));
  ASSERT_NE(0u, pending & ZX_CHANNEL_READABLE, "exception channel peer closed");

  // Read the exception message.
  zx::exception exc;
  zx_exception_info_t exc_info;
  uint32_t nbytes, nhandles;
  ASSERT_OK(exception_channel.read(0, &exc_info, exc.reset_and_get_address(), sizeof(exc_info), 1,
                                   &nbytes, &nhandles));
  ASSERT_EQ(sizeof(exc_info), nbytes);
  ASSERT_EQ(1u, nhandles);

  // Now the thread is blocked in the exception, and will stay that way while
  // we keep the exception handle alive.  It should also be possible to get it
  // into suspended state while it's stuck there, so a debugger or suchlike
  // could examine its registers and so forth.
  zx::suspend_token token;
  ASSERT_OK(crash_thread.suspend(&token));

  ASSERT_OK(crash_thread.wait_one(ZX_THREAD_SUSPENDED | ZX_THREAD_TERMINATED, zx::time::infinite(),
                                  &pending));
  ASSERT_NE(0u, pending & ZX_THREAD_SUSPENDED);

  zx_thread_state_general_regs_t regs = {};
  ASSERT_OK(crash_thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)));

  // Terminate the crashing thread cleanly when the exception and suspend token
  // are closed instead of escalating the unhandled fault to the test process.
  constexpr uint32_t kExceptionState = ZX_EXCEPTION_STATE_THREAD_EXIT;
  ASSERT_OK(exc.set_property(ZX_PROP_EXCEPTION_STATE, &kExceptionState, sizeof(kExceptionState)));
  exc.reset();
  token.reset();
  ASSERT_OK(crash_thread.wait_one(ZX_THREAD_TERMINATED, zx::time::infinite(), &pending));
}

}  // namespace
