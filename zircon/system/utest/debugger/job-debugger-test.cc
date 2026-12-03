// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/port.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/exception.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/policy.h>
#include <zircon/syscalls/port.h>
#include <zircon/threads.h>
#include <zircon/types.h>

#include <array>
#include <atomic>
#include <optional>
#include <span>
#include <utility>
#include <vector>

#include <test-utils/test-utils.h>
#include <zxtest/zxtest.h>

#include "crash-and-recover.h"
#include "debugger.h"
#include "inferior-control.h"
#include "inferior.h"
#include "utils.h"

namespace {

struct ChannelConfig {
  zx::channel channel;
  zx_koid_t koid = ZX_KOID_INVALID;
  uint32_t channel_type = ZX_EXCEPTION_CHANNEL_TYPE_NONE;
};

struct VisitConfig {
  int expected_channel_index = -1;
  uint32_t expected_exception_type = ZX_EXCP_FATAL_PAGE_FAULT;
  uint32_t response_state = ZX_EXCEPTION_STATE_TRY_NEXT;
  std::optional<uint32_t> set_exception_strategy;
  bool expect_strategy_bad_state = false;
  bool fix_segv = false;
  std::optional<size_t> close_channel_index_in_flight;
};

struct TestContext {
  std::vector<ChannelConfig> channels;
  std::vector<VisitConfig> expected_visits;

  std::vector<int> observed_order;
  std::atomic<int> visit_count{0};

