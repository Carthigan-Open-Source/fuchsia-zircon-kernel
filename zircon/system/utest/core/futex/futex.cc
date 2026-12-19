// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <inttypes.h>
#include <lib/fit/defer.h>
#include <lib/zx/clock.h>
#include <lib/zx/event.h>
#include <lib/zx/job.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>
#include <lib/zx/process.h>
#include <lib/zx/profile.h>
#include <lib/zx/resource.h>
#include <lib/zx/suspend_token.h>
#include <lib/zx/thread.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <sched.h>
#include <threads.h>
#include <unistd.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/port.h>
#include <zircon/syscalls/profile.h>
#include <zircon/syscalls/resource.h>
#include <zircon/threads.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <array>
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <iterator>
#include <limits>
#include <string_view>
#include <thread>

#include <fbl/algorithm.h>
#include <zxtest/zxtest.h>

#include "../needs-next.h"

NEEDS_NEXT_SYSCALL(zx_futex_swap);

namespace futex {
namespace {
constexpr zx::duration kDefaultPollInterval = zx::usec(100);
constexpr zx::duration kDefaultReportInterval = zx::sec(10);

constexpr uint32_t kThreadWakeAllCount = std::numeric_limits<uint32_t>::max();
constexpr uint32_t kThreadRequeueAllCount = std::numeric_limits<uint32_t>::max();
constexpr char kThreadName[] = "wakeup-test-thread";

// Poll until the user provided ShouldStopCallable |should_stop| tells us to stop by
// returning true.
template <typename ShouldStopCallable, typename ReportStatusCallable>
void WaitFor(const ShouldStopCallable& should_stop, const ReportStatusCallable& report_status,
             zx::duration poll_interval = kDefaultPollInterval,
             zx::duration report_interval = kDefaultReportInterval) {
  static_assert(std::is_same_v<decltype(should_stop()), bool>, "should_stop() must return a bool!");
  zx::time report_deadline = zx::deadline_after(report_interval);

  while (true) {
    const zx::time now = zx::clock::get_monotonic();

    if (should_stop()) {
      return;
    }

    if (now >= report_deadline) {
      report_status();
      report_deadline += report_interval;
    }

    zx::nanosleep(zx::deadline_after(poll_interval));
  }
}

void GetThreadState(const zx::thread& thread, zx_thread_state_t* out_state) {
  zx_info_thread_t info;

  ASSERT_NOT_NULL(out_state);
  ASSERT_TRUE(thread.is_valid());
  ASSERT_OK(thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
  *out_state = info.state;
}

void WaitForKernelState(const zx::thread& thread, zx_thread_state_t target_state,
                        zx::duration timeout = zx::duration::infinite()) {
  zx_thread_state_t state = 0;

  WaitFor(
      [&]() {
        GetThreadState(thread, &state);
        // Stop if we have hit the state we want, or we have an error attempting
        // to fetch our kernel thread state.
        return (state == target_state);
      },
      [&]() {
        printf("still waiting for thread to achieve state (%u).  Last observed state (%u)\n", state,
               target_state);
      });

  // Verify that any of the helpers methods called has no assertion failures.
  ASSERT_NO_FATAL_FAILURE();
  ASSERT_EQ(state, target_state);
}

class TestThread {
 public:
  TestThread() = default;
  TestThread(const TestThread&) = delete;
  TestThread(TestThread&&) = delete;
  TestThread& operator=(const TestThread&) = delete;
  TestThread& operator=(TestThread&&) = delete;
  ~TestThread() { Shutdown(); }

  void Start(zx_futex_t* futex, zx::duration timeout = zx::duration::infinite(),
             zx_handle_t owner = ZX_HANDLE_INVALID) {
    ASSERT_FALSE(thread_handle_.is_valid(), "Attempting to start already started thread.");

    futex_.store(futex);
    owner_.store(owner);
    timeout_ = timeout;
    wait_result_.store(ZX_ERR_INTERNAL);

    // If our thread fails to stay blocked in the futex, make an attempt to
    // record what the result of its futex_wait operation was in order to assist
    // with debugging.  In theory, we should only ever see TIMED_OUT, and only
    // ever when running a test which has legitimate flake behavior.
    auto cleanup = fit::defer([this]() {
      if (state() == State::kWaitReturned) {
        EXPECT_TRUE(false, "Wait status was %d\n", static_cast<uint32_t>(wait_result_.load()));
      }
    });

    ASSERT_EQ(
        thrd_create_with_name(
            &thread_,
            [](void* thread_args) { return reinterpret_cast<TestThread*>(thread_args)->Run(); },
            this, kThreadName),
        thrd_success, "Thread creation failed.");

    // Make a copy of our thread's handle so that we have something to query
    // re: the thread's status, even if the thread exits out from under us
    // (which will invalidate the handled returned by thrd_get_zx_handle
    ASSERT_OK(zx::unowned_thread(thrd_get_zx_handle(thread_))
                  ->duplicate(ZX_RIGHT_SAME_RIGHTS, &thread_handle_));

    State last_state;
    WaitFor(
        [&]() { return (last_state = state()) != State::kWaitingToStart; },
        [&]() { printf("waiting for thread to start (%u)\n", static_cast<uint32_t>(last_state)); });

    // Note that this could fail if futex_wait() gets a spurious wakeup.
    EXPECT_EQ(state(), State::kAboutToWait, "Wrong thread state.");

    // We should only do this after state_ is State::kAboutToWait,
    // otherwise it could return when the thread has temporarily
    // blocked on a libc-internal futex.
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(thread_handle_, ZX_THREAD_STATE_BLOCKED_FUTEX));

    // This could also fail if futex_wait() gets a spurious wakeup.
    EXPECT_EQ(state(), State::kAboutToWait, "Wrong thread state.");

    if (CURRENT_TEST_HAS_FAILURES() == false) {
      cleanup.cancel();
    }
  }

  void Shutdown() {
    if (thread_handle_.is_valid()) {
      zx_status_t res =
          thread_handle_.wait_one(ZX_THREAD_TERMINATED, zx::deadline_after(zx::sec(10)), nullptr);
      ASSERT_OK(res, "Thread did not terminate in a timely fashion!");
      EXPECT_EQ(thrd_join(thread_, nullptr), thrd_success, "thrd_join failed");
      thread_handle_.reset();
    }
  }

  void WaitUntilWoken() const {
    State last_state;
    WaitFor(
        [&]() { return (last_state = state()) == State::kWaitReturned; },
        [&]() { printf("waiting for thread to wake (%u)\n", static_cast<uint32_t>(last_state)); });

    ASSERT_EQ(state(), State::kWaitReturned, "Thread in wrong state");
  }

  void CheckIsBlockedOnFutex() const {
    zx_thread_state_t state;
    ASSERT_NO_FATAL_FAILURE(GetThreadState(thread_handle_, &state));
    ASSERT_EQ(state, ZX_THREAD_STATE_BLOCKED_FUTEX);
  }

  const zx::thread& thread() const { return thread_handle_; }
  bool HasWaitReturned() const { return state() == State::kWaitReturned; }
  zx_status_t wait_result() const { return wait_result_.load(); }

  zx::result<zx_koid_t> GetKoid() const {
    zx_info_handle_basic_t info;
    if (zx_status_t status =
            thread_handle_.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
        status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(info.koid);
  }

 private:
  enum class State {
    kWaitingToStart = 100,
    kAboutToWait = 200,
    kWaitReturned = 300,
  };

  int Run() {
    state_.store(State::kAboutToWait);

    zx::time deadline = zx::deadline_after(timeout_);
    wait_result_.store(zx_futex_wait(futex(), *futex(), owner_.load(), deadline.get()));
    state_.store(State::kWaitReturned);
    return 0;
  }

  State state() const { return state_.load(); }
  zx_futex_t* futex() const { return futex_.load(); }

  std::atomic<zx_status_t> wait_result_{ZX_ERR_INTERNAL};
  std::atomic<zx_futex_t*> futex_{nullptr};
  std::atomic<zx_handle_t> owner_{ZX_HANDLE_INVALID};
  std::atomic<State> state_{State::kWaitingToStart};
  zx::duration timeout_ = zx::duration::infinite();
  zx::thread thread_handle_;
  thrd_t thread_;
};

void AssertWokeThreadCount(const TestThread threads[], uint32_t total_thread_count,
                           uint32_t target_woke_count) {
  ASSERT_LE(target_woke_count, total_thread_count);

  auto CountWoken = [&threads, total_thread_count]() -> uint32_t {
    uint32_t ret = 0;
    for (uint32_t i = 0; i < total_thread_count; ++i) {
      if (threads[i].HasWaitReturned()) {
        ++ret;
      }
    }
    return ret;
  };

  // Wait forever until we achieve the target count.  If threads are not
  // waking up as they should, the test framework should eventually kill
  // us.
  uint32_t woken;
  do {
    woken = CountWoken();
  } while (woken < target_woke_count);

  ASSERT_EQ(CountWoken(), target_woke_count);

  // Wait an arbitrary amount of time to be sure that no one else wakes
  // up.
  //
  // TODO(johngro) : It would be really nice if we didn't have to have an
  // arbitrary wait here.  Unfortunately, I'm not sure that there is any
  // amount of time that we can wait and prove that a thread might not
  // spuriously wake up in the future.
  zx::nanosleep(zx::deadline_after(zx::msec(300)));
  ASSERT_EQ(CountWoken(), target_woke_count);
}

TEST(FutexTest, WaitValueMismatch) {
  int32_t futex_value = 123;
  ASSERT_EQ(zx_futex_wait(&futex_value, futex_value + 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE),
            ZX_ERR_BAD_STATE, "Futex wait should have reurned bad state");
}

TEST(FutexTest, WaitTimeout) {
  int32_t futex_value = 123;

  ASSERT_EQ(zx_futex_wait(&futex_value, futex_value, ZX_HANDLE_INVALID, 0), ZX_ERR_TIMED_OUT,
            "Futex wait should have reurned timeout");
}

// This test checks that the timeout in futex_wait() is respected
TEST(FutexTest, WaitTimeoutElapsed) {
  int32_t futex_value = 0;
  constexpr zx::duration kRelativeDeadline = zx::msec(100);

  for (int i = 0; i < 5; ++i) {
    zx::time deadline = zx::deadline_after(kRelativeDeadline);

    ASSERT_EQ(zx_futex_wait(&futex_value, 0, ZX_HANDLE_INVALID, deadline.get()), ZX_ERR_TIMED_OUT,
              "wait should time out");
    EXPECT_GE(zx::clock::get_monotonic().get(), deadline.get(), "wait returned early");
  }
}

TEST(FutexTest, WaitBadAddress) {
  // Check that the wait address is checked for validity.
  ASSERT_EQ(zx_futex_wait(nullptr, 123, ZX_HANDLE_INVALID, ZX_TIME_INFINITE), ZX_ERR_INVALID_ARGS,
            "Futex wait should have reurned invalid_arg");
}

// Test that we can wake up a single thread.
TEST(FutexTest, Wakeup) {
  zx_futex_t futex{1};
  TestThread thread;

  ASSERT_NO_FATAL_FAILURE(thread.Start(&futex));

  // Clean up on exit.
  auto cleanup = fit::defer([&thread, &futex]() {
    EXPECT_OK(zx_futex_wake(&futex, kThreadWakeAllCount));
    thread.Shutdown();
  });

  ASSERT_OK(zx_futex_wake(&futex, kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(thread.WaitUntilWoken());
  ASSERT_OK(thread.wait_result());
}

// Test that we can wake up multiple threads, and that futex_wake() heeds
// the wakeup limit.
TEST(FutexTest, WakeupLimit) {
  constexpr int kWakeCount = 2;
  zx_futex_t futex{1};
  TestThread threads[4];

  // If something goes wrong and we bail out early, do our best to shut down as cleanly as we
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futex, kThreadWakeAllCount);
    for (auto& t : threads) {
      t.Shutdown();
    }
  });

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Start(&futex));
  }

  ASSERT_OK(zx_futex_wake(&futex, kWakeCount));

