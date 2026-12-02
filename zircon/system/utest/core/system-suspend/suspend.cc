// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <inttypes.h>
#include <lib/core-test-utils.h>
#include <lib/fit/defer.h>
#include <lib/standalone-test/standalone.h>
#include <lib/sync/completion.h>
#include <lib/zx/clock.h>
#include <lib/zx/event.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/port.h>
#include <lib/zx/profile.h>
#include <lib/zx/resource.h>
#include <lib/zx/result.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <lib/zx/timer.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/port.h>
#include <zircon/syscalls/profile.h>
#include <zircon/syscalls/resource.h>
#include <zircon/syscalls/system.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <condition_variable>
#include <iostream>
#include <mutex>
#include <optional>
#include <random>
#include <string_view>
#include <thread>
#include <vector>

#include <zxtest/zxtest.h>

#include "../needs-next.h"

NEEDS_NEXT_SYSCALL(zx_system_suspend_enter);
NEEDS_NEXT_SYSCALL(zx_debug_suspend);
NEEDS_NEXT_SYSCALL(zx_debug_resume);

namespace {

zx::result<zx::resource> GetSystemCpuResource() {
  zx::resource system_cpu_resource;
  const zx_status_t status =
      zx::resource::create(*standalone::GetSystemResource(), ZX_RSRC_KIND_SYSTEM,
                           ZX_RSRC_SYSTEM_CPU_BASE, 1, nullptr, 0, &system_cpu_resource);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(system_cpu_resource));
}

class Random {
 public:
  Random() = default;

  zx::duration GetUniform(zx::duration min, zx::duration max) {
    std::uniform_int_distribution<zx_duration_t> distribution{min.get(), max.get()};
    return zx::duration{distribution(generator_)};
  }

 private:
  std::mt19937_64 generator_{std::random_device{}()};
};

TEST(SystemSuspend, ResourceValidation) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  // Confirm that calls to suspend_enter succeed when we pass the proper resource.  We are not
  // actually going to suspend here, as our deadline is INFINITE_PAST, but if we bothered to request
  // a wake-source report and check its results, we'd see that the system-wide deadline wake source
  // had fired and prevented our suspend.  We'll confirm this during the TimeoutIsPast tests.
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), ZX_TIME_INFINITE_PAST, 0, nullptr,
                                    nullptr, 0, nullptr));

  // Try to pass a handle to an event as our resource, instead of the actual resource token.  Our
  // call should fail and the error should be WRONG_TYPE.
  EXPECT_EQ(ZX_ERR_WRONG_TYPE, zx_system_suspend_enter(event.get(), ZX_TIME_INFINITE_PAST, 0,
                                                       nullptr, nullptr, 0, nullptr));

  // TODO(eieio): This syscall uses standard resource validation. Do we need to cover all cases in
  // this test?
}

TEST(SystemSuspend, TimeoutIsPast) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  zx_wake_source_report_header_t hdr;
  std::array<zx_wake_source_report_entry_t, 4> entries;
  uint32_t actual_entries;

  auto ResetReport = [&]() {
    ::memset(&hdr, 0, sizeof(hdr));
    for (zx_wake_source_report_entry_t& entry : entries) {
      ::memset(&entry, 0, sizeof(entry));
    }
    actual_entries = 0;
  };

  auto VerifyTimeout = [&]() {
    ASSERT_LE(actual_entries, entries.size());

    bool found_timeout = false;
    for (uint32_t i = 0; i < actual_entries; ++i) {
      if (entries[i].koid == ZX_KOID_KERNEL) {
        found_timeout = true;
        break;
      }
    }

    EXPECT_TRUE(found_timeout);
  };

  const zx::time_boot almost_now = zx::clock::get_boot() - zx::nsec(1);
  ResetReport();
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), almost_now.get(), 0, &hdr,
                                    entries.data(), entries.size(), &actual_entries));
  VerifyTimeout();

  ResetReport();
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), ZX_TIME_INFINITE_PAST, 0, &hdr,
                                    entries.data(), entries.size(), &actual_entries));
  VerifyTimeout();

  ResetReport();
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), 0, 0, &hdr, entries.data(),
                                    entries.size(), &actual_entries));
  VerifyTimeout();
}

