// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/port.h>
#include <lib/zx/process.h>
#include <lib/zx/suspend_token.h>
#include <lib/zx/thread.h>
#include <zircon/errors.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>
#include <zircon/syscalls/port.h>

#include <thread>

#include <zxtest/zxtest.h>

namespace {

TEST(UserExceptionsTest, InvalidArgs) {
  zx_exception_context_t context = {};
  zx_status_t status = zx_thread_raise_exception(0, ZX_EXCP_USER, &context);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
  status = zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_THREAD_STARTING,
                                     &context);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
  status = zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_USER, nullptr);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}

TEST(UserExceptionsTest, NonFatal) {
  zx_exception_context_t context = {};
  EXPECT_OK(zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_USER, &context));
}

TEST(UserExceptionsTest, Delivered) {
  zx::channel exception_channel;
  ASSERT_OK(zx::job::default_job()->create_exception_channel(ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                             &exception_channel));

  zx_status_t raise_result = ZX_ERR_INTERNAL;
  auto raise = std::thread([&raise_result]() {
    zx_exception_context_t context = {};
    context.synth_code = ZX_EXCP_USER_CODE_USER0;
    context.synth_data = 42;
    raise_result =
        zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_USER, &context);
  });

  zx_signals_t pending;
  ASSERT_OK(exception_channel.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                       zx::time::infinite(), &pending));
  ASSERT_NE(0, pending & ZX_CHANNEL_READABLE, "exception channel peer closed (pending 0x%08x)",
            pending);

  zx::exception exception;
  zx_exception_info_t exception_info = {};
  uint32_t byte_count = 0;
  uint32_t handle_count = 0;
  ASSERT_OK(exception_channel.read(0, &exception_info, exception.reset_and_get_address(),
                                   sizeof(exception_info), 1, &byte_count, &handle_count));
  ASSERT_EQ(sizeof(exception_info), byte_count);
  ASSERT_EQ(1, handle_count);
  ASSERT_EQ(ZX_EXCP_USER, exception_info.type);

  zx::thread thread;
  ASSERT_OK(exception.get_thread(&thread));

  zx_exception_report_t report = {};
  ASSERT_OK(
      thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report, sizeof(report), nullptr, nullptr));

  ASSERT_EQ(ZX_EXCP_USER_CODE_USER0, report.context.synth_code);
  ASSERT_EQ(42, report.context.synth_data);

  zx_thread_state_general_regs_t regs = {};
  ASSERT_OK(thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)));

  uint32_t value = ZX_EXCEPTION_STATE_HANDLED;
  ASSERT_OK(exception.set_property(ZX_PROP_EXCEPTION_STATE, &value, sizeof(value)));

  exception.reset();
  exception_channel.reset();

  raise.join();
  ASSERT_OK(raise_result);
}

TEST(UserExceptionsTest, SuspendWhileInUserException) {
  zx::channel exception_channel;
  ASSERT_OK(zx::job::default_job()->create_exception_channel(ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                             &exception_channel));

  zx_status_t raise_result = ZX_ERR_INTERNAL;
  auto raise = std::thread([&raise_result]() {
    zx_exception_context_t context = {};
    context.synth_code = ZX_EXCP_USER_CODE_USER0;
    context.synth_data = 7;
    raise_result =
        zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_USER, &context);
  });

  zx_signals_t pending = 0;
  ASSERT_OK(exception_channel.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                       zx::time::infinite(), &pending));
  ASSERT_NE(0, pending & ZX_CHANNEL_READABLE);

  zx::exception exception;
  zx_exception_info_t exception_info = {};
  uint32_t byte_count = 0;
  uint32_t handle_count = 0;
  ASSERT_OK(exception_channel.read(0, &exception_info, exception.reset_and_get_address(),
                                   sizeof(exception_info), 1, &byte_count, &handle_count));
  ASSERT_EQ(ZX_EXCP_USER, exception_info.type);

  zx::thread thread;
  ASSERT_OK(exception.get_thread(&thread));

  // General registers must be readable while stopped in `ZX_EXCP_USER`.
  zx_thread_state_general_regs_t regs_before = {};
  ASSERT_OK(thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs_before, sizeof(regs_before)));

  // Suspending while in `ZX_EXCP_USER` must assert `ZX_THREAD_SUSPENDED` while preserving
  // `ZX_THREAD_STATE_BLOCKED_EXCEPTION` in `ZX_INFO_THREAD`.
  zx::suspend_token suspend_token;
  ASSERT_OK(thread.suspend(&suspend_token));
  zx_signals_t observed = 0;
  ASSERT_OK(thread.wait_one(ZX_THREAD_SUSPENDED, zx::time::infinite(), &observed));
  ASSERT_EQ(observed & (ZX_THREAD_RUNNING | ZX_THREAD_SUSPENDED), ZX_THREAD_SUSPENDED);

  zx_info_thread_t info = {};
  ASSERT_OK(thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.state, ZX_THREAD_STATE_BLOCKED_EXCEPTION);
  ASSERT_EQ(info.wait_exception_channel_type, ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER);

  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));
  ASSERT_OK(thread.wait_async(port, 1u, ZX_THREAD_RUNNING, 0));

  // Closing the exception while `suspend_token` is held must keep `ZX_THREAD_SUSPENDED` latched,
  // transition `ZX_INFO_THREAD` immediately to `ZX_THREAD_STATE_SUSPENDED`, and keep general
  // registers readable.
  uint32_t value = ZX_EXCEPTION_STATE_HANDLED;
  ASSERT_OK(exception.set_property(ZX_PROP_EXCEPTION_STATE, &value, sizeof(value)));
  exception.reset();

  ASSERT_OK(thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.state, ZX_THREAD_STATE_SUSPENDED);
  ASSERT_EQ(info.wait_exception_channel_type, ZX_EXCEPTION_CHANNEL_TYPE_NONE);

  zx_exception_report_t report = {};
  EXPECT_EQ(
      thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report, sizeof(report), nullptr, nullptr),
      ZX_ERR_BAD_STATE);

  zx_thread_state_general_regs_t regs_now = {};
  ASSERT_OK(thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs_now, sizeof(regs_now)));
  ASSERT_BYTES_EQ(&regs_before, &regs_now, sizeof(regs_before));

  zx_port_packet_t packet = {};
  EXPECT_EQ(port.wait(zx::time::infinite_past(), &packet), ZX_ERR_TIMED_OUT);

  suspend_token.reset();
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  ASSERT_TRUE(packet.signal.observed & ZX_THREAD_RUNNING);

  exception_channel.reset();
  raise.join();
  ASSERT_OK(raise_result);
}

}  // namespace