  // Test that exactly |kWakeCount| threads wake up from the queue.  We do not know
  // which threads are going to wake up, just that two threads are going to
  // wake up.
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), 2));

  // Clean up: Wake the remaining threads so that they can exit.
  ASSERT_OK(zx_futex_wake(&futex, kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), std::size(threads)));

  for (auto& t : threads) {
    ASSERT_OK(t.wait_result());
    ASSERT_NO_FATAL_FAILURE(t.Shutdown());
  }

  cleanup.cancel();
}

// Check that futex_wait() and futex_wake() heed their address arguments
// properly.  A futex_wait() call on one address should not be woken by a
// futex_wake() call on another address.
TEST(FutexTest, WakeupAddress) {
  std::array<zx_futex_t, 3> futexes = {1, 1, 1};
  TestThread threads[2];

  // If something goes wrong and we bail out early, do our best to shut down as cleanly as we can.
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futexes[0], kThreadWakeAllCount);
    zx_futex_wake(&futexes[1], kThreadWakeAllCount);
    for (auto& t : threads) {
      t.Shutdown();
    }
  });

  ASSERT_NO_FATAL_FAILURE(threads[0].Start(&futexes[0]));
  ASSERT_NO_FATAL_FAILURE(threads[1].Start(&futexes[1]));

  ASSERT_OK(zx_futex_wake(&futexes[2], kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(threads[0].CheckIsBlockedOnFutex());
  ASSERT_NO_FATAL_FAILURE(threads[1].CheckIsBlockedOnFutex());

  ASSERT_OK(zx_futex_wake(&futexes[0], kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(threads[0].WaitUntilWoken());
  ASSERT_NO_FATAL_FAILURE(threads[1].CheckIsBlockedOnFutex());

  // Clean up: Wake the remaining thread so that it can exit.
  ASSERT_OK(zx_futex_wake(&futexes[1], kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(threads[1].WaitUntilWoken());

  for (auto& t : threads) {
    ASSERT_OK(t.wait_result());
    ASSERT_NO_FATAL_FAILURE(t.Shutdown());
  }

  cleanup.cancel();
}

TEST(FutexTest, RequeueValueMismatch) {
  zx_futex_t futex_value1 = 100;
  zx_futex_t futex_value2 = 200;

  ASSERT_EQ(
      zx_futex_requeue(&futex_value1, 1, futex_value1 + 1, &futex_value2, 1, ZX_HANDLE_INVALID),
      ZX_ERR_BAD_STATE, "requeue should have returned bad state");
}

TEST(FutexTest, RequeueSameAddr) {
  zx_futex_t futex_value = 100;

  ASSERT_EQ(zx_futex_requeue(&futex_value, 1, futex_value, &futex_value, 1, ZX_HANDLE_INVALID),
            ZX_ERR_INVALID_ARGS, "requeue should have returned invalid args");
}

// Test that futex_requeue() can wake up some threads and requeue others.
TEST(FutexTest, Requeue) {
  zx_futex_t futex_value1(100);
  zx_futex_t futex_value2(200);
  TestThread threads[6];

  // If something goes wrong and we bail out early, do our best to shut down as cleanly as we
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futex_value1, kThreadWakeAllCount);
    zx_futex_wake(&futex_value2, kThreadWakeAllCount);
    for (auto& t : threads) {
      t.Shutdown();
    }
  });

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Start(&futex_value1));
  }

  ASSERT_OK(zx_futex_requeue(&futex_value1, 3, 100, &futex_value2, 2, ZX_HANDLE_INVALID));

  // 3 of the threads should have been woken.
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), 3));

  // Since 2 of the threads should have been requeued, waking all the
  // threads on futex_value2 should wake 2 more threads.
  ASSERT_OK(zx_futex_wake(&futex_value2, kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), 5));

  // Clean up: Wake the remaining thread so that it can exit.
  ASSERT_OK(zx_futex_wake(&futex_value1, 1));
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), std::size(threads)));

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Shutdown());
  }

  cleanup.cancel();
}

// Test the case where futex_wait() times out after having been moved to a
// different queue by futex_requeue().  Check that futex_wait() removes
// itself from the correct queue in that case.
TEST(FutexTest, RequeueUnqueuedOnTimeout) {
  zx_futex_t futex_value1(100);
  zx_futex_t futex_value2(200);
  TestThread threads[2];

  // If something goes wrong and we bail out early, do our best to shut down as cleanly as we
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futex_value1, kThreadWakeAllCount);
    zx_futex_wake(&futex_value2, kThreadWakeAllCount);
    for (auto& t : threads) {
      t.Shutdown();
    }
  });

  ASSERT_NO_FATAL_FAILURE(threads[0].Start(&futex_value1, zx::msec(1500)));
  ASSERT_OK(zx_futex_requeue(&futex_value1, 0, 100, &futex_value2, kThreadWakeAllCount,
                             ZX_HANDLE_INVALID));
  ASSERT_NO_FATAL_FAILURE(threads[1].Start(&futex_value2));

  // thread 0 and 1 should now both be waiting on futex_value2.  Thread 0
  // should timeout in a short while, but thread 1 should still be waiting.

  ASSERT_NO_FATAL_FAILURE(threads[0].WaitUntilWoken());
  ASSERT_EQ(threads[0].wait_result(), ZX_ERR_TIMED_OUT);
  ASSERT_NO_FATAL_FAILURE(threads[1].CheckIsBlockedOnFutex());

  // thread 0 should have removed itself from futex_value2's wait queue,
  // so only thread 1 should be waiting on futex_value2.  We can test that
  // by doing futex_wake() with count=1.
  ASSERT_OK(zx_futex_wake(&futex_value2, 1));
  ASSERT_NO_FATAL_FAILURE(threads[1].WaitUntilWoken());

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Shutdown());
  }

  cleanup.cancel();
}

// Test that the futex_wait() syscall is restarted properly if the thread
// calling it gets suspended and resumed.  (This tests for a bug where the
// futex_wait() syscall would return ZX_ERR_TIMED_OUT and not get restarted by
// the syscall wrapper in the VDSO.)
TEST(FutexTest, ThreadSuspended) {
  zx_futex_t futex_value1(1);

  TestThread thread;

  // If something goes wrong and we bail out early, do our best to shut down as cleanly as we
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futex_value1, kThreadWakeAllCount);
    thread.Shutdown();
  });

  ASSERT_NO_FATAL_FAILURE(thread.Start(&futex_value1));

  zx::suspend_token suspend_token;
  ASSERT_OK(thread.thread().suspend(&suspend_token));

  // Wait until the thread is suspended.
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(thread.thread(), ZX_THREAD_STATE_SUSPENDED));
  ASSERT_OK(zx_handle_close(suspend_token.release()));

  // Wait some time for the thread to resume and execute.
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(thread.thread(), ZX_THREAD_STATE_BLOCKED_FUTEX));
  ASSERT_NO_FATAL_FAILURE(thread.CheckIsBlockedOnFutex());

  ASSERT_OK(zx_futex_wake(&futex_value1, 1));
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(&thread, 1, 1));
  ASSERT_NO_FATAL_FAILURE(thread.Shutdown());

  cleanup.cancel();
}

// Test that misaligned pointers cause futex syscalls to return a failure.
TEST(FutexTest, MisalignedFutextAddr) {
  // Make sure the whole thing is aligned, so the 'futex' member will
  // definitely be misaligned.
  alignas(zx_futex_t) struct {
    uint8_t misalign;
    zx_futex_t futex[2];
  } __attribute__((packed)) buffer;

  zx_futex_t* const futex = &buffer.futex[0];
  zx_futex_t* const futex_2 = &buffer.futex[1];

  ASSERT_GT(alignof(zx_futex_t), 1);
  ASSERT_NE(reinterpret_cast<uintptr_t>(futex) % alignof(zx_futex_t), 0);
  ASSERT_NE(reinterpret_cast<uintptr_t>(futex_2) % alignof(zx_futex_t), 0);

  // zx_futex_requeue might check the waited-for value before it
  // checks the second futex's alignment, so make sure the call is
  // valid other than the alignment.  (Also don't ask anybody to
  // look at uninitialized stack space!)
  memset(&buffer, 0, sizeof(buffer));

  ASSERT_EQ(zx_futex_wait(futex, 0, ZX_HANDLE_INVALID, ZX_TIME_INFINITE), ZX_ERR_INVALID_ARGS);
  ASSERT_EQ(zx_futex_wake(futex, 1), ZX_ERR_INVALID_ARGS);
  ASSERT_EQ(zx_futex_requeue(futex, 1, 0, futex_2, 1, ZX_HANDLE_INVALID), ZX_ERR_INVALID_ARGS);
}

void log(const char* str) {
  zx::time now = zx::clock::get_monotonic();
  fprintf(stderr, "[%08" PRIu64 ".%08" PRIu64 "]: %s", now.get() / 1000000000,
          now.get() % 1000000000, str);
}

class Event {
 public:
  void Wait() {
    // Always pass the unsignaled value (0) as the expected futex value rather than re-reading
    // |signaled_|.  If Signal() runs between the load below and the syscall, the kernel observes
    // the mismatch and returns ZX_ERR_BAD_STATE instead of blocking after the wake has happened.
    while (signaled().load(std::memory_order_acquire) == 0) {
      zx_futex_wait(&signaled_, 0, ZX_HANDLE_INVALID, ZX_TIME_INFINITE);
    }
  }

  void Signal() {
    if (signaled().exchange(1, std::memory_order_release) == 0) {
      zx_futex_wake(&signaled_, kThreadWakeAllCount);
    }
  }

 private:
  std::atomic_ref<zx_futex_t> signaled() { return std::atomic_ref<zx_futex_t>(signaled_); }

  zx_futex_t signaled_ = 0;
};

// Waits until |thread| is blocked in the futex wait under test.
//
// Observing ZX_THREAD_STATE_BLOCKED_FUTEX alone is not sufficient: before it reaches the futex
// under test, a thread may block on libc- or sanitizer-internal futexes (e.g. during thread startup
// or on the stderr lock in log()).  The thread must therefore set |about_to_wait| immediately
// before its futex wait, and the kernel thread state is only checked after that is observed.
void WaitUntilThreadBlockedOnFutex(thrd_t thread, const std::atomic<bool>& about_to_wait) {
  zx_handle_t thrd_handle = thrd_get_zx_handle(thread);
  ASSERT_NE(thrd_handle, ZX_HANDLE_INVALID);

  WaitFor([&]() { return about_to_wait.load(std::memory_order_acquire); },
          []() { printf("Waiting for thread to be about to wait on futex\n"); });

  zx_info_thread_t info;
  zx_status_t get_info_res = ZX_ERR_INTERNAL;

  WaitFor(
      [&]() {
        get_info_res =
            zx_object_get_info(thrd_handle, ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr);
        return (get_info_res != ZX_OK) || (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX);
      },
      [&]() {
        printf("Waiting for thread to block on futex (0x%x != 0x%x)", info.state,
               ZX_THREAD_STATE_BLOCKED_FUTEX);
      });

  EXPECT_OK(get_info_res);
  EXPECT_EQ(info.state, ZX_THREAD_STATE_BLOCKED_FUTEX);
}

TEST(FutexTest, EventSignaling) {
  struct SignalThreadArgs {
    Event* event;
    std::atomic<bool> about_to_wait{false};
  };

  thrd_t thread1, thread2, thread3;
  Event event;
  SignalThreadArgs args1{.event = &event}, args2{.event = &event}, args3{.event = &event};

  log("starting signal threads\n");
  thrd_create_with_name(
      &thread1,
      [](void* ctx) {
        auto* args = reinterpret_cast<SignalThreadArgs*>(ctx);
        log("thread 1 waiting on event\n");
        args->about_to_wait.store(true, std::memory_order_release);
        args->event->Wait();
        log("thread 1 done\n");
        return 0;
      },
      &args1, "thread 1");
  thrd_create_with_name(
      &thread2,
      [](void* ctx) {
        auto* args = reinterpret_cast<SignalThreadArgs*>(ctx);
        log("thread 2 waiting on event\n");
        args->about_to_wait.store(true, std::memory_order_release);
        args->event->Wait();
        log("thread 2 done\n");
        return 0;
      },
      &args2, "thread 2");
  thrd_create_with_name(
      &thread3,
      [](void* ctx) {
        auto* args = reinterpret_cast<SignalThreadArgs*>(ctx);
        log("thread 3 waiting on event\n");
        args->about_to_wait.store(true, std::memory_order_release);
        args->event->Wait();
        log("thread 3 done\n");
        return 0;
      },
      &args3, "thread 3");

  ASSERT_NO_FATAL_FAILURE(WaitUntilThreadBlockedOnFutex(thread1, args1.about_to_wait));
  ASSERT_NO_FATAL_FAILURE(WaitUntilThreadBlockedOnFutex(thread2, args2.about_to_wait));
  ASSERT_NO_FATAL_FAILURE(WaitUntilThreadBlockedOnFutex(thread3, args3.about_to_wait));

  log("signaling event\n");
  event.Signal();

  log("joining signal threads\n");
  thrd_join(thread1, nullptr);
  log("signal_thread 1 joined\n");
  thrd_join(thread2, nullptr);
  log("signal_thread 2 joined\n");
  thrd_join(thread3, nullptr);
  log("signal_thread 3 joined\n");
}