// ZX_SYSTEM_SUSPEND_OPTION_DEEP is a request, not a requirement, so it must be accepted (on its
// own) even on systems which do not support deep suspend.
TEST(SystemSuspend, DeepOption) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  // With a deadline in the past, the call should behave just as it does without the option.
  zx_wake_source_report_header_t hdr{};
  std::array<zx_wake_source_report_entry_t, 4> entries{};
  uint32_t actual_entries = 0;
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), ZX_TIME_INFINITE_PAST,
                                    ZX_SYSTEM_SUSPEND_OPTION_DEEP, &hdr, entries.data(),
                                    entries.size(), &actual_entries));
  ASSERT_LE(actual_entries, entries.size());
  bool found_timeout = false;
  for (uint32_t i = 0; i < actual_entries; ++i) {
    if (entries[i].koid == ZX_KOID_KERNEL) {
      found_timeout = true;
      break;
    }
  }
  EXPECT_TRUE(found_timeout);
}

TEST(SystemSuspend, SuspendAndResumeByTimer) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  // Avoid flakes due to VM pauses by using increasing resume durations until timeouts do not occur.
  zx::time_boot resume_at;
  zx_status_t suspend_status;
  zx::duration suspend_duration = zx::sec(1);
  do {
    resume_at = zx::clock::get_boot() + suspend_duration;
    suspend_status = zx_system_suspend_enter(resource_result->get(), resume_at.get(), 0, nullptr,
                                             nullptr, 0, nullptr);
    suspend_duration *= 2;
  } while (suspend_status == ZX_ERR_TIMED_OUT);

  EXPECT_OK(suspend_status);
  EXPECT_GT(zx::clock::get_boot(), resume_at);
}

// Returns the set of online CPUs, as reported by ZX_INFO_CPU_STATS.
zx::result<std::vector<uint32_t>> GetOnlineCpus() {
  zx::resource info_resource;
  zx_status_t status =
      zx::resource::create(*standalone::GetSystemResource(), ZX_RSRC_KIND_SYSTEM,
                           ZX_RSRC_SYSTEM_INFO_BASE, 1, nullptr, 0, &info_resource);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  std::vector<zx_info_cpu_stats_t> stats(ZX_CPU_SET_MAX_CPUS);
  size_t actual = 0;
  status = info_resource.get_info(ZX_INFO_CPU_STATS, stats.data(),
                                  stats.size() * sizeof(zx_info_cpu_stats_t), &actual, nullptr);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  std::vector<uint32_t> online;
  for (size_t i = 0; i < actual; ++i) {
    if (stats[i].flags & ZX_INFO_CPU_STATS_FLAG_ONLINE) {
      online.push_back(stats[i].cpu_number);
    }
  }
  return zx::ok(std::move(online));
}

// Like SuspendAndResumeByTimer, but requests deep suspend, with the debug serial port suspended
// (if supported) as usermode does before a deep suspend in production.  On systems which do not
// support deep suspend, this behaves just like SuspendAndResumeByTimer.  Deep suspend temporarily
// takes the non-boot CPUs offline, so also verify that every CPU which was online beforehand is
// online afterwards.
TEST(SystemSuspend, DeepSuspendAndResumeByTimer) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  NEEDS_NEXT_SKIP(zx_debug_suspend);
  NEEDS_NEXT_SKIP(zx_debug_resume);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  const zx::result online_before = GetOnlineCpus();
  ASSERT_OK(online_before.status_value());

  zx::resource debug_resource;
  ASSERT_OK(zx::resource::create(*standalone::GetSystemResource(), ZX_RSRC_KIND_SYSTEM,
                                 ZX_RSRC_SYSTEM_DEBUG_BASE, 1, nullptr, 0, &debug_resource));
  const zx_status_t debug_suspend_status = zx_debug_suspend(debug_resource.get());
  if (debug_suspend_status != ZX_ERR_NOT_SUPPORTED) {
    ASSERT_OK(debug_suspend_status);
  }
  auto debug_resume = fit::defer([&]() {
    if (debug_suspend_status == ZX_OK) {
      EXPECT_OK(zx_debug_resume(debug_resource.get()));
    }
  });

  const zx::time_boot resume_at = zx::clock::get_boot() + zx::sec(1);
  EXPECT_OK(zx_system_suspend_enter(resource_result->get(), resume_at.get(),
                                    ZX_SYSTEM_SUSPEND_OPTION_DEEP, nullptr, nullptr, 0, nullptr));
  EXPECT_GT(zx::clock::get_boot(), resume_at);

  debug_resume.call();

  // The CPUs are back online by the time zx_system_suspend_enter returns, but allow a little time
  // for the reported state to catch up.
  const zx::time deadline = zx::deadline_after(zx::sec(10));
  zx::result online_after = GetOnlineCpus();
  while (online_after.is_ok() && online_after.value() != online_before.value() &&
         zx::clock::get_monotonic() < deadline) {
    zx_nanosleep(zx_deadline_after(ZX_MSEC(1)));
    online_after = GetOnlineCpus();
  }
  ASSERT_OK(online_after.status_value());
  EXPECT_EQ(online_before.value(), online_after.value());
}