  void AddChannel(zx::channel channel, uint32_t channel_type) {
    zx_info_handle_basic_t basic{};
    ASSERT_OK(channel.get_info(ZX_INFO_HANDLE_BASIC, &basic, sizeof(basic), nullptr, nullptr));
    channels.push_back(
        {.channel = std::move(channel), .koid = basic.koid, .channel_type = channel_type});
  }
};

void VerifyExceptionHandlesAndState(const zx::exception& exception, const zx_exception_info_t& info,
                                    uint32_t expected_channel_type, zx::thread* out_thread) {
  ASSERT_OK(exception.get_thread(out_thread));
  zx_info_handle_basic_t thread_basic{};
  ASSERT_OK(out_thread->get_info(ZX_INFO_HANDLE_BASIC, &thread_basic, sizeof(thread_basic), nullptr,
                                 nullptr));
  ASSERT_EQ(thread_basic.koid, info.tid);

  zx_info_thread_t thread_info{};
  ASSERT_OK(
      out_thread->get_info(ZX_INFO_THREAD, &thread_info, sizeof(thread_info), nullptr, nullptr));
  ASSERT_EQ(thread_info.state, ZX_THREAD_STATE_BLOCKED_EXCEPTION);
  ASSERT_EQ(thread_info.wait_exception_channel_type, expected_channel_type);

  zx::process process;
  zx_status_t proc_status = exception.get_process(&process);
  if (expected_channel_type == ZX_EXCEPTION_CHANNEL_TYPE_THREAD) {
    ASSERT_EQ(proc_status, ZX_ERR_ACCESS_DENIED);
  } else {
    ASSERT_OK(proc_status);
    zx_info_handle_basic_t process_basic{};
    ASSERT_OK(process.get_info(ZX_INFO_HANDLE_BASIC, &process_basic, sizeof(process_basic), nullptr,
                               nullptr));
    ASSERT_EQ(process_basic.koid, info.pid);
  }
}

void exception_handler(inferior_data_t* data, const zx_port_packet_t* packet, void* arg) {
  auto kill_on_failure = fit::defer([inferior = data->inferior] {
    if (CURRENT_TEST_HAS_FATAL_FAILURE()) {
      zx_task_kill(inferior);
    }
  });

  auto ctx = reinterpret_cast<TestContext*>(arg);

  int channel_idx = -1;
  for (size_t i = 0; i < ctx->channels.size(); ++i) {
    if (packet->key == ctx->channels[i].koid) {
      channel_idx = static_cast<int>(i);
      break;
    }
  }
  if (channel_idx < 0) {
    return;
  }

  auto rearm_channel = [&] {
    if (channel_idx != 0 && ctx->channels[channel_idx].channel.is_valid()) {
      tu_object_wait_async(ctx->channels[channel_idx].channel.get(), data->port,
                           ZX_CHANNEL_READABLE);
    }
  };

  zx::exception exception;
  zx_exception_info_t info{};
  ASSERT_OK(ctx->channels[channel_idx].channel.read(0, &info, exception.reset_and_get_address(),
                                                    sizeof(info), 1, nullptr, nullptr));

  const uint32_t channel_type = ctx->channels[channel_idx].channel_type;
  if (info.type == ZX_EXCP_THREAD_EXITING) {
    ASSERT_EQ(channel_type, ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER);
    ASSERT_NO_FATAL_FAILURE(handle_thread_exiting(data->inferior, &info, std::move(exception)));
    rearm_channel();
    return;
  }
  if (info.type == ZX_EXCP_THREAD_STARTING) {
    ASSERT_EQ(channel_type, ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER);
    rearm_channel();
    return;
  }
  if (info.type == ZX_EXCP_PROCESS_STARTING) {
    ASSERT_EQ(channel_type, ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER);
    rearm_channel();
    return;
  }

  const int visit_idx = ctx->visit_count.fetch_add(1);
  ASSERT_LT(visit_idx, static_cast<int>(ctx->expected_visits.size()));
  const VisitConfig& visit_config = ctx->expected_visits[visit_idx];

  ASSERT_EQ(info.type, visit_config.expected_exception_type);
  ASSERT_EQ(channel_idx, visit_config.expected_channel_index,
            "Mismatch at visit index %d (expected %d, got %d)", visit_idx,
            visit_config.expected_channel_index, channel_idx);
  ctx->observed_order.push_back(channel_idx);

  zx::thread thread;
  ASSERT_NO_FATAL_FAILURE(VerifyExceptionHandlesAndState(exception, info, channel_type, &thread));

  if (visit_config.set_exception_strategy.has_value()) {
    uint32_t strategy = *visit_config.set_exception_strategy;
    ASSERT_OK(exception.set_property(ZX_PROP_EXCEPTION_STRATEGY, &strategy, sizeof(strategy)));
  }
  if (visit_config.expect_strategy_bad_state) {
    uint32_t strategy = ZX_EXCEPTION_STRATEGY_SECOND_CHANCE;
    ASSERT_EQ(exception.set_property(ZX_PROP_EXCEPTION_STRATEGY, &strategy, sizeof(strategy)),
              ZX_ERR_BAD_STATE);
  }
  if (visit_config.close_channel_index_in_flight.has_value()) {
    const size_t close_idx = *visit_config.close_channel_index_in_flight;
    ASSERT_LT(close_idx, ctx->channels.size());
    ctx->channels[close_idx].channel.reset();
  }
  if (visit_config.fix_segv) {
    test_memory_ops(data->inferior, thread.get());
    ASSERT_NO_FATAL_FAILURE(test_segv_pc(thread.get()));
    fix_inferior_segv(thread.get(), "exception_handler");
  }

  uint32_t state = visit_config.response_state;
  ASSERT_OK(exception.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state)));
  rearm_channel();
}

class JobDebuggerHarness {
 public:
  JobDebuggerHarness() = default;
  ~JobDebuggerHarness() { Cleanup(); }

  JobDebuggerHarness(const JobDebuggerHarness&) = delete;
  JobDebuggerHarness& operator=(const JobDebuggerHarness&) = delete;

  void CreateJobs(bool with_grandparent = false, bool with_great_grandparent = false) {
    zx_handle_t parent_root = zx_job_default();
    if (with_great_grandparent) {
      ASSERT_OK(zx_job_create(parent_root, 0, great_grandparent_job_.reset_and_get_address()));
      parent_root = great_grandparent_job_.get();
    }
    if (with_grandparent) {
      ASSERT_OK(zx_job_create(parent_root, 0, grandparent_job_.reset_and_get_address()));
      parent_root = grandparent_job_.get();
    }
    ASSERT_OK(zx_job_create(parent_root, 0, parent_job_.reset_and_get_address()));
  }