// Regression test for https://fxbug.dev/42082828.
//
// Verify that concurrently calling zx_futex_wait with an exiting thread as the new owner does not
// create a use-after-free.
TEST(FutexTest, WaitExitRace) {
  // The larger the value, the more likely we are to trigger an interesting race.  The smaller the
  // value, the faster this test will complete.
  constexpr size_t kIterations = 100;
  for (size_t i = 0; i < kIterations; ++i) {
    // We're going to create a thread (t2) that simply waits to be signaled and then exits.  In a
    // different thread, we'll call zx_futex_wait with t2 as the new owner.  Our goal is to race
    // zx_futex_wait with zx_thread_exit.
    std::atomic<bool> ready{false};
    auto wait_then_exit = [&]() {
      while (!ready.load()) {
      };
    };

    // In order to create more opportunity for a race, place the futex in an uncommitted page that
    // will need to be faulted in during zx_futex_wait.
    const size_t size = zx_system_get_page_size();
    zx::vmo vmo;
    ASSERT_OK(zx::vmo::create(size, 0, &vmo));
    zx_vaddr_t addr;
    ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0 /* vmar_offset */,
                                         vmo, 0 /* vmo_offset */, size, &addr));
    auto unmap = fit::defer([&]() { zx::vmar::root_self()->unmap(addr, size); });
    ASSERT_OK(vmo.op_range(ZX_VMO_OP_DECOMMIT, 0, size, nullptr, 0));
    auto* v = reinterpret_cast<zx_futex_t*>(addr);

    std::thread t2(wait_then_exit);

    const zx_instant_mono_t deadline = zx_deadline_after(ZX_USEC(100));
    const zx_handle_t new_futex_owner = thrd_get_zx_handle(t2.native_handle());

    ready.store(true);
    zx_futex_wait(v, 0, new_futex_owner, deadline);
    t2.join();
  }
}

// A helper for WakeWithWakeCountZero and RequeueWithWakeCountZero tests.
//
// Block a thread on a futex to ensure there's an active futex for the requeue
// to interact with.  Cleans up in its destructor.
struct WakeCountZeroHelper {
  zx_futex_t futex{};
  zx_futex_t other_futex{};
  TestThread waiter;

  WakeCountZeroHelper() { ASSERT_NO_FATAL_FAILURE(waiter.Start(&futex)); }
  ~WakeCountZeroHelper() {
    zx_futex_wake(&futex, kThreadWakeAllCount);
    zx_futex_wake(&other_futex, kThreadWakeAllCount);
    waiter.Shutdown();
  }
};

// See that it's valid to requeue an active futex with a wake count of zero.
TEST(FutexTest, WakeWithWakeCountZero) {
  WakeCountZeroHelper helper;
  // Now that we've got an active futex, wake zero and see that we don't crash.
  ASSERT_OK(zx_futex_wake(&helper.futex, 0));
}

TEST(FutexTest, RequeueWithWakeCountZero) {
  WakeCountZeroHelper helper;
  // Now that we've got an active futex, wake zero and see that we don't crash.
  ASSERT_OK(zx_futex_requeue(&helper.futex, 0, 0, &helper.other_futex, kThreadRequeueAllCount,
                             ZX_HANDLE_INVALID));
}

TEST(FutexTest, RequeueCycleStressTest) {
  // This test was written by Gemini, and serves as a regression test for bug
  // 502179440.  See b/502179440 for details.
  constexpr int kNumThreads = 20;
  constexpr int kNumFutexes = 20;
  constexpr int kIterations = 100;

  alignas(zx_futex_t) zx_futex_t futexes[kNumFutexes] = {0};
  std::thread threads[kNumThreads];
  zx_handle_t thread_handles[kNumThreads];
  std::atomic<bool> stop{false};
  std::atomic<bool> ready{false};

  auto thread_func = [&](int id) {
    while (!ready.load()) {
      zx_nanosleep(zx_deadline_after(ZX_MSEC(1)));
    }
    while (!stop.load()) {
      int f_idx = id % kNumFutexes;
      int other_idx = (id + 1) % kNumThreads;
      zx_futex_wait(&futexes[f_idx], 0, thread_handles[other_idx], zx_deadline_after(ZX_MSEC(10)));
    }
  };

  for (int i = 0; i < kNumThreads; i++) {
    threads[i] = std::thread(thread_func, i);
    thread_handles[i] = thrd_get_zx_handle(threads[i].native_handle());
  }

  ready.store(true);

  for (int i = 0; i < kIterations; i++) {
    int f1 = i % kNumFutexes;
    int f2 = (i + 1) % kNumFutexes;
    int t = (i + 2) % kNumThreads;
    zx_futex_requeue(&futexes[f1], 0, 0, &futexes[f2], 100, thread_handles[t]);

    if (i % 10 == 0) {
      zx_nanosleep(zx_deadline_after(ZX_MSEC(1)));
    }
  }

  stop.store(true);
  for (int i = 0; i < kNumFutexes; i++) {
    zx_futex_wake(&futexes[i], kThreadWakeAllCount);
  }

  for (auto& t : threads) {
    t.join();
  }
}

// Regression test for b/505738128.
TEST(FutexTest, FutexRequeueTbiReturnsInvalidArgs) {
#if defined(__aarch64__)
  zx_futex_t futex = 0;
  zx_futex_t* wake_ptr = &futex;

  // Apply a Top-Byte tag (bit 56)
  uintptr_t wake_ptr_int = reinterpret_cast<uintptr_t>(&futex);
  uintptr_t requeue_ptr_int = wake_ptr_int | (1ULL << 56);
  zx_futex_t* requeue_ptr = reinterpret_cast<zx_futex_t*>(requeue_ptr_int);

  // This should not cause a panic.
  zx_status_t status = zx_futex_requeue(wake_ptr, 1, 0, requeue_ptr, 1, ZX_HANDLE_INVALID);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
#else
  ZXTEST_SKIP("TBI is only enabled on arm64");
#endif
}

TEST(FutexTest, GetOwner) {
  zx_futex_t futex = 1;
  zx_koid_t koid = 0x12345;

  // Invalid pointers.
  EXPECT_EQ(zx_futex_get_owner(nullptr, &koid), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_get_owner(&futex, nullptr), ZX_ERR_INVALID_ARGS);

  // Misaligned pointer.
  alignas(zx_futex_t) uint8_t buffer[sizeof(zx_futex_t) + 1] = {};
  zx_futex_t* misaligned_futex = reinterpret_cast<zx_futex_t*>(buffer + 1);
  EXPECT_EQ(zx_futex_get_owner(misaligned_futex, &koid), ZX_ERR_INVALID_ARGS);

  // Futex with no waiters / no owner.
  EXPECT_OK(zx_futex_get_owner(&futex, &koid));
  EXPECT_EQ(koid, ZX_KOID_INVALID);

  // Futex with a waiter and an owner assigned.
  TestThread waiter;
  Event shutdown_event;

  std::thread owner_thread([&]() { shutdown_event.Wait(); });

  auto join_owner = fit::defer([&]() {
    shutdown_event.Signal();
    owner_thread.join();
  });

  zx_handle_t owner_handle = native_thread_get_zx_handle(owner_thread.native_handle());
  zx_info_handle_basic_t info;
  ASSERT_OK(zx_object_get_info(owner_handle, ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                               nullptr));
  zx_koid_t expected_koid = info.koid;

  ASSERT_NO_FATAL_FAILURE(waiter.Start(&futex, zx::duration::infinite(), owner_handle));

  EXPECT_OK(zx_futex_get_owner(&futex, &koid));
  EXPECT_EQ(koid, expected_koid);

  // Wake waiter, futex returns to no owner.
  EXPECT_OK(zx_futex_wake(&futex, 1));
  ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
  waiter.Shutdown();

  // Signal and join owner thread immediately.
  join_owner.call();

  EXPECT_OK(zx_futex_get_owner(&futex, &koid));
  EXPECT_EQ(koid, ZX_KOID_INVALID);
}

TEST(FutexTest, RequeueSingleOwner) {
  zx_futex_t futex1 = 100;
  zx_futex_t futex2 = 200;

  // Invalid arguments: bad pointers or same addr.
  EXPECT_EQ(zx_futex_requeue_single_owner(nullptr, 100, &futex2, 1, ZX_HANDLE_INVALID),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_requeue_single_owner(&futex1, 100, nullptr, 1, ZX_HANDLE_INVALID),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_requeue_single_owner(&futex1, 100, &futex1, 1, ZX_HANDLE_INVALID),
            ZX_ERR_INVALID_ARGS);

  // Value mismatch.
  EXPECT_EQ(zx_futex_requeue_single_owner(&futex1, 999, &futex2, 1, ZX_HANDLE_INVALID),
            ZX_ERR_BAD_STATE);

  TestThread threads[3];
  auto cleanup = fit::defer([&]() {
    zx_futex_wake(&futex1, kThreadWakeAllCount);
    zx_futex_wake(&futex2, kThreadWakeAllCount);
    for (auto& t : threads) {
      t.Shutdown();
    }
  });

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Start(&futex1));
  }

  // Requeue single owner: wake 1 thread, assign owner, requeue 2 threads to futex2.
  ASSERT_OK(zx_futex_requeue_single_owner(&futex1, 100, &futex2, 2, ZX_HANDLE_INVALID));

  // Exactly 1 thread was woken.
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), 1));

  // Wake the requeued threads on futex2.
  ASSERT_OK(zx_futex_wake(&futex2, kThreadWakeAllCount));
  ASSERT_NO_FATAL_FAILURE(AssertWokeThreadCount(threads, std::size(threads), 3));

  for (auto& t : threads) {
    ASSERT_NO_FATAL_FAILURE(t.Shutdown());
  }

  cleanup.cancel();
}

void CreateDeadThread(zx::thread* out_thread) {
  std::thread dead_thread([]() {});
  ASSERT_OK(zx::unowned_thread(native_thread_get_zx_handle(dead_thread.native_handle()))
                ->duplicate(ZX_RIGHT_SAME_RIGHTS, out_thread));
  dead_thread.join();
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(*out_thread, ZX_THREAD_STATE_DEAD));
}

TEST(FutexTest, WaitInvalidOwner) {
  zx_futex_t futex = 42;

  // 1. Wrong handle type (e.g., event handle).
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  EXPECT_EQ(zx_futex_wait(&futex, 42, event.get(), ZX_TIME_INFINITE), ZX_ERR_WRONG_TYPE);

  // 2. Unstarted thread handle.
  static constexpr std::string_view kUnstartedWaitName = "unstarted-wait";
  zx::thread unstarted_thread;
  ASSERT_OK(zx::thread::create(*zx::process::self(), kUnstartedWaitName.data(),
                               static_cast<uint32_t>(kUnstartedWaitName.size()), 0,
                               &unstarted_thread));
  EXPECT_EQ(zx_futex_wait(&futex, 42, unstarted_thread.get(), ZX_TIME_INFINITE),
            ZX_ERR_INVALID_ARGS);

  // 3. Current thread as owner.
  EXPECT_EQ(zx_futex_wait(&futex, 42, zx_thread_self(), ZX_TIME_INFINITE), ZX_ERR_INVALID_ARGS);

  // 4. Proposed owner is already waiting on this futex.
  TestThread waiter;
  ASSERT_NO_FATAL_FAILURE(waiter.Start(&futex));
  EXPECT_EQ(zx_futex_wait(&futex, 42, waiter.thread().get(), ZX_TIME_INFINITE),
            ZX_ERR_INVALID_ARGS);
  EXPECT_OK(zx_futex_wake(&futex, 1));
  ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
  waiter.Shutdown();

  // 5. Dead / terminated thread as owner.
  zx::thread dead_thread;
  ASSERT_NO_FATAL_FAILURE(CreateDeadThread(&dead_thread));

  // Waiting with a dead thread owner succeeds (owner is ignored/reset) and times out cleanly.
  EXPECT_EQ(zx_futex_wait(&futex, 42, dead_thread.get(), zx_deadline_after(ZX_USEC(100))),
            ZX_ERR_TIMED_OUT);
}

