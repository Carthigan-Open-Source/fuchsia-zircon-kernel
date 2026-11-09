// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/asm.h>
#include <lib/arch/nop.h>
#include <lib/arch/x86/descriptor.h>
#include <lib/boot-options/boot-options.h>
#include <lib/page/size.h>
#include <lib/unittest/unittest.h>
#include <zircon/time.h>

#include <arch/mp.h>
#include <arch/x86.h>
#include <arch/x86/cpuid.h>
#include <arch/x86/cpuid_test_data.h>
#include <arch/x86/feature.h>
#include <arch/x86/mp.h>
#include <kernel/cpu.h>
#include <platform/pc/timer.h>
#include <platform/timer.h>

#include <ktl/enforce.h>

extern "C" arch::AsmLabel __x86_indirect_thunk_r11;

extern "C" arch::AsmLabel interrupt_non_nmi_maybe_mds_buff_overwrite;
extern "C" arch::AsmLabel interrupt_nmi_maybe_mds_buff_overwrite;
extern "C" arch::AsmLabel syscall_maybe_mds_buff_overwrite;

namespace {

static bool test_x64_cpu_uarch_config_selection() {
  BEGIN_TEST;

  EXPECT_EQ(get_microarch_config(&cpu_id::kCpuIdCorei5_6260U)->x86_microarch,
            X86_MICROARCH_INTEL_SKYLAKE);

  // Intel Xeon E5-2690 V4 is Broadwell
  EXPECT_EQ(get_microarch_config(&cpu_id::kCpuIdXeon2690v4)->x86_microarch,
            X86_MICROARCH_INTEL_BROADWELL);

  // Intel Celeron J3455 is Goldmont
  EXPECT_EQ(get_microarch_config(&cpu_id::kCpuIdCeleronJ3455)->x86_microarch,
            X86_MICROARCH_INTEL_GOLDMONT);

  // AMD A4-9120C is Bulldozer
  EXPECT_EQ(get_microarch_config(&cpu_id::kCpuIdAmdA49120C)->x86_microarch,
            X86_MICROARCH_AMD_BULLDOZER);

  // AMD Ryzen Threadripper 2970WX is Zen
  EXPECT_EQ(get_microarch_config(&cpu_id::kCpuIdThreadRipper2970wx)->x86_microarch,
            X86_MICROARCH_AMD_ZEN);

  END_TEST;
}

static bool test_spectre_v2_mitigations() {
  BEGIN_TEST;
  bool sp_match;

  // Execute x86_ras_fill and make sure %rsp is unchanged.
  __asm__ __volatile__(
      "mov %%rsp, %%r11\n"
      "call x86_ras_fill\n"
      "cmp %%rsp, %%r11\n"
      "setz %0"
      : "=r"(sp_match)::"memory", "%r11");
  EXPECT_EQ(sp_match, true);

  // Test that retpoline thunks are correctly patched.
  unsigned char check_buffer[16] = {};
  memcpy(check_buffer, &__x86_indirect_thunk_r11, sizeof(check_buffer));

  if (BootOptions::Get()->x86_disable_spec_mitigations) {
    // If speculative execution mitigations are disabled or Enhanced IBRS is enabled, we expect the
    // retpoline thunk to be:
    // __x86_indirect_thunk:
    //   41 ff e3        jmp *%r11
    EXPECT_EQ(check_buffer[0], 0x41);
    EXPECT_EQ(check_buffer[1], 0xff);
    EXPECT_EQ(check_buffer[2], 0xe3);
  } else {
    // We expect the generic thunk to be:
    // __x86_indirect_thunk:
    //  e8 ?? ?? ?? ?? call ...
    //
    // We cannot test the exact contents of the thunk as the call target depends on the internal
    // alignment. Instead check that the first byte is the call instruction we expect.
    EXPECT_EQ(check_buffer[0], 0xe8);
  }

  END_TEST;
}

static bool test_mds_taa_mitigation() {
  BEGIN_TEST;
  for (const auto* src :
       {&interrupt_non_nmi_maybe_mds_buff_overwrite, &interrupt_nmi_maybe_mds_buff_overwrite,
        &syscall_maybe_mds_buff_overwrite}) {
    unsigned char check_buffer[5];
    memcpy(check_buffer, src, sizeof(check_buffer));
    if (x86_cpu_should_md_clear_on_user_return()) {
      EXPECT_EQ(check_buffer[0], 0xe8);  // Expect a call to mds_buff_overwrite
    } else {
      // If speculative execution mitigations are disabled or we're not affected by MDS or don't
      // have MD_CLEAR, expect NOPs.
      for (size_t i = 0; i < sizeof(check_buffer); i++) {
        EXPECT_EQ(check_buffer[i], arch::X86NopTraits::kNop5[i]);
      }
    }
  }

  END_TEST;
}

static bool test_gdt_mapping() {
  BEGIN_TEST;

  arch::GdtRegister64 gdtr;
  __asm__ volatile("sgdt %0" : "=m"(gdtr));
  ASSERT_EQ(gdtr.limit, 0xffff);

  uint64_t* gdt = reinterpret_cast<uint64_t*>(gdtr.base);

  // Force a read of each page of the GDT.
  for (size_t i = 0; i < (gdtr.limit + 1) / sizeof(uint64_t); i += kPageSize / sizeof(uint64_t)) {
    uint64_t output;
    __asm__ volatile("mov %[entry], %0" : "=r"(output) : [entry] "m"(gdt[i]));
  }

  END_TEST;
}

static bool test_x64_tss_io_bitmap() {
  BEGIN_TEST;

  // Validate the Boot CPU's default TSS bitmap is fully set to restrict access.
  for (size_t i = 0; i < IO_BITMAP_BYTES; ++i) {
    ASSERT_EQ(bp_percpu.default_tss.tss_bitmap[i], 0xFF,
              "TSS bitmap byte was not initialized correctly on BSP");
  }

  // Validate all initialized Application Processor (AP) TSS bitmaps are similarly protected.
  for (cpu_num_t cpu_idx = 0; cpu_idx < (arch_max_num_cpus() - 1); ++cpu_idx) {
    if (const x86_percpu* ap = x86_get_percpu_for_test(cpu_idx)) {
      for (size_t i = 0; i < IO_BITMAP_BYTES; ++i) {
        ASSERT_EQ(ap->default_tss.tss_bitmap[i], 0xFF, "TSS bitmap byte not set on AP");
      }
    }
  }

  ASSERT_EQ(bp_percpu.default_tss.tss_bitmap[IO_BITMAP_BYTES], 0xFF, "TSS guard byte missing.");

  END_TEST;
}

static bool test_convert_raw_tsc_timestamp_to_clock_monotonic() {
  BEGIN_TEST;

  const zx_instant_mono_t before_mono = current_mono_time();
  const int64_t raw_tsc = static_cast<int64_t>(_rdtsc());
  const zx_instant_mono_t converted_mono = convert_raw_tsc_timestamp_to_clock_monotonic(raw_tsc);
  const zx_instant_mono_t after_mono = current_mono_time();

  // Allow a small tolerance for non-TSC wallclocks (such as HPET or PIT) where
  // `now_tsc` inside `convert_raw_tsc_timestamp_to_clock_monotonic` is sampled
  // slightly after `raw_tsc`.
  EXPECT_GE(converted_mono, zx_time_sub_duration(before_mono, ZX_MSEC(10)));
  EXPECT_LE(converted_mono, zx_time_add_duration(after_mono, ZX_MSEC(10)));

  constexpr int64_t kFutureTscDelta = 1'000'000'000;
  const zx_duration_t future_duration = convert_raw_tsc_duration_to_nanoseconds(kFutureTscDelta);
  if (future_duration > 0) {
    const zx_instant_mono_t future_before = current_mono_time();
    const int64_t future_tsc = static_cast<int64_t>(_rdtsc()) + kFutureTscDelta;
    const zx_instant_mono_t future_converted =
        convert_raw_tsc_timestamp_to_clock_monotonic(future_tsc);
    const zx_instant_mono_t future_after = current_mono_time();

    EXPECT_GE(future_converted, zx_time_add_duration(future_before, future_duration - ZX_MSEC(10)));
    EXPECT_LE(future_converted, zx_time_add_duration(future_after, future_duration + ZX_MSEC(10)));
  }

  END_TEST;
}

}  // anonymous namespace

UNITTEST_START_TESTCASE(x64_platform_tests)
UNITTEST("test uarch_config is correctly selected", test_x64_cpu_uarch_config_selection)
UNITTEST("test spectre v2 mitigation building blocks", test_spectre_v2_mitigations)
UNITTEST("test mds mitigation building blocks", test_mds_taa_mitigation)
UNITTEST("test gdt is mapped", test_gdt_mapping)
UNITTEST("test tss io bitmap", test_x64_tss_io_bitmap)
UNITTEST("test convert_raw_tsc_timestamp_to_clock_monotonic",
         test_convert_raw_tsc_timestamp_to_clock_monotonic)
UNITTEST_END_TESTCASE(x64_platform_tests, "x64_platform_tests", "")
