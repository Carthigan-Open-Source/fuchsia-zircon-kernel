// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_SYSTEM_UTEST_CORE_PAGER_TEST_THREAD_H_
#define ZIRCON_SYSTEM_UTEST_CORE_PAGER_TEST_THREAD_H_

#include <lib/fit/function.h>
#include <lib/zx/thread.h>

#include <concepts>
#include <cstdint>
#include <memory>
#include <type_traits>
#include <utility>

namespace pager_tests {

// Class which executes the specified function on a test thread.  It is
// default-constructible and movable, but the only valid uses on a
// default-constructed object are move-assignment and Started().
class TestThread {
 public:
  TestThread();
  TestThread(TestThread&&) noexcept;
  TestThread& operator=(TestThread&&) noexcept;

  explicit TestThread(std::invocable<> auto&& fn)
    requires(std::is_void_v<std::invoke_result_t<std::decay_t<decltype(fn)>>>)
      : TestThread([fn = std::forward<decltype(fn)>(fn)] mutable -> bool {
          std::move(fn)();
          return true;
        }) {}

  explicit TestThread(fit::function<bool()> fn);

  ~TestThread();

  // Returns false only if default-constructed.
  bool Started() const { return thread_ != nullptr; }

  // Block until the test thread successfully terminates.
  bool Wait();

  // Block until the test thread terminates with a validation error.
  bool WaitForFailure();

  // Block until the test thread crashes due to an access to |crash_addr|. The exception report's
  // |synth_code| field should be set to |error_status|.
  bool WaitForCrash(uintptr_t crash_addr, zx_status_t error_status);

  // Block until the test thread crashes for any reason.
  bool WaitForAnyCrash();

  // Block until the test thread is blocked against a pager.
  // NOTE: It is only valid to call this in an environment where there is no interference from an
  // external pager. More specifically, if the test is meant to be run as a component, the caller
  // cannot rely on a true return value since the thread might be blocked against a system pager.
  bool WaitForBlocked();

  // Wait until the thread suspends.
  bool WaitForSuspend();

  // Issue a suspend without waiting for it to complete.
  void Suspend();

  // Issue a suspend and wait until the thread successfully suspends.
  void SuspendSync();

  // Resume after Suspend() or SuspendSync().
  void Resume();

  // Wait (poll) for the thread to be blocked on a user pager.  This fails if
  // the thread dies or is suspended, so it must not be used while some other
  // party might resume a suspended thread.
  static bool WaitForBlockedOnPager(zx::unowned_thread thread);

 private:
  class Thread;

  bool ExpectStarted() const;

  std::unique_ptr<Thread> thread_;
};

}  // namespace pager_tests

#endif  // ZIRCON_SYSTEM_UTEST_CORE_PAGER_TEST_THREAD_H_