  void SetupInferior() {
    ASSERT_TRUE(parent_job_.is_valid());
    zx_handle_t raw_inferior = ZX_HANDLE_INVALID;
    zx_handle_t raw_channel = ZX_HANDLE_INVALID;
    ASSERT_NO_FATAL_FAILURE(setup_inferior(kTestInferiorChildName, parent_job_.get(), &sb_,
                                           &raw_inferior, &raw_channel));
    channel_.reset(raw_channel);

    ASSERT_OK(zx::port::create(0, &port_));
    constexpr size_t kMaxThreads = 10;
    inferior_data_ = watch_inferior(raw_inferior, port_.get(), kMaxThreads);
    ASSERT_TRUE(inferior_data_ != nullptr);
  }

  void StartInferior() {
    ASSERT_TRUE(sb_ != nullptr);
    zx_handle_t raw_inferior = springboard_get_process_handle(sb_);
    ASSERT_NO_FATAL_FAILURE(start_inferior(sb_));
    sb_ = nullptr;
    inferior_.reset(raw_inferior);
    ASSERT_NO_FATAL_FAILURE(verify_inferior_running(channel_.get()));
  }

  void FetchThreadHandle() {
    zx_handle_t raw_thread = ZX_HANDLE_INVALID;
    ASSERT_NO_FATAL_FAILURE(get_inferior_thread_handle(channel_.get(), &raw_thread));
    thread_.reset(raw_thread);
  }

  void ClaimChannel(zx_handle_t task, int options, uint32_t channel_type) {
    zx_handle_t ch = ZX_HANDLE_INVALID;
    ASSERT_NO_FATAL_FAILURE(claim_exception_channel(task, port_.get(), &ch, options));
    ASSERT_NO_FATAL_FAILURE(ctx_.AddChannel(zx::channel(ch), channel_type));
  }

  void ExpectCrashVisits(std::span<const VisitConfig> visits_per_try, int tries = kNumSegvTries) {
    ASSERT_FALSE(wait_inf_thread_started_);
    for (int t = 0; t < tries; ++t) {
      ctx_.expected_visits.insert(ctx_.expected_visits.end(), visits_per_try.begin(),
                                  visits_per_try.end());
    }
  }

  void StartWatcher() {
    ASSERT_FALSE(ctx_.channels.empty());
    ASSERT_FALSE(ctx_.expected_visits.empty());
    inferior_data_->exception_channel = ctx_.channels[0].channel.get();
    wait_inf_thread_ = start_wait_inf_thread(inferior_data_, exception_handler, &ctx_);
    wait_inf_thread_started_ = true;
  }

  void RunCrashAndRecover() {
    ASSERT_TRUE(wait_inf_thread_started_);
    send_simple_request(channel_.get(), RQST_CRASH_AND_RECOVER_TEST);
    recv_simple_response(channel_.get(), RESP_RECOVERED_FROM_CRASH);
  }

  void ShutdownAndJoin() {
    ASSERT_NO_FATAL_FAILURE(shutdown_inferior(channel_.get(), InferiorHandle()));
    if (wait_inf_thread_started_) {
      wait_inf_thread_started_ = false;
      join_wait_inf_thread(wait_inf_thread_);
    }
    if (inferior_data_ != nullptr) {
      detach_inferior(inferior_data_, false);
      inferior_data_ = nullptr;
    }
  }

  TestContext& ctx() { return ctx_; }
  const TestContext& ctx() const { return ctx_; }
  zx_handle_t great_grandparent_job() const { return great_grandparent_job_.get(); }
  zx_handle_t grandparent_job() const { return grandparent_job_.get(); }
  zx_handle_t parent_job() const { return parent_job_.get(); }
  zx_handle_t inferior() const { return InferiorHandle(); }
  zx_handle_t channel() const { return channel_.get(); }
  zx_handle_t thread() const { return thread_.get(); }

 private:
  zx_handle_t InferiorHandle() const {
    return sb_ != nullptr ? springboard_get_process_handle(sb_) : inferior_.get();
  }

