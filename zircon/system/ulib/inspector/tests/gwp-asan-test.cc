// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "zircon/system/ulib/inspector/gwp-asan.h"

#include <lib/fdio/spawn.h>
#include <lib/fit/defer.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <zircon/status.h>
#include <zircon/syscalls/exception.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <sstream>
#include <string>
#include <utility>
#include <variant>

#include <gwp_asan/common.h>
#include <zxtest/zxtest.h>

#include "sdk/lib/c/scudo/gwp_asan_info.h"

namespace inspector {

namespace {

std::string GetErrorString(const GwpAsanError& error) {
  return std::visit(
      [](auto&& arg) -> std::string {
        using T = std::decay_t<decltype(arg)>;
        std::stringstream ss;

        if constexpr (std::is_same_v<T, GwpAsanInfoAddressNotFound>) {
          return "GWP-ASan info address not found (libc.so or GWP-ASan ELF note missing)";
        } else if constexpr (std::is_same_v<T, LibcGwpAsanInfoReadFailed>) {
          ss << "Failed to read LibcGwpAsanInfo at 0x" << std::hex << arg.libc_gwp_asan_info_addr
             << " (status: " << zx_status_get_string(arg.status) << ", got " << std::dec
             << arg.actual_size << " bytes)";
          return ss.str();
        } else if constexpr (std::is_same_v<T, AllocatorStateReadFailed>) {
          ss << "Failed to read AllocatorState at 0x" << std::hex << arg.address
             << " (status: " << zx_status_get_string(arg.status) << ", got " << std::dec
             << arg.actual_size << " bytes)";
          return ss.str();
        } else if constexpr (std::is_same_v<T, ValidationFailed>) {
          ss << "GWP-ASan validation failed. Magic: 0x" << std::hex << arg.magic[0] << arg.magic[1]
             << arg.magic[2] << arg.magic[3] << std::dec << ", Version: " << arg.version
             << ", MaxAllocations: " << arg.max_allocations;
          return ss.str();
        } else if constexpr (std::is_same_v<T, MetadataReadFailed>) {
          ss << "Failed to read Metadata List at 0x" << std::hex << arg.address << std::dec
             << " (status: " << zx_status_get_string(arg.status) << ", expected "
             << arg.expected_size << " bytes, got " << arg.actual_size << ")";
          return ss.str();
        } else if constexpr (std::is_same_v<T, MetadataMappingFailed>) {
          ss << "Failed to map faulting address 0x" << std::hex << arg.faulting_addr
             << " to metadata";
          return ss.str();
        }
        __builtin_unreachable();
      },
      error);
}

class GwpAsanTest : public zxtest::Test {};

constexpr const char* kUseAfterFree = "/pkg/bin/gwp-asan-test-use-after-free";
constexpr const char* kDoubleFreePath = "/pkg/bin/gwp-asan-test-double-free";
constexpr const char* kInvalidFreePath = "/pkg/bin/gwp-asan-test-invalid-free";
constexpr const char* kBufferOverflowPath = "/pkg/bin/gwp-asan-test-buffer-overflow";
constexpr const char* kBufferUnderflowPath = "/pkg/bin/gwp-asan-test-buffer-underflow";

void launch_proc_and_wait_for_exception(const char* path, zx::job* test_job,
                                        zx::process* test_process,
                                        zx_exception_report_t* exception_report,
                                        zx::exception* out_exception = nullptr) {
  // Create a job and attach an exception channel.
  ASSERT_OK(zx::job::create(*zx::job::default_job(), 0, test_job));
  zx::channel exception_channel;
  ASSERT_OK(test_job->create_exception_channel(0, &exception_channel));

  // Spawn the helper process.
  const char* argv[] = {path, nullptr};
  const char* envp[] = {
      "SCUDO_OPTIONS="
      "GWP_ASAN_Enabled=true:GWP_ASAN_SampleRate=1:GWP_ASAN_MaxSimultaneousAllocations=512",
      nullptr};

  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH];
  ASSERT_OK(fdio_spawn_etc(test_job->get(), FDIO_SPAWN_CLONE_ALL, path, argv, envp, 0, nullptr,
                           test_process->reset_and_get_address(), err_msg),
            "%s", err_msg);

