// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "test_thread.h"

#include <lib/captive-thread/captive-thread.h>
#include <lib/captive-thread/registers.h>
#include <lib/zx/time.h>
#include <zircon/status.h>
#include <zircon/syscalls/exception.h>

#include <bit>
#include <optional>
#include <sstream>
#include <string>

#include <zxtest/zxtest.h>

namespace pager_tests {
namespace {

struct ExpectedPageFault {
  constexpr bool operator==(const ExpectedPageFault&) const = default;

  uintptr_t fault_address;
  zx_status_t fault_error;
};

constexpr zx::duration kPollTime = zx::usec(100);

std::optional<zx_thread_state_t> ThreadState(zx::unowned_thread thread) {
  zx_info_thread_t info;
  if (thread->get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr) == ZX_OK) {
    return info.state;
  }
  return std::nullopt;
}

zx_koid_t ThreadKoid(const captive_thread::CaptiveThread& thread) {
  zx::result result = thread.GetThreadKoid();
  EXPECT_OK(result.status_value()) << "cannot get thread KOID!";
  return result.is_ok() ? result.value() : ZX_KOID_INVALID;
}

// Describe the thread's state, including its exception if it's in one.
std::string ThreadDetails(captive_thread::CaptiveThread& thread) {
  std::ostringstream os;
  os << "thread " << ThreadKoid(thread) << ' ';
  PrintTo(thread, &os);
  if (std::optional report = thread.ExceptionReport()) {
    os << std::hex << " fault address 0x" << captive_thread::FaultAddress(*report) << " synth_code "
       << zx_status_get_string(std::bit_cast<zx_status_t>(report->context.synth_code));
    if (zx::result regs = thread.Registers(); regs.is_ok()) {
      os << " PC 0x" << captive_thread::SpecialRegisters(*regs).pc();
    }
  }
  return std::move(os).str();
}

}  // namespace

class TestThread::Thread {
 public:
  explicit Thread(fit::function<bool()> fn)
      : thread_{[this, fn = std::move(fn)] { result_ = fn(); }} {}

  captive_thread::CaptiveThread& thread() { return thread_; }

  bool WaitForExit(bool expected_result) {
    zx::result wait = thread_.WaitForException();
    EXPECT_OK(wait.status_value()) << "test thread went awry";
    if (wait.is_error()) {
      return false;
    }
    EXPECT_FALSE(thread_.InException()) << ThreadDetails(thread_);
    if (thread_.InException()) {
      return false;
    }
    EXPECT_FALSE(thread_.IsStopped()) << ThreadDetails(thread_);
    if (thread_.IsStopped()) {
      return false;
    }
    // The thread has really exited, so result_ is stable now.
    EXPECT_TRUE(result_.has_value()) << ThreadDetails(thread_) << " exited without a result";
    if (!result_) {
      return false;
    }
    EXPECT_EQ(*result_, expected_result) << ThreadDetails(thread_);
    return *result_ == expected_result;
  }

  bool WaitForSuspend() {
    EXPECT_TRUE(thread_.InSuspend());
    if (!thread_.InSuspend()) {
      return false;
    }
    zx::result wait = thread_.WaitForStop();
    EXPECT_OK(wait.status_value()) << "test thread went awry";
    if (wait.is_error()) {
      return false;
    }
    EXPECT_FALSE(thread_.InException()) << ThreadDetails(thread_);
    if (thread_.InException()) {
      return false;
    }
    // WaitForStop() also returns when the thread dies instead.
    std::optional state = ThreadState(thread_.thread_handle());
    EXPECT_EQ(state, ZX_THREAD_STATE_SUSPENDED) << ThreadDetails(thread_);
    return state == ZX_THREAD_STATE_SUSPENDED;
  }