  void Cleanup() {
    // Kill created jobs and inferior first so any blocked inferior thread or
    // wait_inf_thread exits before handles and TestContext are destroyed.
    if (great_grandparent_job_.is_valid()) {
      great_grandparent_job_.kill();
    }
    if (grandparent_job_.is_valid()) {
      grandparent_job_.kill();
    }
    if (parent_job_.is_valid()) {
      parent_job_.kill();
    }
    if (zx_handle_t inf = InferiorHandle(); inf != ZX_HANDLE_INVALID) {
      zx_task_kill(inf);
    }

    if (wait_inf_thread_started_) {
      wait_inf_thread_started_ = false;
      if (CURRENT_TEST_HAS_FATAL_FAILURE()) {
        thrd_join(wait_inf_thread_, nullptr);
      } else {
        join_wait_inf_thread(wait_inf_thread_);
      }
    }
    if (inferior_data_ != nullptr) {
      detach_inferior(inferior_data_, false);
      inferior_data_ = nullptr;
    }
    if (sb_ != nullptr) {
      tu_launch_abort(sb_);
      sb_ = nullptr;
    }
    thread_.reset();
    port_.reset();
    channel_.reset();
    inferior_.reset();
    parent_job_.reset();
    grandparent_job_.reset();
    great_grandparent_job_.reset();
    ctx_.channels.clear();
  }

  TestContext ctx_;
  zx::job great_grandparent_job_;
  zx::job grandparent_job_;
  zx::job parent_job_;
  zx::process inferior_;
  zx::channel channel_;
  zx::port port_;
  zx::thread thread_;
  springboard_t* sb_ = nullptr;
  inferior_data_t* inferior_data_ = nullptr;
  thrd_t wait_inf_thread_{};
  bool wait_inf_thread_started_ = false;
};

std::vector<VisitConfig> BuildSegvVisits(std::span<const int> walk_order,
                                         std::optional<size_t> second_chance_step = std::nullopt,
                                         std::optional<size_t> first_chance_step = std::nullopt) {
  std::vector<VisitConfig> visits;
  visits.reserve(walk_order.size());
  for (size_t i = 0; i < walk_order.size(); ++i) {
    VisitConfig visit;
    visit.expected_channel_index = walk_order[i];
    if (second_chance_step == i) {
      visit.set_exception_strategy = ZX_EXCEPTION_STRATEGY_SECOND_CHANCE;
    } else if (first_chance_step == i) {
      visit.set_exception_strategy = ZX_EXCEPTION_STRATEGY_FIRST_CHANCE;
    }
    if (i + 1 == walk_order.size()) {
      visit.response_state = ZX_EXCEPTION_STATE_HANDLED;
      visit.fix_segv = true;
    }
    visits.push_back(visit);
  }
  return visits;
}

void VerifyWalkOrder(const TestContext& ctx, std::span<const int> expected_walk_order,
                     int tries = kNumSegvTries) {
  const size_t total_expected = expected_walk_order.size() * tries;
  ASSERT_EQ(ctx.visit_count.load(), static_cast<int>(total_expected));
  ASSERT_EQ(ctx.observed_order.size(), total_expected);

  for (int t = 0; t < tries; ++t) {
    for (size_t j = 0; j < expected_walk_order.size(); ++j) {
      ASSERT_EQ(ctx.observed_order[(t * expected_walk_order.size()) + j], expected_walk_order[j],
                "Mismatch at iteration %d, walk step %zu", t, j);
    }
  }
}

TEST(JobDebuggerTests, MultipleJobDebuggers) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());

  constexpr int kNumExceptionChannels = 5;
  for (int i = 0; i < kNumExceptionChannels; ++i) {
    ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(),
                                                 ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                 ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  }
  // Monitor the job's non-debugger channel; it should never receive any exceptions here.
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.parent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));

  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.inferior(), false, "debugger should never appear attached to inferior"));
  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.parent_job(), true, "debugger should appear attached to parent job"));

  constexpr std::array kExpectedWalkOrder = {0, 1, 2, 3};
  const auto visits = BuildSegvVisits(kExpectedWalkOrder);

  ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());
  ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kExpectedWalkOrder));
}

TEST(JobDebuggerTests, ExceptionWalkOrder) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());
  ASSERT_NO_FATAL_FAILURE(harness.FetchThreadHandle());

  // Channel walk order: Process Debugger, Job Debugger 1, Job Debugger 2, Thread, Process, Job.
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.inferior(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.thread(), 0, ZX_EXCEPTION_CHANNEL_TYPE_THREAD));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.inferior(), 0, ZX_EXCEPTION_CHANNEL_TYPE_PROCESS));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.parent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));

  constexpr std::array kExpectedWalkOrder = {0, 1, 2, 3, 4, 0, 1, 2, 5};
  const auto visits = BuildSegvVisits(kExpectedWalkOrder, /*second_chance_step=*/0);

  ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kExpectedWalkOrder));
}