TEST(FutexTest, RequeueInvalidOwner) {
  zx_futex_t futex1 = 100;
  zx_futex_t futex2 = 200;

  // 1. Wrong handle type (e.g., event handle).
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  EXPECT_EQ(zx_futex_requeue(&futex1, 1, 100, &futex2, 1, event.get()), ZX_ERR_WRONG_TYPE);

  // 2. Unstarted thread handle.
  static constexpr std::string_view kUnstartedReqName = "unstarted-req";
  zx::thread unstarted_thread;
  ASSERT_OK(zx::thread::create(*zx::process::self(), kUnstartedReqName.data(),
                               static_cast<uint32_t>(kUnstartedReqName.size()), 0,
                               &unstarted_thread));
  EXPECT_EQ(zx_futex_requeue(&futex1, 1, 100, &futex2, 1, unstarted_thread.get()),
            ZX_ERR_INVALID_ARGS);

  // 3. Proposed owner is waiting on wake or requeue futex.
  TestThread waiter_wake;
  TestThread waiter_requeue;
  ASSERT_NO_FATAL_FAILURE(waiter_wake.Start(&futex1));
  ASSERT_NO_FATAL_FAILURE(waiter_requeue.Start(&futex2));
  EXPECT_EQ(zx_futex_requeue(&futex1, 1, 100, &futex2, 1, waiter_wake.thread().get()),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_requeue(&futex1, 1, 100, &futex2, 1, waiter_requeue.thread().get()),
            ZX_ERR_INVALID_ARGS);
  EXPECT_OK(zx_futex_wake(&futex1, 1));
  EXPECT_OK(zx_futex_wake(&futex2, 1));
  ASSERT_NO_FATAL_FAILURE(waiter_wake.WaitUntilWoken());
  ASSERT_NO_FATAL_FAILURE(waiter_requeue.WaitUntilWoken());
  waiter_wake.Shutdown();
  waiter_requeue.Shutdown();

  // 4. Dead / terminated thread as owner.
  zx::thread dead_thread;
  ASSERT_NO_FATAL_FAILURE(CreateDeadThread(&dead_thread));

  EXPECT_OK(zx_futex_requeue(&futex1, 0, 100, &futex2, 0, dead_thread.get()));
}

TEST(FutexTest, UnmappedAddress) {
  const size_t size = zx_system_get_page_size();
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(size, 0, &vmo));
  zx_vaddr_t addr;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0 /* vmar_offset */, vmo,
                                       0 /* vmo_offset */, size, &addr));
  ASSERT_OK(zx::vmar::root_self()->unmap(addr, size));
  auto* unmapped_futex = reinterpret_cast<zx_futex_t*>(addr);

  // futex wait on an unmapped address returns ZX_ERR_NOT_FOUND.
  EXPECT_EQ(zx_futex_wait(unmapped_futex, 0, ZX_HANDLE_INVALID, 0), ZX_ERR_NOT_FOUND);

  // futex requeue on an unmapped address returns ZX_ERR_NOT_FOUND.
  zx_futex_t valid_futex = 0;
  EXPECT_EQ(zx_futex_requeue(unmapped_futex, 1, 0, &valid_futex, 1, ZX_HANDLE_INVALID),
            ZX_ERR_NOT_FOUND);
}

#if defined(__aarch64__)
// Regression tests for b/505923588
#define NULL_FUTEX_PTR ((zx_futex_t*)0xff00000000000000ULL)

TEST(FutexTest, WaitWithNullIdReturnsInvalidArgs) {
  zx_status_t status = zx_futex_wait(NULL_FUTEX_PTR, 0, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}

TEST(FutexTest, RequeueWithFirstNullIdReturnsInvalidArgs) {
  zx_futex_t valid_futex = 0;
  zx_status_t status = zx_futex_requeue(NULL_FUTEX_PTR, 1, 0, &valid_futex, 1, ZX_HANDLE_INVALID);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}

TEST(FutexTest, RequeueWithSecondNullIdReturnsInvalidArgs) {
  zx_futex_t valid_futex = 0;
  zx_status_t status = zx_futex_requeue(&valid_futex, 1, 0, NULL_FUTEX_PTR, 1, ZX_HANDLE_INVALID);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}

TEST(FutexTest, WakeWithNullIdReturnsInvalidArgs) {
  zx_status_t status = zx_futex_wake(NULL_FUTEX_PTR, 1);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}
#endif  // defined(__aarch64__)

}  // namespace
}  // namespace futex

namespace standalone {
[[gnu::weak]] zx::unowned_resource GetSystemResource();
}  // namespace standalone

namespace futex {
namespace {

zx_status_t AcquireTestProfileResource(zx::resource* out_profile_rsrc) {
  static zx_handle_t cached_rsrc = []() -> zx_handle_t {
    zx::resource rsrc;
    if (standalone::GetSystemResource) {
      zx::unowned_resource sys_rsrc = standalone::GetSystemResource();
      if (sys_rsrc->is_valid() &&
          zx::resource::create(*sys_rsrc, ZX_RSRC_KIND_SYSTEM, ZX_RSRC_SYSTEM_PROFILE_BASE, 1,
                               nullptr, 0, &rsrc) == ZX_OK) {
        return rsrc.release();
      }
    }
    return ZX_HANDLE_INVALID;
  }();
  if (cached_rsrc == ZX_HANDLE_INVALID) {
    return ZX_ERR_UNAVAILABLE;
  }
  return zx::unowned_resource(cached_rsrc)->duplicate(ZX_RIGHT_SAME_RIGHTS, out_profile_rsrc);
}

TEST(FutexTest, SwapInvalidArgsAndWrongType) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t futex1 = 10;
  zx_futex_t futex2 = 20;