TEST(SystemSuspend, ConcurrentSuspend) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  const size_t num_threads = 4;
  const size_t suspend_tries_per_thread = 10;

  std::mutex lock;
  std::condition_variable initialized_condition;
  std::condition_variable start_condition;
  size_t initialized_count = 0;
  bool start_flag = 0;

  const auto suspend_tester = [&](const size_t id) {
    std::cout << "Suspend tester " << id << " starting up...\n";
    {
      std::unique_lock<std::mutex> guard{lock};
      initialized_count++;
      initialized_condition.notify_one();
      start_condition.wait(guard, [&] { return start_flag; });
    }

    Random random;

    for (size_t i = 0; i < suspend_tries_per_thread; i++) {
      // Vary the suspend duration so that some attempts are likely to succeed and some are likely
      // to abort due to reaching the resume time before suspend completes.
      const zx::duration suspend_duration = random.GetUniform(zx::msec(10), zx::sec(1));

      std::cout << "Suspend tester " << id << " attempt " << i << "...\n";
      const zx::time_boot resume_at = zx::clock::get_boot() + suspend_duration;
      const zx_status_t suspend_status = zx_system_suspend_enter(
          resource_result->get(), resume_at.get(), 0, nullptr, nullptr, 0, nullptr);
      EXPECT_TRUE(suspend_status == ZX_OK || suspend_status == ZX_ERR_TIMED_OUT);
      std::cout << "Suspend tester " << id << " attempt " << i
                << ": status=" << zx_status_get_string(suspend_status) << "\n";
    }
  };

  std::vector<std::thread> threads;
  threads.reserve(num_threads);
  for (size_t i = 0; i < num_threads; i++) {
    threads.emplace_back(suspend_tester, i);
  }

  {
    std::unique_lock<std::mutex> guard{lock};
    std::cout << "Waiting for suspend test threads to start...\n";
    initialized_condition.wait(guard, [&] { return initialized_count == num_threads; });
    start_flag = true;
  }
  start_condition.notify_all();

  for (std::thread& thread : threads) {
    thread.join();
  }
}

// This is a regression test for https://fxbug.dev/368687980
TEST(SystemSuspend, FailureToEnterSuspendRegressionTest) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  std::atomic<bool> stop = false;
  sync_completion_t started{};

  // Set up a thread who just spins.  This is the thread which (with the
  // original bug in place) will prevent the scheduler from properly choosing
  // the idle-power thread when secondary CPUs have been asked to suspend.
  std::thread t1([&]() {
    sync_completion_signal(&started);
    while (!stop.load()) {
      // spin until the test ends.
    }
  });

  // No matter what happens, make sure we clean up our spinning thread as we exit.
  auto cleanup = fit::defer([&]() {
    stop.store(true);
    t1.join();
  });

  // Wait until our spinning thread has started.
  sync_completion_wait(&started, ZX_TIME_INFINITE);

  for (int i = 0; i < 5; i++) {
    const zx_instant_boot_t deadline = zx_clock_get_boot() + ZX_MSEC(100);
    const zx_status_t suspend_result =
        zx_system_suspend_enter(resource_result->get(), deadline, ZX_SYSTEM_SUSPEND_OPTION_DISCARD,
                                nullptr, nullptr, 0, nullptr);

    // Note; if/when this test fails, it will not return an explicit error code.
    // Instead, it will time out attempting to transition secondary CPUs into
    // their suspended state and report a KERNEL OOPS.  We rely on the tefmo
    // checker seeing this OOPS in the log and declaring the test to have been a
    // failure as a result.
    ASSERT_EQ(ZX_OK, suspend_result);
  }
}