  // Wait for the helper to crash or the process to terminate.
  zx_wait_item_t wait_items[] = {
      {.handle = exception_channel.get(), .waitfor = ZX_CHANNEL_READABLE, .pending = 0},
      {.handle = test_process->get(), .waitfor = ZX_PROCESS_TERMINATED, .pending = 0},
  };
  ASSERT_OK(zx_object_wait_many(wait_items, 2, ZX_TIME_INFINITE));

  // The helper should crash and the exception channel should signal.
  ASSERT_TRUE(wait_items[0].pending & ZX_CHANNEL_READABLE);
  ASSERT_FALSE(wait_items[1].pending & ZX_PROCESS_TERMINATED);

  // Get the exception report.
  zx_exception_info_t exception_info;
  zx::exception exception;
  ASSERT_OK(exception_channel.read(0, &exception_info, exception.reset_and_get_address(),
                                   sizeof(exception_info), 1, nullptr, nullptr));
  zx::thread thread;
  ASSERT_OK(exception.get_thread(&thread));
  ASSERT_OK(thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, exception_report,
                            sizeof(zx_exception_report_t), nullptr, nullptr) != ZX_OK);
  if (out_exception) {
    *out_exception = std::move(exception);
  }
}

TEST_F(GwpAsanTest, GwpAsanException) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kUseAfterFree, &test_job, &test_process, &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "Failed to retrieve GWP-ASan crash info: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(gwp_asan::ErrorToString(gwp_asan::Error::USE_AFTER_FREE), info.error_type);
  ASSERT_GT(info.allocation_trace.size(), 3);
  ASSERT_GT(info.deallocation_trace.size(), 3);
}

// Tests that GWP-ASan ignores errors when the system runs out of memory.
TEST_F(GwpAsanTest, GwpAsanOOMException) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kUseAfterFree, &test_job, &test_process, &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  ASSERT_EQ(ZX_EXCP_FATAL_PAGE_FAULT, exception_report.header.type);

  // Set the report synth_code to ZX_ERR_NO_MEMORY.
  exception_report.context.synth_code = static_cast<uint32_t>(ZX_ERR_NO_MEMORY);

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "GWP-ASan OOM check failed: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(nullptr, info.error_type);
}

// TODO(https://fxbug.dev/42082446): Enable once the crash is correctly detected.
TEST_F(GwpAsanTest, DISABLED_GwpAsanDoubleFree) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kDoubleFreePath, &test_job, &test_process, &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "Failed to retrieve GWP-ASan crash info: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(gwp_asan::ErrorToString(gwp_asan::Error::DOUBLE_FREE), info.error_type);
}

// TODO(https://fxbug.dev/42082446): Enable once the crash is correctly detected.
TEST_F(GwpAsanTest, DISABLED_GwpAsanInvalidFree) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kInvalidFreePath, &test_job, &test_process, &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "Failed to retrieve GWP-ASan crash info: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(gwp_asan::ErrorToString(gwp_asan::Error::INVALID_FREE), info.error_type);
}

TEST_F(GwpAsanTest, GwpAsanBufferOverflow) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kBufferOverflowPath, &test_job, &test_process,
                                     &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "Failed to retrieve GWP-ASan crash info: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(gwp_asan::ErrorToString(gwp_asan::Error::BUFFER_OVERFLOW), info.error_type);
}

TEST_F(GwpAsanTest, GwpAsanBufferUnderflow) {
  if constexpr (!HAS_GWP_ASAN) {
    return;
  }

  zx::job test_job;
  zx::process test_process;
  zx_exception_report_t exception_report;
  launch_proc_and_wait_for_exception(kBufferUnderflowPath, &test_job, &test_process,
                                     &exception_report);
  auto auto_call_kill_job = fit::defer([&test_job]() { test_job.kill(); });

  GwpAsanInfo info;
  auto result = inspector_get_gwp_asan_info(test_process, exception_report, &info);
  ASSERT_TRUE(result.is_ok(), "Failed to retrieve GWP-ASan crash info: %s",
              GetErrorString(result.error_value()).c_str());
  ASSERT_EQ(gwp_asan::ErrorToString(gwp_asan::Error::BUFFER_UNDERFLOW), info.error_type);
}

