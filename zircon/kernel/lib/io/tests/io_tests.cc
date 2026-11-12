// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/io.h>
#include <lib/unittest/unittest.h>
#include <lib/zircon-internal/macros.h>
#include <platform.h>
#include <stdio.h>
#include <zircon/time.h>

#include <kernel/auto_preempt_disabler.h>
#include <kernel/lockdep.h>
#include <kernel/percpu.h>
#include <kernel/spinlock.h>
#include <kernel/thread.h>
#include <kernel/timer.h>
#include <ktl/array.h>
#include <ktl/atomic.h>

namespace {

// Call serial_write while holding the thread lock to establish a lock ordering between the thread
// lock and the uart_serial lock.  By establishing the lock ordering, lockdep may be able to detect
// violations of this ordering.  This is a regression test for https://fxbug.dev/42155881.
bool SerialWriteHoldingThreadLockTest() {
  BEGIN_TEST;

  // TODO(johngro): Do we still need this test, or something similar, now that the thread lock is
  // gone?
#if 0  // THREAD LOCK BREAKUP TODO
  Guard<MonitoredSpinLock, IrqSave> thread_lock_guard{ThreadLock::Get(), SOURCE_TAG};
  serial_write("this is a test message from SerialWriteHoldingThreadLockTest\n");
#endif

  END_TEST;
}

// Check that a printf from interrupt context leaves the interrupted thread's partial line alone and
// that the flush nesting depth returns to zero.  This is a regression test for
// https://fxbug.dev/581353423.
bool InterruptPrintfLeavesThreadLinebufferTest() {
  BEGIN_TEST;

  printf("io_tests: thread partial line,");

  // Keep this thread on the CPU so that the timer interrupts it.
  AutoPreemptDisabler preempt_disable;

  Thread::Linebuffer& lb = Thread::Current::Get()->linebuffer();
  const size_t pos_before = lb.pos;
  ASSERT_GT(pos_before, 0u);
  ktl::array<char, Thread::Linebuffer::kBufferSize> buffer_before = lb.buffer;

  ktl::atomic<bool> timer_fired{false};
  Timer timer;
  timer.Set(
      Deadline::no_slack(current_mono_time()),
      [](Timer*, zx_instant_mono_t, void* arg) {
        printf("io_tests: interrupt line\n");
        static_cast<ktl::atomic<bool>*>(arg)->store(true);
      },
      &timer_fired);
  const zx_instant_mono_t deadline = zx_time_add_duration(current_mono_time(), ZX_SEC(10));
  while (!timer_fired.load() && current_mono_time() < deadline) {
  }
  timer.Cancel();

  EXPECT_TRUE(timer_fired.load());
  EXPECT_EQ(pos_before, lb.pos);
  EXPECT_BYTES_EQ(reinterpret_cast<const uint8_t*>(buffer_before.data()),
                  reinterpret_cast<const uint8_t*>(lb.buffer.data()), pos_before);
  EXPECT_EQ(0u, percpu::GetCurrent().stdout_state.flush_depth.load());

  printf(" end\n");
  EXPECT_EQ(0u, lb.pos);
  EXPECT_EQ(0u, percpu::GetCurrent().stdout_state.flush_depth.load());

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(io_tests)
UNITTEST("serial_write_holding_thread_lock", SerialWriteHoldingThreadLockTest)
UNITTEST("interrupt_printf_leaves_thread_linebuffer", InterruptPrintfLeavesThreadLinebufferTest)
UNITTEST_END_TESTCASE(io_tests, "io_tests", "io test")