  // 1. wake_ptr == wait_ptr is rejected with ZX_ERR_INVALID_ARGS.
  EXPECT_EQ(zx_futex_swap(&futex1, &futex1, 10, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);

  // 2. Null or unaligned pointers are rejected with ZX_ERR_INVALID_ARGS.
  EXPECT_EQ(zx_futex_swap(nullptr, &futex2, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_swap(&futex1, nullptr, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  alignas(8) uint8_t unaligned_buf[16] = {};
  auto* unaligned_ptr = reinterpret_cast<zx_futex_t*>(unaligned_buf + 1);
  EXPECT_EQ(zx_futex_swap(unaligned_ptr, &futex2, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_swap(&futex1, unaligned_ptr, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);

#if defined(__aarch64__)
  EXPECT_EQ(zx_futex_swap(NULL_FUTEX_PTR, &futex2, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(zx_futex_swap(&futex1, NULL_FUTEX_PTR, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);

  // AArch64 TBI: same futex address with different top-byte tags must be rejected as the same
  // futex (`ZX_ERR_INVALID_ARGS`).
  auto tag_ptr = [](const zx_futex_t* p, uint8_t tag) -> const zx_futex_t* {
    const uintptr_t raw = reinterpret_cast<uintptr_t>(p) & 0x00ffffffffffffffULL;
    return reinterpret_cast<const zx_futex_t*>((static_cast<uintptr_t>(tag) << 56) | raw);
  };
  EXPECT_EQ(zx_futex_swap(tag_ptr(&futex1, 0x11), tag_ptr(&futex1, 0x22), 10, ZX_HANDLE_INVALID,
                          ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
#endif

  // Cases 3-10 run with a waiter blocked on `wake_ptr`, so `zx_futex_swap` reaches its own
  // validation instead of reducing to `zx_futex_wait`, and check that each error leaves the waiter
  // blocked (no wake).
  TestThread waiter_on_wake;
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.Start(&futex1));

  // 3. Wrong handle type for new_futex_owner returns ZX_ERR_WRONG_TYPE (when wait_ptr matches).
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  EXPECT_EQ(zx_futex_swap(&futex1, &futex2, 20, event.get(), ZX_TIME_INFINITE_PAST),
            ZX_ERR_WRONG_TYPE);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

  // 4. Non-zero invalid handle for new_futex_owner returns ZX_ERR_BAD_HANDLE (when wait_ptr
  // matches).
  zx_handle_t bad_handle = ZX_HANDLE_INVALID;
  {
    zx::event temp;
    ASSERT_OK(zx::event::create(0, &temp));
    bad_handle = temp.get();
  }
  EXPECT_EQ(zx_futex_swap(&futex1, &futex2, 20, bad_handle, ZX_TIME_INFINITE_PAST),
            ZX_ERR_BAD_HANDLE);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

  // 5. Unstarted thread handle returns ZX_ERR_INVALID_ARGS.
  static constexpr std::string_view kUnstartedSwapName = "unstarted-swap";
  zx::thread unstarted_thread;
  ASSERT_OK(zx::thread::create(*zx::process::self(), kUnstartedSwapName.data(),
                               static_cast<uint32_t>(kUnstartedSwapName.size()), 0,
                               &unstarted_thread));
  EXPECT_EQ(zx_futex_swap(&futex1, &futex2, 20, unstarted_thread.get(), ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

  // 6. Cross-process started thread handle returns ZX_ERR_INVALID_ARGS.
  {
    static constexpr std::string_view kOtherProcName = "swap-other-proc";
    static constexpr std::string_view kOtherThreadName = "swap-other-thread";
    zx::process other_proc;
    zx::vmar other_vmar;
    ASSERT_OK(zx::process::create(*zx::job::default_job(), kOtherProcName.data(),
                                  static_cast<uint32_t>(kOtherProcName.size()), 0, &other_proc,
                                  &other_vmar));
    zx::suspend_token other_suspend;
    // Declare `kill_other` after `other_suspend` so teardown kills `other_proc` and waits for
    // termination while `other_suspend` is still held, ensuring `other_thread` never resumes at
    // unmapped PC `0x1000`.
    auto kill_other = fit::defer([&] {
      (void)other_proc.kill();
      (void)other_proc.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), nullptr);
    });
    zx::thread other_thread;
    ASSERT_OK(zx::thread::create(other_proc, kOtherThreadName.data(),
                                 static_cast<uint32_t>(kOtherThreadName.size()), 0, &other_thread));
    ASSERT_OK(other_thread.suspend(&other_suspend));
    ASSERT_OK(other_proc.start(other_thread, 0x1000, 0x1000, zx::handle(), 0));
    EXPECT_EQ(zx_futex_swap(&futex1, &futex2, 20, other_thread.get(), ZX_TIME_INFINITE_PAST),
              ZX_ERR_INVALID_ARGS);
    ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
    EXPECT_FALSE(waiter_on_wake.HasWaitReturned());
  }

  // 7. Current thread as new_futex_owner returns ZX_ERR_INVALID_ARGS.
  EXPECT_EQ(zx_futex_swap(&futex1, &futex2, 20, zx_thread_self(), ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

  // 8. Proposed owner already waiting on wait_ptr returns ZX_ERR_INVALID_ARGS.
  TestThread waiter_on_wait;
  ASSERT_NO_FATAL_FAILURE(waiter_on_wait.Start(&futex2));
  EXPECT_EQ(
      zx_futex_swap(&futex1, &futex2, 20, waiter_on_wait.thread().get(), ZX_TIME_INFINITE_PAST),
      ZX_ERR_INVALID_ARGS);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());
  EXPECT_OK(zx_futex_wake(&futex2, 1));
  ASSERT_NO_FATAL_FAILURE(waiter_on_wait.WaitUntilWoken());
  waiter_on_wait.Shutdown();

  // 9. Unmapped wait_ptr returns ZX_ERR_NOT_FOUND.
  const size_t page_size = zx_system_get_page_size();
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &vmo));
  zx_vaddr_t addr = 0;
  ASSERT_OK(
      zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, page_size, &addr));
  ASSERT_OK(zx::vmar::root_self()->unmap(addr, page_size));
  auto* unmapped_futex = reinterpret_cast<zx_futex_t*>(addr);
  EXPECT_EQ(zx_futex_swap(&futex1, unmapped_futex, 0, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_NOT_FOUND);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

  // 10. Non-readable wait_ptr (ZX_VM_PERM_NONE) returns ZX_ERR_ACCESS_DENIED.
  zx_vaddr_t no_perm_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(0, 0, vmo, 0, page_size, &no_perm_addr));
  auto unmap_no_perm =
      fit::defer([&]() { (void)zx::vmar::root_self()->unmap(no_perm_addr, page_size); });
  auto* no_perm_futex = reinterpret_cast<zx_futex_t*>(no_perm_addr);
  EXPECT_EQ(zx_futex_swap(&futex1, no_perm_futex, 0, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_ACCESS_DENIED);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter_on_wake.HasWaitReturned());

#if defined(__aarch64__)
  // 11. Valid tagged wake_ptr wakes a waiter blocked on the untagged futex address.
  EXPECT_EQ(zx_futex_swap(tag_ptr(&futex1, 0xab), &futex2, 20, ZX_HANDLE_INVALID, 0),
            ZX_ERR_TIMED_OUT);
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.WaitUntilWoken());
  EXPECT_OK(waiter_on_wake.wait_result());
  waiter_on_wake.Shutdown();
#else
  EXPECT_OK(zx_futex_wake(&futex1, 1));
  ASSERT_NO_FATAL_FAILURE(waiter_on_wake.WaitUntilWoken());
  waiter_on_wake.Shutdown();
#endif
}

// A `wake_ptr` outside the user address space is rejected with ZX_ERR_INVALID_ARGS even though
// it has no active futex (which would otherwise reduce the swap to a wait on `wait_ptr`).
TEST(FutexTest, SwapKernelAddressWakePtrReturnsInvalidArgs) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  // Aligned and outside the user address space on x86-64, arm64, and riscv64.
  auto* kernel_futex = reinterpret_cast<zx_futex_t*>(0xffffff8000000000UL);
  zx_futex_t wait_futex = 20;
  EXPECT_EQ(zx_futex_swap(kernel_futex, &wait_futex, 20, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
            ZX_ERR_INVALID_ARGS);
}

TEST(FutexTest, SwapWakeAndWait) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 100;
  zx_futex_t wait_futex = 200;
  zx::event release_waiters;
  ASSERT_OK(zx::event::create(0, &release_waiters));

  struct HoldWaiter {
    zx::thread handle;
    zx_koid_t koid = ZX_KOID_INVALID;
    std::atomic<bool> ready{false};
    std::atomic<bool> woke{false};
    std::atomic<zx_status_t> wait_status{ZX_ERR_INTERNAL};
    std::thread thread;
  };
  HoldWaiter waiters[2];

  auto cleanup = fit::defer([&]() {
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&wait_futex, kThreadWakeAllCount);
    (void)release_waiters.signal(0, ZX_USER_SIGNAL_0);
    for (auto& w : waiters) {
      if (w.thread.joinable()) {
        w.thread.join();
      }
    }
  });

  const zx_handle_t main_thread_handle = zx_thread_self();
  for (auto& w : waiters) {
    w.thread = std::thread([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w.handle));
      zx_info_handle_basic_t info{};
      ASSERT_OK(w.handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      w.koid = info.koid;
      w.ready.store(true, std::memory_order_release);
      w.wait_status.store(zx_futex_wait(&wake_futex, 100, main_thread_handle, ZX_TIME_INFINITE),
                          std::memory_order_release);
      w.woke.store(true, std::memory_order_release);
      // Stay alive until released so disown_all_queues on thread exit does not clear wait_futex's
      // owner before the test inspects it.
      (void)release_waiters.wait_one(ZX_USER_SIGNAL_0, zx::time::infinite(), nullptr);
    });
    WaitFor([&]() { return w.ready.load(std::memory_order_acquire); },
            []() { printf("waiting for waiter thread to start\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
  }

  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_NE(owner_koid, ZX_KOID_INVALID);

  zx::thread swapper_handle;
  std::atomic<bool> swapper_started{false};
  std::atomic<zx_status_t> swap_status{ZX_ERR_INTERNAL};
  const zx_handle_t new_owner_handle = waiters[0].handle.get();
  const zx_koid_t expected_owner_koid = waiters[0].koid;

  std::thread swapper([&]() {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &swapper_handle));
    swapper_started.store(true, std::memory_order_release);
    swap_status.store(
        zx_futex_swap(&wake_futex, &wait_futex, 200, new_owner_handle, ZX_TIME_INFINITE),
        std::memory_order_release);
  });

  WaitFor([&]() { return swapper_started.load(std::memory_order_acquire); },
          []() { printf("waiting for swapper thread to start\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(swapper_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
  WaitFor(
      [&]() {
        return waiters[0].woke.load(std::memory_order_acquire) ||
               waiters[1].woke.load(std::memory_order_acquire);
      },
      []() { printf("waiting for 1 waiter on wake_futex to wake\n"); });

  // Exactly 1 waiter on wake_futex was woken, and wake_futex's owner was cleared to nothing.
  const int woke_count = (waiters[0].woke.load(std::memory_order_acquire) ? 1 : 0) +
                         (waiters[1].woke.load(std::memory_order_acquire) ? 1 : 0);
  EXPECT_EQ(woke_count, 1);
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  // wait_futex's owner is now waiters[0] (even though waiters[0] was waiting on wake_futex when
  // zx_futex_swap began).
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, expected_owner_koid);

  // Wake the swapper and the second waiter.
  ASSERT_OK(zx_futex_wake(&wait_futex, 1));
  swapper.join();
  EXPECT_OK(swap_status.load(std::memory_order_acquire));
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  ASSERT_OK(zx_futex_wake(&wake_futex, 1));
  WaitFor(
      [&]() {
        return waiters[0].woke.load(std::memory_order_acquire) &&
               waiters[1].woke.load(std::memory_order_acquire);
      },
      []() { printf("waiting for second waiter on wake_futex to wake\n"); });
  EXPECT_OK(waiters[0].wait_status.load(std::memory_order_acquire));
  EXPECT_OK(waiters[1].wait_status.load(std::memory_order_acquire));

  ASSERT_OK(release_waiters.signal(0, ZX_USER_SIGNAL_0));
  for (auto& w : waiters) {
    w.thread.join();
  }
  cleanup.cancel();
}

TEST(FutexTest, SwapValueMismatchStillWakes) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 10;
  zx_futex_t wait_futex = 20;
  TestThread waiter;

  auto cleanup = fit::defer([&]() {
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    waiter.Shutdown();
  });

  ASSERT_NO_FATAL_FAILURE(waiter.Start(&wake_futex, zx::duration::infinite(), zx_thread_self()));
  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_NE(owner_koid, ZX_KOID_INVALID);

  // Pass a mismatched current_value (21 != 20). The call must return ZX_ERR_BAD_STATE without
  // blocking, while still waking the waiter on wake_futex and clearing wake_futex's owner.
  EXPECT_EQ(zx_futex_swap(&wake_futex, &wait_futex, 21, waiter.thread().get(), ZX_TIME_INFINITE),
            ZX_ERR_BAD_STATE);

  ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
  EXPECT_OK(waiter.wait_result());
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  waiter.Shutdown();

  // Value mismatch must also take precedence over ZX_ERR_BAD_HANDLE (without triggering
  // ZX_POL_BAD_HANDLE) and ZX_ERR_WRONG_TYPE, while still waking wake_futex and clearing its
  // owner.
  zx_handle_t bad_handle = ZX_HANDLE_INVALID;
  {
    zx::event temp;
    ASSERT_OK(zx::event::create(0, &temp));
    bad_handle = temp.get();
  }
  zx::event wrong_type_handle;
  ASSERT_OK(zx::event::create(0, &wrong_type_handle));

  for (const zx_handle_t invalid_owner : {bad_handle, wrong_type_handle.get()}) {
    TestThread mismatch_waiter;
    auto mismatch_cleanup = fit::defer([&]() {
      (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
      mismatch_waiter.Shutdown();
    });
    ASSERT_NO_FATAL_FAILURE(
        mismatch_waiter.Start(&wake_futex, zx::duration::infinite(), zx_thread_self()));
    ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
    EXPECT_NE(owner_koid, ZX_KOID_INVALID);

    EXPECT_EQ(zx_futex_swap(&wake_futex, &wait_futex, 21, invalid_owner, ZX_TIME_INFINITE),
              ZX_ERR_BAD_STATE);

    ASSERT_NO_FATAL_FAILURE(mismatch_waiter.WaitUntilWoken());
    EXPECT_OK(mismatch_waiter.wait_result());
    ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
    EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
    ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
    EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
    mismatch_waiter.Shutdown();
    mismatch_cleanup.cancel();
  }

  cleanup.cancel();
}

TEST(FutexTest, SwapNoWaiterAndTimeout) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 1;
  zx_futex_t wait_futex = 2;

  std::atomic<bool> helper_ready{false};
  zx::event stop_helper;
  ASSERT_OK(zx::event::create(0, &stop_helper));
  zx::thread helper_handle;
  std::thread helper([&]() {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &helper_handle));
    helper_ready.store(true, std::memory_order_release);
    (void)stop_helper.wait_one(ZX_USER_SIGNAL_0, zx::time::infinite(), nullptr);
  });
  WaitFor([&]() { return helper_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for helper thread\n"); });

  // 1. Immediate timeout with no waiter on wake_futex.
  EXPECT_EQ(zx_futex_swap(&wake_futex, &wait_futex, 2, helper_handle.get(), 0), ZX_ERR_TIMED_OUT);
  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  // 2. Relative deadline timeout with no waiter on wake_futex.
  const zx::time deadline = zx::deadline_after(zx::msec(20));
  EXPECT_EQ(zx_futex_swap(&wake_futex, &wait_futex, 2, helper_handle.get(), deadline.get()),
            ZX_ERR_TIMED_OUT);
  EXPECT_GE(zx::clock::get_monotonic().get(), deadline.get());
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  // 3. Immediate timeout (deadline == 0) WITH a blocked waiter and owner on wake_futex: must
  // return ZX_ERR_TIMED_OUT while still waking the waiter and clearing wake_futex's owner
  // (exercising the error-path successor unblock).
  {
    TestThread waiter;
    auto waiter_cleanup = fit::defer([&]() {
      (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
      waiter.Shutdown();
    });
    ASSERT_NO_FATAL_FAILURE(waiter.Start(&wake_futex, zx::duration::infinite(), zx_thread_self()));
    ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
    EXPECT_NE(owner_koid, ZX_KOID_INVALID);

    EXPECT_EQ(zx_futex_swap(&wake_futex, &wait_futex, 2, helper_handle.get(), 0), ZX_ERR_TIMED_OUT);

    ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
    EXPECT_OK(waiter.wait_result());
    ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
    EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
    ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
    EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
    waiter.Shutdown();
    waiter_cleanup.cancel();
  }

  ASSERT_OK(stop_helper.signal(0, ZX_USER_SIGNAL_0));
  helper.join();
}

TEST(FutexTest, SwapOwnerPriorityInheritance) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t server_futex = 1;
  zx_futex_t caller_futex = 1;
  zx_futex_t downstream_futex = 1;

  zx::event t3_stop;
  ASSERT_OK(zx::event::create(0, &t3_stop));
  zx::thread t3_handle;
  std::atomic<bool> t3_ready{false};
  std::thread t3([&]() {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &t3_handle));
    t3_ready.store(true, std::memory_order_release);
    (void)t3_stop.wait_one(ZX_USER_SIGNAL_0, zx::time::infinite(), nullptr);
  });
  WaitFor([&]() { return t3_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for t3\n"); });

  zx::thread server_handle;
  zx_koid_t server_koid = ZX_KOID_INVALID;
  std::atomic<bool> server_ready{false};
  std::atomic<bool> server_woke{false};
  std::thread server([&]() {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &server_handle));
    zx_info_handle_basic_t info{};
    ASSERT_OK(server_handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
    server_koid = info.koid;
    server_ready.store(true, std::memory_order_release);

    ASSERT_OK(zx_futex_wait(&server_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
    server_woke.store(true, std::memory_order_release);

    // Block on downstream_futex owned by t3, so that PI chains caller -> server -> t3.
    ASSERT_OK(zx_futex_wait(&downstream_futex, 1, t3_handle.get(), ZX_TIME_INFINITE));

    // Now wake caller.
    __atomic_store_n(&caller_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_wake(&caller_futex, 1));
  });

  WaitFor([&]() { return server_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for server\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(server_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  zx::thread caller_handle;
  std::atomic<bool> caller_started{false};
  std::thread caller([&]() {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_handle));
    caller_started.store(true, std::memory_order_release);
    __atomic_store_n(&server_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(
        zx_futex_swap(&server_futex, &caller_futex, 1, server_handle.get(), ZX_TIME_INFINITE));
  });

  WaitFor(
      [&]() {
        return caller_started.load(std::memory_order_acquire) &&
               server_woke.load(std::memory_order_acquire);
      },
      []() { printf("waiting for swap to wake server\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(server_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&caller_futex, &owner_koid));
  EXPECT_EQ(owner_koid, server_koid);

  zx_info_handle_basic_t t3_info{};
  ASSERT_OK(t3_handle.get_info(ZX_INFO_HANDLE_BASIC, &t3_info, sizeof(t3_info), nullptr, nullptr));
  ASSERT_OK(zx_futex_get_owner(&downstream_futex, &owner_koid));
  EXPECT_EQ(owner_koid, t3_info.koid);

  __atomic_store_n(&downstream_futex, 0, __ATOMIC_RELEASE);
  ASSERT_OK(zx_futex_wake(&downstream_futex, 1));
  caller.join();
  server.join();

  ASSERT_OK(t3_stop.signal(0, ZX_USER_SIGNAL_0));
  t3.join();
}

// Deterministic PI cycle-rejection test: `cycle_owner` is blocked on `mid_futex` owned by
// `caller`, so when `caller` swaps onto `wait_futex` naming `cycle_owner` as `new_futex_owner`,
// `cycle_owner` is rejected (to prevent a PI cycle) and `wait_futex` has no owner while `w` is
// still woken on `wake_futex`.
TEST(FutexTest, SwapCycleRejectionClearsOwner) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 1;
  zx_futex_t wait_futex = 1;
  zx_futex_t mid_futex = 1;

  zx::thread caller_handle;
  std::atomic<bool> caller_handle_ready{false};
  std::atomic<bool> caller_go{false};
  std::atomic<zx_status_t> caller_status{ZX_ERR_INTERNAL};

  zx::thread cycle_owner_handle;
  std::atomic<bool> cycle_owner_ready{false};

  TestThread waiter;
  TestThread prior_wait_waiter;
  std::thread cycle_owner;
  std::thread caller;

  auto join_threads = fit::defer([&] {
    if (caller.joinable()) {
      caller.join();
    }
    if (cycle_owner.joinable()) {
      cycle_owner.join();
    }
    prior_wait_waiter.Shutdown();
    waiter.Shutdown();
  });
  auto cleanup = fit::defer([&] {
    caller_go.store(true, std::memory_order_release);
    caller_handle_ready.store(true, std::memory_order_release);
    __atomic_store_n(&wake_futex, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&wait_futex, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&mid_futex, 0, __ATOMIC_RELEASE);
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&wait_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&mid_futex, kThreadWakeAllCount);
  });

  // Establish a pre-existing owner on `wait_futex` so cycle rejection must clear it to
  // `ZX_KOID_INVALID`.
  ASSERT_NO_FATAL_FAILURE(
      prior_wait_waiter.Start(&wait_futex, zx::duration::infinite(), zx_thread_self()));
  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_NE(owner_koid, ZX_KOID_INVALID);

  cycle_owner = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &cycle_owner_handle));
    WaitFor([&] { return caller_handle_ready.load(std::memory_order_acquire); },
            [] { printf("waiting for caller handle\n"); });
    cycle_owner_ready.store(true, std::memory_order_release);
    ASSERT_OK(zx_futex_wait(&mid_futex, 1, caller_handle.get(), ZX_TIME_INFINITE));
  });

  ASSERT_NO_FATAL_FAILURE(waiter.Start(&wake_futex));

  caller = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_handle));
    caller_handle_ready.store(true, std::memory_order_release);
    WaitFor([&]() { return caller_go.load(std::memory_order_acquire); },
            []() { printf("waiting for cycle setup\n"); });
    __atomic_store_n(&wake_futex, 0, __ATOMIC_RELEASE);
    caller_status.store(
        zx_futex_swap(&wake_futex, &wait_futex, 1, cycle_owner_handle.get(), ZX_TIME_INFINITE),
        std::memory_order_release);
  });

  WaitFor([&]() { return cycle_owner_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for cycle_owner\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(cycle_owner_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Trigger the swap: `cycle_owner` -> `mid_futex` -> `caller`, so naming `cycle_owner` on
  // `wait_futex` would create a cycle and must be rejected (`wait_futex` owner == ZX_KOID_INVALID).
  caller_go.store(true, std::memory_order_release);
  ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
  EXPECT_OK(waiter.wait_result());
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wait_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);

  __atomic_store_n(&wait_futex, 0, __ATOMIC_RELEASE);
  ASSERT_OK(zx_futex_wake(&wait_futex, 1));
  ASSERT_OK(zx_futex_wake(&wait_futex, 1));
  caller.join();
  EXPECT_OK(caller_status.load(std::memory_order_acquire));
  ASSERT_NO_FATAL_FAILURE(prior_wait_waiter.WaitUntilWoken());
  EXPECT_OK(prior_wait_waiter.wait_result());
  prior_wait_waiter.Shutdown();

  __atomic_store_n(&mid_futex, 0, __ATOMIC_RELEASE);
  ASSERT_OK(zx_futex_wake(&mid_futex, 1));
  cycle_owner.join();
  waiter.Shutdown();
  cleanup.cancel();
  join_threads.cancel();
}

zx_status_t CreateDeadlineProfile(const zx::resource& profile_rsrc, zx_duration_mono_t capacity,
                                  zx_duration_mono_t deadline, uint64_t cpu_mask,
                                  zx::profile* out) {
  zx_profile_info_t info = {};
  info.flags = ZX_PROFILE_INFO_FLAG_DEADLINE;
  if (cpu_mask != 0) {
    info.flags |= ZX_PROFILE_INFO_FLAG_CPU_MASK;
    info.cpu_affinity_mask.mask[0] = cpu_mask;
  }
  info.deadline_params = {
      .capacity = capacity,
      .relative_deadline = deadline,
      .period = deadline,
  };
  return zx::profile::create(profile_rsrc, 0u, &info, out);
}

zx_status_t CreateDefaultFairProfile(const zx::resource& profile_rsrc, zx::profile* out) {
  zx_profile_info_t info = {};
  info.flags = ZX_PROFILE_INFO_FLAG_PRIORITY | ZX_PROFILE_INFO_FLAG_NO_INHERIT;
  info.priority = ZX_PRIORITY_DEFAULT;
  return zx::profile::create(profile_rsrc, 0u, &info, out);
}

// Round trips via zx_futex_swap with priority inheritance between a deadline caller and a fair
// server, and between a fair caller and a deadline server.
TEST(FutexTest, SwapDeadlineRoundTrips) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx::resource profile_rsrc;
  if (AcquireTestProfileResource(&profile_rsrc) != ZX_OK) {
    ZXTEST_SKIP("Cannot acquire the profile resource");
  }
  zx::profile deadline_profile;
  ASSERT_OK(CreateDeadlineProfile(profile_rsrc, ZX_MSEC(2), ZX_MSEC(10), 0, &deadline_profile));
  zx::profile fair_profile;
  ASSERT_OK(CreateDefaultFairProfile(profile_rsrc, &fair_profile));
  auto restore_profile =
      fit::defer([&]() { (void)zx::thread::self()->set_profile(fair_profile, 0); });

  constexpr uint32_t kRoundTrips = 100;
  for (const bool deadline_caller : {true, false}) {
    zx_futex_t server_futex = 1;
    zx_futex_t caller_futex = 1;
    zx::thread server_handle;
    std::atomic<bool> server_ready{false};

    std::thread server([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &server_handle));
      if (!deadline_caller) {
        ASSERT_OK(zx::thread::self()->set_profile(deadline_profile, 0));
      }
      server_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&server_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      for (uint32_t i = 0; i < kRoundTrips; ++i) {
        __atomic_store_n(&server_futex, 1, __ATOMIC_RELEASE);
        __atomic_store_n(&caller_futex, 0, __ATOMIC_RELEASE);
        if (i + 1 < kRoundTrips) {
          ASSERT_OK(
              zx_futex_swap(&caller_futex, &server_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
        } else {
          ASSERT_OK(zx_futex_wake(&caller_futex, 1));
        }
      }
    });

    WaitFor([&]() { return server_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for server\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(server_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
    if (deadline_caller) {
      ASSERT_OK(zx::thread::self()->set_profile(deadline_profile, 0));
    }
    for (uint32_t i = 0; i < kRoundTrips; ++i) {
      __atomic_store_n(&caller_futex, 1, __ATOMIC_RELEASE);
      __atomic_store_n(&server_futex, 0, __ATOMIC_RELEASE);
      ASSERT_OK(
          zx_futex_swap(&server_futex, &caller_futex, 1, server_handle.get(), ZX_TIME_INFINITE));
    }
    server.join();
    ASSERT_OK(zx::thread::self()->set_profile(fair_profile, 0));
  }
}

TEST(FutexTest, SwapNestedChainAndCallback) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  // Part 1: 2-hop nested chain A -> W -> T3 and return T3 -> W -> A.
  {
    zx_futex_t a_futex = 1;
    zx_futex_t w_futex = 1;
    zx_futex_t t3_futex = 1;
    zx::thread w_handle;
    zx::thread t3_handle;
    std::atomic<bool> w_ready{false};
    std::atomic<bool> t3_ready{false};
    std::atomic<uint32_t> t3_runs{0};

    std::thread t3([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &t3_handle));
      t3_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&t3_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      t3_runs.fetch_add(1, std::memory_order_release);
      __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
      EXPECT_EQ(zx_futex_swap(&w_futex, &t3_futex, 999, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
                ZX_ERR_BAD_STATE);
    });

    WaitFor([&]() { return t3_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for t3\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(t3_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    std::thread w([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w_handle));
      w_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&w_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));

      // Forward nested swap to T3.
      __atomic_store_n(&w_futex, 1, __ATOMIC_RELEASE);
      __atomic_store_n(&t3_futex, 0, __ATOMIC_RELEASE);
      ASSERT_OK(zx_futex_swap(&t3_futex, &w_futex, 1, t3_handle.get(), ZX_TIME_INFINITE));

      // Return to A.
      __atomic_store_n(&a_futex, 0, __ATOMIC_RELEASE);
      EXPECT_EQ(zx_futex_swap(&a_futex, &w_futex, 999, ZX_HANDLE_INVALID, ZX_TIME_INFINITE_PAST),
                ZX_ERR_BAD_STATE);
    });

    WaitFor([&]() { return w_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for w\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&w_futex, &a_futex, 1, w_handle.get(), ZX_TIME_INFINITE));
    EXPECT_EQ(t3_runs.load(std::memory_order_acquire), 1u);
    w.join();
    t3.join();
  }

  // Part 2: Nested binder callback where borrower B swaps to wake its donor A and names A as
  // new_futex_owner of b_futex (post-wake cycle check must accept A as owner).
  {
    zx_futex_t a_futex = 1;
    zx_futex_t b_futex = 1;
    zx::thread a_handle;
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &a_handle));
    zx_info_handle_basic_t a_info{};
    ASSERT_OK(a_handle.get_info(ZX_INFO_HANDLE_BASIC, &a_info, sizeof(a_info), nullptr, nullptr));

    zx::thread b_handle;
    std::atomic<bool> b_ready{false};
    std::thread b([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &b_handle));
      b_ready.store(true, std::memory_order_release);

      // Park waiting for initial call from A.
      ASSERT_OK(zx_futex_wait(&b_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));

      // Perform a nested callback to A: wake A on a_futex and block on b_futex with A as owner.
      __atomic_store_n(&b_futex, 2, __ATOMIC_RELEASE);
      __atomic_store_n(&a_futex, 0, __ATOMIC_RELEASE);
      ASSERT_OK(zx_futex_swap(&a_futex, &b_futex, 2, a_handle.get(), ZX_TIME_INFINITE));

      // Final reply to A after A replies to the nested callback.
      __atomic_store_n(&a_futex, 0, __ATOMIC_RELEASE);
      ASSERT_OK(zx_futex_wake(&a_futex, 1));
    });