uint64_t& faulting_addr_ref(zx_exception_report_t* report) {
#if defined(__x86_64__)
  return report->context.arch.u.x86_64.cr2;
#elif defined(__aarch64__)
  return report->context.arch.u.arm_64.far;
#elif defined(__riscv)
  return report->context.arch.u.riscv_64.tval;
#else
#error What arch?
#endif
}

// Tests validation of untrusted GWP-ASan state and metadata read from a crashed process.
class GwpAsanValidationTest : public GwpAsanTest {
 protected:
  void SetUp() override {
    if constexpr (!HAS_GWP_ASAN) {
      ZXTEST_SKIP("GWP-ASan disabled");
    }
    ASSERT_NO_FATAL_FAILURE(launch_proc_and_wait_for_exception(
        kUseAfterFree, &test_job_, &test_process_, &report_, &exception_));

    const uintptr_t libc_info_addr = FindGwpAsanInfoAddrForTesting(test_process_);
    ASSERT_NE(0u, libc_info_addr);

    gwp_asan::LibcGwpAsanInfo libc_info;
    size_t actual = 0;
    ASSERT_OK(test_process_.read_memory(libc_info_addr, &libc_info, sizeof(libc_info), &actual));
    ASSERT_EQ(sizeof(libc_info), actual);

    state_addr_ = reinterpret_cast<uintptr_t>(libc_info.state);
    ASSERT_OK(test_process_.read_memory(state_addr_, &state_, sizeof(state_), &actual));
    ASSERT_EQ(sizeof(state_), actual);

    const size_t slot = state_.getNearestSlot(faulting_addr_ref(&report_));
    ASSERT_LT(slot, state_.MaxSimultaneousAllocations);
    slot_metadata_addr_ = reinterpret_cast<uintptr_t>(libc_info.metadata) +
                          slot * sizeof(gwp_asan::AllocationMetadata);
  }

  void TearDown() override {
    // Kill the job before closing exception_ so the exception does not escape to parent handlers.
    if (test_job_.is_valid()) {
      test_job_.kill();
    }
    exception_.reset();
  }

  // Overwrites the crashed child's AllocatorState to simulate corrupted process state.
  void WriteState(const gwp_asan::AllocatorState& state) {
    size_t actual = 0;
    ASSERT_OK(test_process_.write_memory(state_addr_, &state, sizeof(state), &actual));
    ASSERT_EQ(sizeof(state), actual);
  }

  // Reads the live metadata slot for the child's crash so tests can mutate one field at a time.
  void ReadFaultingMetadata(gwp_asan::AllocationMetadata* meta) {
    size_t actual = 0;
    ASSERT_OK(test_process_.read_memory(slot_metadata_addr_, meta, sizeof(*meta), &actual));
    ASSERT_EQ(sizeof(*meta), actual);
    ASSERT_NE(0u, meta->Addr);
  }

  // Writes mutated AllocationMetadata back into the crashed child's slot.
  void WriteFaultingMetadata(const gwp_asan::AllocationMetadata& meta) {
    size_t actual = 0;
    ASSERT_OK(test_process_.write_memory(slot_metadata_addr_, &meta, sizeof(meta), &actual));
    ASSERT_EQ(sizeof(meta), actual);
  }

  // Verifies inspector_get_gwp_asan_info rejects the current child state with ErrorT.
  template <typename ErrorT>
  void ExpectError() {
    GwpAsanInfo info;
    auto result = inspector_get_gwp_asan_info(test_process_, report_, &info);
    ASSERT_TRUE(result.is_error());
    EXPECT_TRUE(std::holds_alternative<ErrorT>(result.error_value()), "%s",
                GetErrorString(result.error_value()).c_str());
  }