// This is a regression test for https://fxbug.dev/511517231
TEST(SystemSuspend, VirtualWakeEventRacingWithSuspendOpPanicRepro) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  // Create a virtual wake-vector interrupt, and a port, then bind the two
  // together.  Using a port makes it much easier to explicitly acknowledge the
  // interrupt when setting up the sequences of races to follow.
  zx::interrupt irq;
  constexpr uint32_t options = ZX_INTERRUPT_VIRTUAL | ZX_INTERRUPT_WAKE_VECTOR;
  ASSERT_OK(zx::interrupt::create(*standalone::GetIrqResource(), 0, options, &irq));

  zx::port port;
  constexpr uint32_t port_options = ZX_PORT_BIND_TO_INTERRUPT;
  ASSERT_OK(zx::port::create(port_options, &port));
  ASSERT_OK(irq.bind(port, 0, ZX_INTERRUPT_BIND));

  enum class State {
    Initial = 0,
    Go,
    Triggered,
    DoReset,
    TriggerThreadReady,
    Shutdown,
  };
  std::atomic<State> state{State::Initial};

  enum class WaitResult { Ok, StopTest };
  auto WaitState = [&state](State expected) -> WaitResult {
    while (true) {
      const State observed = state.load();
      if (observed == State::Shutdown) {
        return WaitResult::StopTest;
      }

      if (observed == expected) {
        return WaitResult::Ok;
      }
    }
  };

  std::thread t1([&]() {
    while (true) {
      // Let the coordinator know we are ready to start another cycle, then wait
      // for them to tell us to Go.
      state.store(State::TriggerThreadReady);
      if (WaitState(State::Go) == WaitResult::StopTest) {
        break;
      }
      irq.trigger(0, zx::clock::get_monotonic());

      // Let the coordinator know that we have triggered the interrupt, and we
      // are ready to reset and start again.
      state.store(State::Triggered);
      if (WaitState(State::DoReset) == WaitResult::StopTest) {
        break;
      }

      // Perform the actual reset (reading our packet and acking our interrupt),
      // then start a new cycle.
      zx_port_packet_t irq_packet;
      port.wait(zx::time::infinite(), &irq_packet);
      irq.ack();
    }
  });

  for (int i = 0; i < 10; i++) {
    // Wait for the trigger thread to be ready, then tell it to Go and start the
    // race by calling suspend.
    WaitState(State::TriggerThreadReady);
    const zx_instant_boot_t deadline = zx_clock_get_boot() + ZX_MSEC(10);
    state.store(State::Go);
    zx_system_suspend_enter(resource_result->get(), deadline, ZX_SYSTEM_SUSPEND_OPTION_DISCARD,
                            nullptr, nullptr, 0, nullptr);

    // Wait until we know that the interrupt was triggered, then tell the
    // trigger thread that we are ready to start the next cycle.
    WaitState(State::Triggered);
    state.store(State::DoReset);
  }

  // Make sure that the trigger thread is parked and waiting for the race to
  // start before telling it to shutdown.
  WaitState(State::TriggerThreadReady);
  state.store(State::Shutdown);
  t1.join();
}