  bool WaitForException(std::optional<ExpectedPageFault> match) {
    zx::result wait = thread_.WaitForException();
    EXPECT_OK(wait.status_value()) << "test thread went awry";
    if (wait.is_error()) {
      return false;
    }
    std::optional exception = thread_.ExceptionReport();
    EXPECT_TRUE(exception) << ThreadDetails(thread_) << " did not fault";
    if (!exception) {
      return false;
    }
    if (!match) {
      return true;
    }
    EXPECT_EQ(exception->header.type, ZX_EXCP_FATAL_PAGE_FAULT) << ThreadDetails(thread_);
    if (exception->header.type != ZX_EXCP_FATAL_PAGE_FAULT) {
      return false;
    }
    const ExpectedPageFault fault = {
        .fault_address = captive_thread::FaultAddress(*exception),
        .fault_error = std::bit_cast<zx_status_t>(exception->context.synth_code),
    };
    EXPECT_EQ(fault.fault_address, match->fault_address) << ThreadDetails(thread_);
    EXPECT_STATUS(fault.fault_error, match->fault_error) << ThreadDetails(thread_);
    return fault == match;
  }

  bool WaitForBlockedOnPager() {
    while (true) {
      std::optional state = ThreadState(thread_.thread_handle());
      if (state == ZX_THREAD_STATE_BLOCKED_PAGER) {
        return true;
      }
      // If this thread is suspended and stays that way until Resume(), it can
      // never block on the pager.  The state can lag Resume() a little, so a
      // thread no longer held by Suspend() might still report SUSPENDED.
      if (state == ZX_THREAD_STATE_SUSPENDED && thread_.InSuspend()) {
        ADD_FAILURE() << ThreadDetails(thread_) << " is suspended, not blocked on the pager";
        return false;
      }
      zx::result wait = thread_.WaitForException(zx::deadline_after(kPollTime));
      if (wait.status_value() == ZX_ERR_TIMED_OUT) {
        continue;
      }
      EXPECT_OK(wait.status_value()) << "test thread went awry";
      if (wait.is_ok()) {
        // Either it hit an exception or it exited before ever blocking.
        ADD_FAILURE() << ThreadDetails(thread_) << " never blocked on the pager";
      }
      return false;
    }
  }

 private:
  // This must be declared before thread_ so it's initialized before the
  // thread can start running and write it, and destroyed after the thread is
  // joined.
  std::optional<bool> result_;
  captive_thread::CaptiveThread thread_;
};

TestThread::TestThread() = default;
TestThread::TestThread(TestThread&&) noexcept = default;
TestThread& TestThread::operator=(TestThread&&) noexcept = default;
TestThread::~TestThread() = default;

TestThread::TestThread(fit::function<bool()> fn) : thread_{new Thread{std::move(fn)}} {}

bool TestThread::ExpectStarted() const {
  EXPECT_TRUE(Started());
  return Started();
}

bool TestThread::Wait() { return ExpectStarted() && thread_->WaitForExit(true); }

bool TestThread::WaitForFailure() { return ExpectStarted() && thread_->WaitForExit(false); }

bool TestThread::WaitForCrash(uintptr_t crash_addr, zx_status_t error_status) {
  return ExpectStarted() && thread_->WaitForException(ExpectedPageFault{
                                .fault_address = crash_addr,
                                .fault_error = error_status,
                            });
}

bool TestThread::WaitForAnyCrash() {
  return ExpectStarted() && thread_->WaitForException(std::nullopt);
}

bool TestThread::WaitForBlocked() { return ExpectStarted() && thread_->WaitForBlockedOnPager(); }

bool TestThread::WaitForSuspend() { return ExpectStarted() && thread_->WaitForSuspend(); }

void TestThread::Suspend() {
  ASSERT_TRUE(Started());
  ASSERT_OK(thread_->thread().Suspend().status_value());
}

void TestThread::SuspendSync() {
  ASSERT_NO_FATAL_FAILURE(Suspend());
  ASSERT_TRUE(WaitForSuspend());
}

void TestThread::Resume() {
  ASSERT_TRUE(Started());
  ASSERT_TRUE(thread_->thread().IsStopped());
  ASSERT_FALSE(thread_->thread().InException());
  thread_->thread().Resume();
}

bool TestThread::WaitForBlockedOnPager(zx::unowned_thread thread) {
  while (true) {
    auto state = ThreadState(thread->borrow());
    // A suspended thread can't block on the pager until something resumes it.
    if (!state || *state == ZX_THREAD_STATE_DEAD || *state == ZX_THREAD_STATE_SUSPENDED) {
      return false;
    }
    if (state == ZX_THREAD_STATE_BLOCKED_PAGER) {
      return true;
    }
    // There's no signal to wait on, so just poll.
    zx::nanosleep(zx::deadline_after(kPollTime));
  }
}

}  // namespace pager_tests