  zx::job test_job_;
  zx::process test_process_;
  zx::exception exception_;
  zx_exception_report_t report_{};
  uintptr_t state_addr_ = 0;
  uintptr_t slot_metadata_addr_ = 0;
  gwp_asan::AllocatorState state_{};
};

TEST_F(GwpAsanValidationTest, RejectsMismatchedPoolBounds) {
  state_.MaxSimultaneousAllocations = 1;
  state_.GuardedPagePoolEnd = state_.GuardedPagePool + (uintptr_t{1} << 40);

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsZeroPoolBase) {
  const size_t pool_bytes = state_.GuardedPagePoolEnd - state_.GuardedPagePool;
  state_.GuardedPagePool = 0;
  state_.GuardedPagePoolEnd = pool_bytes;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsWrappedPoolBounds) {
  // GuardedPagePool > GuardedPagePoolEnd whose unsigned difference wraps to expected_pool_bytes.
  const size_t pool_bytes = state_.GuardedPagePoolEnd - state_.GuardedPagePool;
  state_.GuardedPagePool = -uintptr_t{state_.PageSize};
  state_.GuardedPagePoolEnd = state_.GuardedPagePool + pool_bytes;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsUnalignedPoolBase) {
  state_.GuardedPagePool += 1;
  state_.GuardedPagePoolEnd += 1;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsZeroPageSize) {
  state_.PageSize = 0;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsOversizedMaxAllocations) {
  state_.MaxSimultaneousAllocations = size_t{1} << 30;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsInvalidFailureType) {
  state_.FailureType = static_cast<gwp_asan::Error>(99);
  state_.FailureAddress = state_.GuardedPagePool + state_.PageSize;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<ValidationFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsOutOfPoolInternalFailureAddress) {
  state_.FailureType = gwp_asan::Error::DOUBLE_FREE;
  state_.FailureAddress = state_.GuardedPagePool - state_.PageSize;
  report_.header.type = ZX_EXCP_SW_BREAKPOINT;

  ASSERT_NO_FATAL_FAILURE(WriteState(state_));
  ExpectError<MetadataMappingFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsLastGuardPageOutOfBoundsSlot) {
  // Upper half of the last right guard page maps to slot MaxSimultaneousAllocations upstream.
  faulting_addr_ref(&report_) = state_.GuardedPagePoolEnd - state_.PageSize - 1;

  ExpectError<MetadataMappingFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsInternalCrashPageOutOfBoundsSlot) {
  // First byte of the internal-crash page maps to slot MaxSimultaneousAllocations upstream.
  faulting_addr_ref(&report_) = state_.GuardedPagePoolEnd - state_.PageSize;

  ExpectError<MetadataMappingFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsOversizedAllocationTraceSize) {
  gwp_asan::AllocationMetadata meta;
  ASSERT_NO_FATAL_FAILURE(ReadFaultingMetadata(&meta));

  meta.AllocationTrace.TraceSize = gwp_asan::AllocationMetadata::kStackFrameStorageBytes + 4096;

  ASSERT_NO_FATAL_FAILURE(WriteFaultingMetadata(meta));
  ExpectError<MetadataMappingFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsOversizedDeallocationTraceSize) {
  gwp_asan::AllocationMetadata meta;
  ASSERT_NO_FATAL_FAILURE(ReadFaultingMetadata(&meta));

  meta.DeallocationTrace.TraceSize = gwp_asan::AllocationMetadata::kStackFrameStorageBytes + 4096;

  ASSERT_NO_FATAL_FAILURE(WriteFaultingMetadata(meta));
  ExpectError<MetadataMappingFailed>();
}

TEST_F(GwpAsanValidationTest, RejectsInvalidBoolMetadata) {
  gwp_asan::AllocationMetadata meta;
  ASSERT_NO_FATAL_FAILURE(ReadFaultingMetadata(&meta));

  const uint8_t bad_bool = 0x42;
  memcpy(&meta.IsDeallocated, &bad_bool, sizeof(bad_bool));

  ASSERT_NO_FATAL_FAILURE(WriteFaultingMetadata(meta));
  ExpectError<MetadataMappingFailed>();
}

}  // namespace

}  // namespace inspector