    WaitFor([&]() { return b_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for b\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(b_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    // A calls B.
    __atomic_store_n(&b_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&b_futex, &a_futex, 1, b_handle.get(), ZX_TIME_INFINITE));

    // A has been woken by B's nested callback. Verify b_futex has A as its PI owner.
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(b_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
    zx_koid_t b_owner_koid = ZX_KOID_INVALID;
    ASSERT_OK(zx_futex_get_owner(&b_futex, &b_owner_koid));
    EXPECT_EQ(b_owner_koid, a_info.koid);

    // A replies to B's callback and waits for B's final reply.
    __atomic_store_n(&a_futex, 3, __ATOMIC_RELEASE);
    __atomic_store_n(&b_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&b_futex, &a_futex, 3, b_handle.get(), ZX_TIME_INFINITE));
    b.join();
  }
}

TEST(FutexTest, SwapKillDonorOrBorrowerMidSwap) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  // 1. Swapped-to owner exits while caller A waits on a_futex.
  {
    zx_futex_t a_futex = 1;
    zx_futex_t w_futex = 1;
    zx::thread w_handle;
    std::atomic<bool> w_ready{false};

    std::thread w([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w_handle));
      w_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&w_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      // Exit immediately without waking A.
    });

    WaitFor([&]() { return w_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for w\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    std::thread waker([&]() {
      ASSERT_OK(w_handle.wait_one(ZX_THREAD_TERMINATED, zx::time::infinite(), nullptr));
      // Once W has terminated, a_futex's owner must have been cleared on exit.
      WaitFor(
          [&]() {
            zx_koid_t k = ZX_KOID_INVALID;
            return zx_futex_get_owner(&a_futex, &k) == ZX_OK && k == ZX_KOID_INVALID;
          },
          []() { printf("waiting for a_futex owner to clear\n"); });
      __atomic_store_n(&a_futex, 0, __ATOMIC_RELEASE);
      EXPECT_OK(zx_futex_wake(&a_futex, 1));
    });

    __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&w_futex, &a_futex, 1, w_handle.get(), ZX_TIME_INFINITE));
    w.join();
    waker.join();
  }

  // 2. Caller times out while swapped-to owner W continues running.
  {
    zx_futex_t a_futex = 1;
    zx_futex_t w_futex = 1;
    zx::thread w_handle;
    std::atomic<bool> w_ready{false};
    std::atomic<bool> a_timed_out{false};

    std::thread w([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w_handle));
      w_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&w_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      // Spin until caller A's wait times out, while W keeps running until it stops.
      while (!a_timed_out.load(std::memory_order_acquire)) {
        zx::nanosleep(zx::deadline_after(zx::usec(100)));
      }
    });

    WaitFor([&]() { return w_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for w\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
    EXPECT_EQ(zx_futex_swap(&w_futex, &a_futex, 1, w_handle.get(),
                            zx::deadline_after(zx::msec(10)).get()),
              ZX_ERR_TIMED_OUT);
    a_timed_out.store(true, std::memory_order_release);
    w.join();
  }
}