TEST(JobDebuggerTests, SecondChancePermutations) {
  struct SecondChanceCase {
    const char* name;
    bool attach_process_channel;
    std::span<const int> expected_walk_order;
  };

  static constexpr std::array kStandaloneOrder = {0, 0};
  static constexpr std::array kHierarchyOrder = {0, 1, 0};
  static constexpr std::array kHierarchyHandledEarlyOrder = {0, 1};
  static constexpr std::array kCases = {
      SecondChanceCase{
          .name = "SecondChanceStandalone",
          .attach_process_channel = false,
          .expected_walk_order = kStandaloneOrder,
      },
      SecondChanceCase{
          .name = "SecondChanceHierarchy",
          .attach_process_channel = true,
          .expected_walk_order = kHierarchyOrder,
      },
      SecondChanceCase{
          .name = "SecondChanceHierarchyHandledEarly",
          .attach_process_channel = true,
          .expected_walk_order = kHierarchyHandledEarlyOrder,
      },
  };

  for (const auto& test_case : kCases) {
    SCOPED_TRACE(test_case.name);
    JobDebuggerHarness harness;
    ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
    ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
    ASSERT_NO_FATAL_FAILURE(harness.StartInferior());

    ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(),
                                                 ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                 ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
    if (test_case.attach_process_channel) {
      ASSERT_NO_FATAL_FAILURE(
          harness.ClaimChannel(harness.inferior(), 0, ZX_EXCEPTION_CHANNEL_TYPE_PROCESS));
    }

    const auto visits = BuildSegvVisits(test_case.expected_walk_order, /*second_chance_step=*/0);

    ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
    ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
    ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
    ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

    ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), test_case.expected_walk_order));
  }
}

TEST(JobDebuggerTests, SharedExceptionStrategyUpdates) {
  struct StrategyCase {
    const char* name;
    std::optional<size_t> second_chance_step;
    std::optional<size_t> first_chance_step;
    std::span<const int> expected_walk_order;
  };

  static constexpr std::array kEnableFromJobDebuggerOrder = {0, 1, 0};
  static constexpr std::array kClearFromJobDebuggerOrder = {0, 1, 2};
  static constexpr std::array kCases = {
      StrategyCase{
          .name = "EnableFromJobDebugger",
          .second_chance_step = 1,
          .first_chance_step = std::nullopt,
          .expected_walk_order = kEnableFromJobDebuggerOrder,
      },
      StrategyCase{
          .name = "ClearFromJobDebugger",
          .second_chance_step = 0,
          .first_chance_step = 1,
          .expected_walk_order = kClearFromJobDebuggerOrder,
      },
  };

  for (const auto& test_case : kCases) {
    SCOPED_TRACE(test_case.name);
    JobDebuggerHarness harness;
    ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
    ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
    ASSERT_NO_FATAL_FAILURE(harness.StartInferior());

    ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.inferior(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                 ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER));
    ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(),
                                                 ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                 ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
    ASSERT_NO_FATAL_FAILURE(
        harness.ClaimChannel(harness.parent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));

    const auto visits = BuildSegvVisits(test_case.expected_walk_order, test_case.second_chance_step,
                                        test_case.first_chance_step);

    ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
    ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
    ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
    ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

    ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), test_case.expected_walk_order));
  }
}

TEST(JobDebuggerTests, JobHierarchyWalkOrder) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(
      harness.CreateJobs(/*with_grandparent=*/true, /*with_great_grandparent=*/true));
  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());

  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.grandparent_job(),
                                               ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.grandparent_job(),
                                               ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.parent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.grandparent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));
  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.great_grandparent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));

  // Setting SECOND_CHANCE on an ancestor job debugger (walk step 3, channel 2 on grandparent_job)
  // must be a single-chance no-op: grandparent_job's debugger channels are visited only once,
  // even after grandparent_job's standard channel returns TRY_NEXT and advances to
  // great_grandparent_job.
  constexpr std::array kExpectedWalkOrder = {0, 1, 4, 2, 3, 5, 6};
  const auto visits = BuildSegvVisits(kExpectedWalkOrder, /*second_chance_step=*/3);

  ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kExpectedWalkOrder));
}