// This is a regression test for https://fxbug.dev/565076299
//
// The kernel used to leave the global "suspended" flag set until all non-boot CPUs had been
// resumed, but reset the boot CPU from Wakeup to Active before resuming them. If the wake event
// that resumed the system was acknowledged and re-triggered while the non-boot CPUs were still
// resuming, the kernel would attempt to wake the boot CPU a second time, moving it from Active back
// to Wakeup and leaving it stuck in Wakeup after the suspend operation returned. The next suspend
// attempt would then fail to suspend the boot CPU and return immediately without suspending.
//
// This test drives that sequence by releasing a thread pinned to the boot CPU at the resume time
// (using a boot timeline timer that fires as soon as the boot CPU resumes), which then rapidly
// triggers and acknowledges a virtual wake vector interrupt while the non-boot CPUs are resuming. A
// suspend operation that returns before its resume time, without any pending wake events,
// indicates that the kernel failed to suspend the boot CPU.
TEST(SystemSuspend, WakeEventRetriggeredDuringResumeRegressionTest) {
  NEEDS_NEXT_SKIP(zx_system_suspend_enter);
  if (std::optional<std::string_view> skip = core_test_utils::SkipSuspendOnIris(); skip) {
    ZXTEST_SKIP(*skip);
  }

  const zx::result resource_result = GetSystemCpuResource();
  ASSERT_OK(resource_result.status_value());

  // Create a profile that pins a thread to the boot CPU (CPU 0).
  zx::resource profile_resource;
  ASSERT_OK(zx::resource::create(*standalone::GetSystemResource(), ZX_RSRC_KIND_SYSTEM,
                                 ZX_RSRC_SYSTEM_PROFILE_BASE, 1, nullptr, 0, &profile_resource));
  zx::profile boot_cpu_affinity_profile;
  {
    const zx_profile_info_t profile_info = {
        .flags = ZX_PROFILE_INFO_FLAG_CPU_MASK,
        .cpu_affinity_mask = {.mask = {uint64_t{1} << 0}},
    };
    ASSERT_OK(zx::profile::create(profile_resource, 0u, &profile_info, &boot_cpu_affinity_profile));
  }

  // Create a virtual wake-vector interrupt bound to a port so that it can be triggered and
  // acknowledged explicitly.
  zx::interrupt irq;
  constexpr uint32_t options = ZX_INTERRUPT_VIRTUAL | ZX_INTERRUPT_WAKE_VECTOR;
  ASSERT_OK(zx::interrupt::create(*standalone::GetIrqResource(), 0, options, &irq));

  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(irq.bind(port, 0, ZX_INTERRUPT_BIND));

  // A boot timeline timer used to release the trigger thread when the system resumes.
  zx::timer boot_timer;
  ASSERT_OK(zx::timer::create(0, ZX_CLOCK_BOOT, &boot_timer));

  constexpr int kIterations = 10;
  constexpr int kTriggersPerIteration = 1000;
  constexpr zx::duration kSuspendDuration = zx::msec(100);

  for (int i = 0; i <= kIterations; i++) {
    const zx::time_boot resume_at = zx::clock::get_boot() + kSuspendDuration;

    // The final iteration performs a plain suspend to verify that the boot CPU was not left in a
    // bad state by the previous iteration.
    const bool run_trigger_thread = i < kIterations;

    // zxtest ASSERTs must not be used outside of the main test thread, so the trigger thread
    // records the first failure here, and it is checked after the thread is joined.
    zx_status_t trigger_thread_status = ZX_OK;
    sync_completion_t timer_armed;

    std::thread trigger_thread;
    if (run_trigger_thread) {
      trigger_thread = std::thread([&] {
        auto signal_armed = fit::defer([&] { sync_completion_signal(&timer_armed); });

        // Pin this thread to the boot CPU before arming the timer, so that the timer is queued on
        // the boot CPU and fires as soon as the boot CPU resumes, before the non-boot CPUs have
        // been resumed.
        if (zx_status_t status = zx::thread::self()->set_profile(boot_cpu_affinity_profile, 0u);
            status != ZX_OK) {
          trigger_thread_status = status;
          return;
        }
        if (zx_status_t status = boot_timer.set(resume_at, zx::duration(0)); status != ZX_OK) {
          trigger_thread_status = status;
          return;
        }
        signal_armed.call();

        if (zx_status_t status =
                boot_timer.wait_one(ZX_TIMER_SIGNALED, zx::time::infinite(), nullptr);
            status != ZX_OK) {
          trigger_thread_status = status;
          return;
        }

        for (int j = 0; j < kTriggersPerIteration; j++) {
          // The interrupt was created without ZX_INTERRUPT_TIMESTAMP_MONO, so it uses the boot
          // timeline.
          if (zx_status_t status = irq.trigger(0, zx::clock::get_boot()); status != ZX_OK) {
            trigger_thread_status = status;
            return;
          }
          zx_port_packet_t irq_packet;
          if (zx_status_t status = port.wait(zx::time::infinite(), &irq_packet); status != ZX_OK) {
            trigger_thread_status = status;
            return;
          }
          if (zx_status_t status = irq.ack(); status != ZX_OK) {
            trigger_thread_status = status;
            return;
          }
        }
      });
    }

    // Make sure the trigger thread is joined no matter how this iteration exits.
    auto join_trigger_thread = fit::defer([&] {
      if (trigger_thread.joinable()) {
        trigger_thread.join();
      }
    });

    // Wait for the trigger thread to arm the timer (or fail) before suspending.
    if (run_trigger_thread) {
      sync_completion_wait(&timer_armed, ZX_TIME_INFINITE);
    }

    const zx_status_t suspend_status =
        zx_system_suspend_enter(resource_result->get(), resume_at.get(),
                                ZX_SYSTEM_SUSPEND_OPTION_DISCARD, nullptr, nullptr, 0, nullptr);
    const zx::time_boot returned_at = zx::clock::get_boot();

    join_trigger_thread.call();
    ASSERT_OK(trigger_thread_status, "iteration %d", i);

    EXPECT_OK(suspend_status, "iteration %d", i);

    // There are no pending wake events when the suspend operation starts (the trigger thread
    // acknowledges every wake event before the next iteration), so the suspend operation must not
    // return before the resume time. Returning early means the kernel failed to suspend the boot
    // CPU because the previous iteration left it in the wrong state.
    EXPECT_GE(returned_at.get(), resume_at.get(),
              "iteration %d: suspend returned %" PRId64 "ns before the resume time", i,
              resume_at.get() - returned_at.get());
  }
}

}  // anonymous namespace