TEST(FutexTest, SwapInterruptViaWakeAndRequeue) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  // 1. Third-party zx_futex_wake on wait_ptr interrupts caller while W runs.
  {
    zx_futex_t a_futex = 1;
    zx_futex_t w_futex = 1;
    zx::thread a_handle;
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &a_handle));
    zx::thread w_handle;
    std::atomic<bool> w_ready{false};
    std::atomic<bool> w_running{false};
    std::atomic<bool> a_unblocked{false};

    std::thread w([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w_handle));
      w_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&w_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      w_running.store(true, std::memory_order_release);
      WaitFor([&]() { return a_unblocked.load(std::memory_order_acquire); },
              []() { printf("waiting for donor interrupt wake\n"); });
    });

    WaitFor([&]() { return w_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for w\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    std::thread interrupter([&]() {
      WaitFor([&]() { return w_running.load(std::memory_order_acquire); },
              []() { printf("waiting for w to run\n"); });
      ASSERT_NO_FATAL_FAILURE(WaitForKernelState(a_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
      __atomic_store_n(&a_futex, 0, __ATOMIC_RELEASE);
      ASSERT_OK(zx_futex_wake(&a_futex, 1));
    });

    __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&w_futex, &a_futex, 1, w_handle.get(), ZX_TIME_INFINITE));
    a_unblocked.store(true, std::memory_order_release);
    interrupter.join();
    w.join();
  }

  // 2. Third-party zx_futex_requeue moves waiter A to requeue_futex and wakes it.
  {
    zx_futex_t a_futex = 1;
    zx_futex_t requeue_futex = 2;
    zx_futex_t w_futex = 1;
    zx::thread a_handle;
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &a_handle));
    zx::thread w_handle;
    std::atomic<bool> w_ready{false};
    std::atomic<bool> w_running{false};
    std::atomic<bool> a_unblocked{false};

    std::thread w([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w_handle));
      w_ready.store(true, std::memory_order_release);
      ASSERT_OK(zx_futex_wait(&w_futex, 1, ZX_HANDLE_INVALID, ZX_TIME_INFINITE));
      w_running.store(true, std::memory_order_release);
      WaitFor([&]() { return a_unblocked.load(std::memory_order_acquire); },
              []() { printf("waiting for donor requeue wake\n"); });
    });

    WaitFor([&]() { return w_ready.load(std::memory_order_acquire); },
            []() { printf("waiting for w\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

    std::thread requeuer([&]() {
      WaitFor([&]() { return w_running.load(std::memory_order_acquire); },
              []() { printf("waiting for w to run\n"); });
      ASSERT_NO_FATAL_FAILURE(WaitForKernelState(a_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
      ASSERT_OK(zx_futex_requeue(&a_futex, 0, 1, &requeue_futex, 1, ZX_HANDLE_INVALID));
      ASSERT_OK(zx_futex_wake(&requeue_futex, 1));
    });

    __atomic_store_n(&w_futex, 0, __ATOMIC_RELEASE);
    ASSERT_OK(zx_futex_swap(&w_futex, &a_futex, 1, w_handle.get(), ZX_TIME_INFINITE));
    a_unblocked.store(true, std::memory_order_release);
    requeuer.join();
    w.join();
  }
}

// Verifies two-futex linearizability when two threads concurrently issue symmetric `zx_futex_swap`
// calls on initially inactive futexes (`(f1, f2)` and `(f2, f1)`, including on uncommitted VMO
// pages that incur `soft_fault` on `*wait_ptr`): whichever swap linearizes second must observe and
// wake the first thread rather than both threads missing each other and blocking until timeout.
TEST(FutexTest, SwapConcurrentUnactivatedSymmetricLinearizable) {
  NEEDS_NEXT_SKIP(zx_futex_swap);

  const size_t page_size = zx_system_get_page_size();
  for (int iter = 0; iter < 64; ++iter) {
    zx::vmo vmo;
    ASSERT_OK(zx::vmo::create(2 * page_size, 0, &vmo));
    zx_vaddr_t addr = 0;
    ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                         2 * page_size, &addr));
    auto unmap = fit::defer([&]() { zx::vmar::root_self()->unmap(addr, 2 * page_size); });

    auto* f1 = reinterpret_cast<zx_futex_t*>(addr);
    auto* f2 = reinterpret_cast<zx_futex_t*>(addr + page_size);
    std::atomic<uint32_t> ready{0};
    std::atomic<bool> go{false};
    zx_status_t t2_status = ZX_ERR_INTERNAL;

    std::thread t2([&]() {
      ready.fetch_add(1, std::memory_order_release);
      while (!go.load(std::memory_order_acquire)) {
      }
      t2_status = zx_futex_swap(f2, f1, 0, ZX_HANDLE_INVALID, zx_deadline_after(ZX_SEC(5)));
      if (t2_status == ZX_OK) {
        __atomic_store_n(f2, 1, __ATOMIC_RELEASE);
        zx_futex_wake(f2, 1);
      }
    });

    while (ready.load(std::memory_order_acquire) == 0) {
    }
    go.store(true, std::memory_order_release);
    zx_status_t t1_status =
        zx_futex_swap(f1, f2, 0, ZX_HANDLE_INVALID, zx_deadline_after(ZX_SEC(5)));
    if (t1_status == ZX_OK) {
      __atomic_store_n(f1, 1, __ATOMIC_RELEASE);
      ASSERT_OK(zx_futex_wake(f1, 1));
    }
    t2.join();

    EXPECT_TRUE(t1_status == ZX_OK || t1_status == ZX_ERR_BAD_STATE, "iter %d: t1=%d", iter,
                t1_status);
    EXPECT_TRUE(t2_status == ZX_OK || t2_status == ZX_ERR_BAD_STATE, "iter %d: t2=%d", iter,
                t2_status);
  }
}

// Verifies that a thread suspended while blocked in `zx_futex_swap` resumes into its
// wait phase via the vDSO retry wrapper without double-waking the wake futex.
TEST(FutexTest, FutexSwapSuspendDoesNotDoubleWake) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 100;
  zx_futex_t wait_futex = 200;

  struct Waiter {
    zx::thread handle;
    std::atomic<bool> ready{false};
    std::atomic<bool> woke{false};
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    std::thread thread;
  };
  Waiter waiters[2];

  zx::thread caller_handle;
  std::atomic<bool> caller_ready{false};
  std::atomic<bool> caller_done{false};
  std::atomic<zx_status_t> caller_status{ZX_ERR_INTERNAL};
  std::thread caller;

  auto join_threads = fit::defer([&] {
    if (caller.joinable()) {
      caller.join();
    }
    for (auto& w : waiters) {
      if (w.thread.joinable()) {
        w.thread.join();
      }
    }
  });
  auto cleanup = fit::defer([&] {
    __atomic_store_n(&wake_futex, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&wait_futex, 0, __ATOMIC_RELEASE);
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&wait_futex, kThreadWakeAllCount);
  });

  for (auto& w : waiters) {
    w.thread = std::thread([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w.handle));
      w.ready.store(true, std::memory_order_release);
      w.status.store(zx_futex_wait(&wake_futex, 100, ZX_HANDLE_INVALID, ZX_TIME_INFINITE),
                     std::memory_order_release);
      w.woke.store(true, std::memory_order_release);
    });
    WaitFor([&]() { return w.ready.load(std::memory_order_acquire); },
            []() { printf("waiting for waiter thread to start\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
  }

  caller = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_handle));
    caller_ready.store(true, std::memory_order_release);
    caller_status.store(
        zx_futex_swap(&wake_futex, &wait_futex, 200, ZX_HANDLE_INVALID, ZX_TIME_INFINITE),
        std::memory_order_release);
    caller_done.store(true, std::memory_order_release);
  });

  WaitFor([&]() { return caller_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for caller thread to start\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Exactly one waiter on `wake_futex` should have been woken by the swap.
  WaitFor(
      [&]() {
        return (waiters[0].woke.load(std::memory_order_acquire) ||
                waiters[1].woke.load(std::memory_order_acquire));
      },
      []() { printf("waiting for first waiter to wake\n"); });

  const bool w0_woke = waiters[0].woke.load(std::memory_order_acquire);
  const bool w1_woke = waiters[1].woke.load(std::memory_order_acquire);
  EXPECT_TRUE(w0_woke ^ w1_woke);

  const auto& remaining_waiter = w0_woke ? waiters[1] : waiters[0];
  EXPECT_FALSE(remaining_waiter.woke.load(std::memory_order_acquire));
  ASSERT_NO_FATAL_FAILURE(
      WaitForKernelState(remaining_waiter.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Suspend the caller while it is blocked in futex swap.
  zx::suspend_token suspend_token;
  ASSERT_OK(caller_handle.suspend(&suspend_token));
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_SUSPENDED));

  // Resume the caller. It should re-enter the kernel blocked on `wait_futex` via the vDSO
  // retry loop without re-waking `wake_futex`.
  suspend_token.reset();
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Verify the second waiter is STILL blocked on `wake_futex` and was not double-woken.
  EXPECT_FALSE(remaining_waiter.woke.load(std::memory_order_acquire));
  ASSERT_NO_FATAL_FAILURE(
      WaitForKernelState(remaining_waiter.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Wake `wait_futex` to allow the caller to complete.
  ASSERT_OK(zx_futex_wake(&wait_futex, 1));
  WaitFor([&]() { return caller_done.load(std::memory_order_acquire); },
          []() { printf("waiting for caller thread to finish\n"); });
  EXPECT_OK(caller_status.load(std::memory_order_acquire));

  // Wake the remaining waiter on `wake_futex` so it exits cleanly.
  ASSERT_OK(zx_futex_wake(&wake_futex, 1));
  WaitFor([&]() { return remaining_waiter.woke.load(std::memory_order_acquire); },
          []() { printf("waiting for remaining waiter thread to finish\n"); });
  EXPECT_OK(remaining_waiter.status.load(std::memory_order_acquire));
}

// Closing `new_futex_owner` while a thread blocked in `zx_futex_swap` is suspended causes the
// resumed vDSO `_zx_futex_wait` retry to fail with `ZX_ERR_BAD_HANDLE` without re-waking
// `wake_futex`.
TEST(FutexTest, FutexSwapSuspendOwnerClosedBeforeResume) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  zx_futex_t wake_futex = 100;
  zx_futex_t wait_futex = 200;
  zx_futex_t owner_futex = 300;

  struct Waiter {
    zx::thread handle;
    std::atomic<bool> ready{false};
    std::atomic<bool> woke{false};
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    std::thread thread;
  };
  Waiter waiters[2];

  std::atomic<bool> owner_ready{false};
  zx::thread caller_owner_handle;
  std::thread owner_thread;

  zx::thread caller_handle;
  std::atomic<bool> caller_ready{false};
  std::atomic<bool> caller_done{false};
  std::atomic<zx_status_t> caller_status{ZX_ERR_INTERNAL};
  std::thread caller;

  auto join_threads = fit::defer([&] {
    if (caller.joinable()) {
      caller.join();
    }
    if (owner_thread.joinable()) {
      owner_thread.join();
    }
    for (auto& w : waiters) {
      if (w.thread.joinable()) {
        w.thread.join();
      }
    }
  });
  auto cleanup = fit::defer([&] {
    __atomic_store_n(&owner_futex, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&wake_futex, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&wait_futex, 0, __ATOMIC_RELEASE);
    (void)zx_futex_wake(&owner_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(&wait_futex, kThreadWakeAllCount);
  });

  owner_thread = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_owner_handle));
    owner_ready.store(true, std::memory_order_release);
    (void)zx_futex_wait(&owner_futex, 300, ZX_HANDLE_INVALID, ZX_TIME_INFINITE);
  });

  WaitFor([&]() { return owner_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for owner thread\n"); });

  for (auto& w : waiters) {
    w.thread = std::thread([&]() {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &w.handle));
      w.ready.store(true, std::memory_order_release);
      w.status.store(zx_futex_wait(&wake_futex, 100, ZX_HANDLE_INVALID, ZX_TIME_INFINITE),
                     std::memory_order_release);
      w.woke.store(true, std::memory_order_release);
    });
    WaitFor([&]() { return w.ready.load(std::memory_order_acquire); },
            []() { printf("waiting for waiter thread to start\n"); });
    ASSERT_NO_FATAL_FAILURE(WaitForKernelState(w.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));
  }

  const zx_handle_t raw_owner_handle = caller_owner_handle.get();
  caller = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_handle));
    caller_ready.store(true, std::memory_order_release);
    caller_status.store(
        zx_futex_swap(&wake_futex, &wait_futex, 200, raw_owner_handle, ZX_TIME_INFINITE),
        std::memory_order_release);
    caller_done.store(true, std::memory_order_release);
  });

  WaitFor([&]() { return caller_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for caller thread to start\n"); });
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  WaitFor(
      [&]() {
        return (waiters[0].woke.load(std::memory_order_acquire) ||
                waiters[1].woke.load(std::memory_order_acquire));
      },
      []() { printf("waiting for first waiter to wake\n"); });

  const bool w0_woke = waiters[0].woke.load(std::memory_order_acquire);
  const bool w1_woke = waiters[1].woke.load(std::memory_order_acquire);
  EXPECT_TRUE(w0_woke ^ w1_woke);

  const auto& remaining_waiter = w0_woke ? waiters[1] : waiters[0];
  EXPECT_FALSE(remaining_waiter.woke.load(std::memory_order_acquire));
  ASSERT_NO_FATAL_FAILURE(
      WaitForKernelState(remaining_waiter.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Suspend the caller while blocked in `zx_futex_swap`, close `new_futex_owner`, then resume.
  zx::suspend_token suspend_token;
  ASSERT_OK(caller_handle.suspend(&suspend_token));
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_SUSPENDED));
  caller_owner_handle.reset();
  suspend_token.reset();

  WaitFor([&]() { return caller_done.load(std::memory_order_acquire); },
          []() { printf("waiting for caller to fail resumed zx_futex_wait\n"); });
  EXPECT_EQ(caller_status.load(std::memory_order_acquire), ZX_ERR_BAD_HANDLE);

  // Verify the remaining waiter on `wake_futex` was not woken a second time.
  EXPECT_FALSE(remaining_waiter.woke.load(std::memory_order_acquire));
  ASSERT_NO_FATAL_FAILURE(
      WaitForKernelState(remaining_waiter.handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  ASSERT_OK(zx_futex_wake(&wake_futex, 1));
  WaitFor([&]() { return remaining_waiter.woke.load(std::memory_order_acquire); },
          []() { printf("waiting for remaining waiter thread to finish\n"); });
  EXPECT_OK(remaining_waiter.status.load(std::memory_order_acquire));
}

// Suspending a thread while it is blocked in `soft_fault` reading a user-pager-backed `*wait_ptr`
// (before the wake on `wake_ptr` has committed) returns `ZX_ERR_INTERNAL_INTR_SWAP_RESTART` (-503)
// to the vDSO wrapper, which restarts the full `zx_futex_swap` on resume so `wake_ptr` is woken
// once after the page is supplied.
TEST(FutexTest, FutexSwapPreWakeSoftFaultSuspendRestarts) {
  NEEDS_NEXT_SKIP(zx_futex_swap);
  const size_t page_size = zx_system_get_page_size();

  zx::pager pager;
  ASSERT_OK(zx::pager::create(0, &pager));
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));
  zx::vmo paged_vmo;
  constexpr uint64_t kPagerKey = 0x57a9u;
  ASSERT_OK(pager.create_vmo(0, port, kPagerKey, page_size, &paged_vmo));

  zx_vaddr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, paged_vmo, 0,
                                       page_size, &mapped_addr));
  auto unmap_paged =
      fit::defer([&]() { (void)zx::vmar::root_self()->unmap(mapped_addr, page_size); });
  auto* paged_wait_futex = reinterpret_cast<zx_futex_t*>(mapped_addr);

  zx_futex_t wake_futex = 100;
  TestThread waiter;

  zx::thread caller_handle;
  std::atomic<bool> caller_ready{false};
  std::atomic<bool> caller_done{false};
  std::atomic<zx_status_t> caller_status{ZX_ERR_INTERNAL};
  std::thread caller;

  auto join_threads = fit::defer([&] {
    if (caller.joinable()) {
      caller.join();
    }
    waiter.Shutdown();
  });
  auto cleanup = fit::defer([&] {
    (void)pager.detach_vmo(paged_vmo);
    __atomic_store_n(&wake_futex, 0, __ATOMIC_RELEASE);
    (void)zx_futex_wake(&wake_futex, kThreadWakeAllCount);
    (void)zx_futex_wake(paged_wait_futex, kThreadWakeAllCount);
  });

  ASSERT_NO_FATAL_FAILURE(waiter.Start(&wake_futex, zx::duration::infinite(), zx_thread_self()));
  zx_koid_t owner_koid = ZX_KOID_INVALID;
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_NE(owner_koid, ZX_KOID_INVALID);

  caller = std::thread([&] {
    ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &caller_handle));
    caller_ready.store(true, std::memory_order_release);
    caller_status.store(
        zx_futex_swap(&wake_futex, paged_wait_futex, 42, ZX_HANDLE_INVALID, ZX_TIME_INFINITE),
        std::memory_order_release);
    caller_done.store(true, std::memory_order_release);
  });

  WaitFor([&]() { return caller_ready.load(std::memory_order_acquire); },
          []() { printf("waiting for caller thread to start\n"); });

  // Wait for the caller's read of `*paged_wait_futex` to trigger a pager read request inside
  // `soft_fault` before the wake on `wake_futex` has occurred.
  zx_port_packet_t pkt{};
  ASSERT_OK(port.wait(zx::time::infinite(), &pkt));
  ASSERT_EQ(pkt.type, ZX_PKT_TYPE_PAGE_REQUEST);
  ASSERT_EQ(pkt.key, kPagerKey);
  ASSERT_EQ(pkt.page_request.command, ZX_PAGER_VMO_READ);

  // Verify the wake on `wake_futex` has NOT happened yet.
  ASSERT_NO_FATAL_FAILURE(waiter.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter.HasWaitReturned());
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_NE(owner_koid, ZX_KOID_INVALID);

  // Suspend the caller while blocked in `soft_fault`: this interrupts `soft_fault` with
  // `ZX_ERR_INTERNAL_INTR_RETRY`, which `futex_swap` translates to
  // `ZX_ERR_INTERNAL_INTR_SWAP_RESTART` (-503).
  zx::suspend_token suspend_token;
  ASSERT_OK(caller_handle.suspend(&suspend_token));
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_SUSPENDED));

  // Still no wake while suspended before the wake committed.
  ASSERT_NO_FATAL_FAILURE(waiter.CheckIsBlockedOnFutex());
  EXPECT_FALSE(waiter.HasWaitReturned());

  // Supply the page containing `42`, then resume the caller. The vDSO wrapper restarts the full
  // swap, which now wakes `waiter` on `wake_futex` and blocks `caller` on `paged_wait_futex`.
  zx::vmo aux_vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &aux_vmo));
  const zx_futex_t initial_val = 42;
  ASSERT_OK(aux_vmo.write(&initial_val, 0, sizeof(initial_val)));
  ASSERT_OK(pager.supply_pages(paged_vmo, 0, page_size, aux_vmo, 0));

  suspend_token.reset();

  ASSERT_NO_FATAL_FAILURE(waiter.WaitUntilWoken());
  EXPECT_OK(waiter.wait_result());
  ASSERT_OK(zx_futex_get_owner(&wake_futex, &owner_koid));
  EXPECT_EQ(owner_koid, ZX_KOID_INVALID);
  ASSERT_NO_FATAL_FAILURE(WaitForKernelState(caller_handle, ZX_THREAD_STATE_BLOCKED_FUTEX));

  // Wake the caller and clean up.
  ASSERT_OK(zx_futex_wake(paged_wait_futex, 1));
  WaitFor([&]() { return caller_done.load(std::memory_order_acquire); },
          []() { printf("waiting for caller to finish\n"); });
  EXPECT_OK(caller_status.load(std::memory_order_acquire));

  caller.join();
  waiter.Shutdown();
  cleanup.cancel();
  join_threads.cancel();
}

}  // namespace
}  // namespace futex