TEST(JobDebuggerTests, InFlightChannelCloseAdvancesAndClearsAttached) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());

  for (int i = 0; i < 3; ++i) {
    ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(),
                                                 ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                                 ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));
  }
  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.parent_job(), true, "debugger should appear attached to parent job"));

  constexpr std::array kWalkOrder = {0, 2};
  for (int t = 0; t < kNumSegvTries; ++t) {
    VisitConfig first;
    first.expected_channel_index = 0;
    if (t == 0) {
      first.close_channel_index_in_flight = 1;
    }
    VisitConfig second;
    second.expected_channel_index = 2;
    second.response_state = ZX_EXCEPTION_STATE_HANDLED;
    second.fix_segv = true;
    harness.ctx().expected_visits.push_back(first);
    harness.ctx().expected_visits.push_back(second);
  }

  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kWalkOrder));

  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.parent_job(), true, "debugger remains attached while channels 0 and 2 are open"));
  harness.ctx().channels[0].channel.reset();
  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.parent_job(), true, "debugger remains attached while channel 2 is open"));
  harness.ctx().channels[2].channel.reset();
  ASSERT_NO_FATAL_FAILURE(expect_debugger_attached_eq(
      harness.parent_job(), false, "debugger_attached must clear after last channel closes"));
}

TEST(JobDebuggerTests, PolicyErrorDeliveredToJobDebugger) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());

  zx_policy_basic_v2_t policy = {
      .condition = ZX_POL_NEW_FIFO,
      .action = ZX_POL_ACTION_ALLOW_EXCEPTION,
      .flags = ZX_POL_OVERRIDE_DENY,
  };
  ASSERT_OK(zx_job_set_policy(harness.parent_job(), ZX_JOB_POL_RELATIVE, ZX_JOB_POL_BASIC_V2,
                              &policy, 1));

  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());
  ASSERT_NO_FATAL_FAILURE(harness.ClaimChannel(harness.parent_job(), ZX_EXCEPTION_CHANNEL_DEBUGGER,
                                               ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER));

  VisitConfig policy_visit;
  policy_visit.expected_channel_index = 0;
  policy_visit.expected_exception_type = ZX_EXCP_POLICY_ERROR;
  policy_visit.response_state = ZX_EXCEPTION_STATE_HANDLED;
  harness.ctx().expected_visits.push_back(policy_visit);

  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  send_simple_request(harness.channel(), RQST_TRIGGER_POLICY_ERROR);
  recv_simple_response(harness.channel(), RESP_POLICY_ERROR_TRIGGERED);
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  constexpr std::array kExpectedOrder = {0};
  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kExpectedOrder, /*tries=*/1));
}

TEST(JobDebuggerTests, NonDebuggerJobChannelCannotSetStrategy) {
  JobDebuggerHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.CreateJobs());
  ASSERT_NO_FATAL_FAILURE(harness.SetupInferior());
  ASSERT_NO_FATAL_FAILURE(harness.StartInferior());

  ASSERT_NO_FATAL_FAILURE(
      harness.ClaimChannel(harness.parent_job(), 0, ZX_EXCEPTION_CHANNEL_TYPE_JOB));

  std::vector<VisitConfig> visits;
  VisitConfig visit;
  visit.expected_channel_index = 0;
  visit.expect_strategy_bad_state = true;
  visit.response_state = ZX_EXCEPTION_STATE_HANDLED;
  visit.fix_segv = true;
  visits.push_back(visit);

  constexpr std::array kExpectedOrder = {0};
  ASSERT_NO_FATAL_FAILURE(harness.ExpectCrashVisits(visits));
  ASSERT_NO_FATAL_FAILURE(harness.StartWatcher());
  ASSERT_NO_FATAL_FAILURE(harness.RunCrashAndRecover());
  ASSERT_NO_FATAL_FAILURE(harness.ShutdownAndJoin());

  ASSERT_NO_FATAL_FAILURE(VerifyWalkOrder(harness.ctx(), kExpectedOrder));
}

}  // namespace
