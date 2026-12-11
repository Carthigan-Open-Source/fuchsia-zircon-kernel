// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-shim/devicetree-boot-shim.h>
#include <lib/boot-shim/devicetree.h>
#include <lib/boot-shim/testing/devicetree-test-fixture.h>
#include <lib/boot-shim/testing/test-helper.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <lib/zbi-format/driver-config.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbitl/image.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <initializer_list>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include <fbl/alloc_checker.h>
#include <zxtest/zxtest.h>

namespace {

using boot_shim::testing::LoadDtb;
using boot_shim::testing::LoadedDtb;

class TestAllocator {
 public:
  TestAllocator() = default;
  TestAllocator(TestAllocator&& other) {
    allocs_ = std::move(other.allocs_);
    other.allocs_.clear();
  }

  ~TestAllocator() {
    for (auto* alloc : allocs_) {
      free(alloc);
    }
  }

  void* operator()(size_t size, size_t alignment, fbl::AllocChecker& ac) {
    void* alloc = malloc(size + alignment);
    allocs_.push_back(alloc);
    ac.arm(size + alignment, alloc != nullptr);
    return reinterpret_cast<void*>((reinterpret_cast<uintptr_t>(alloc) + alignment) &
                                   ~(alignment - 1));
  }

 private:
  std::vector<void*> allocs_;
};

class ArmDevicetreeSmmuItemTest
    : public boot_shim::testing::TestMixin<boot_shim::testing::ArmDevicetreeTest,
                                           boot_shim::testing::SyntheticDevicetreeTest> {
 public:
  using DTResult = fit::result<std::string, LoadedDtb>;
  static void SetUpTestSuite() { Mixin::SetUpTestSuite(); }
  static void TearDownTestSuite() { Mixin::TearDownTestSuite(); }

  static void CheckSmmuItem(const zbi_dcfg_arm_smmu_v2_driver_t& item,
                            const zbi_dcfg_arm_smmu_v2_driver_t& expected) {
    EXPECT_EQ(expected.mmio_phys, item.mmio_phys);
    EXPECT_EQ(expected.num_context_banks_override, item.num_context_banks_override);
    EXPECT_EQ(expected.num_smr_override, item.num_smr_override);
    EXPECT_EQ(expected.irq_cnt, item.irq_cnt);
    EXPECT_EQ(expected.global_irq_cnt, item.global_irq_cnt);
    EXPECT_BYTES_EQ(expected.irqs, item.irqs, sizeof(item.irqs));
    EXPECT_EQ(expected.handoff_smr_cnt, item.handoff_smr_cnt);
    EXPECT_BYTES_EQ(expected.handoff_smrs, item.handoff_smrs, sizeof(item.handoff_smrs));
    EXPECT_BYTES_EQ(&expected.params, &item.params, sizeof(item.params));
    EXPECT_BYTES_EQ(expected.reserved, item.reserved, sizeof(item.reserved));
  }

  DTResult LoadDevicetree(const char* name) {
    auto loaded_dtb = LoadDtb(name);
    if (!loaded_dtb.is_ok()) {
      return loaded_dtb.take_error();
    }
    return fit::success(std::move(loaded_dtb).value());
  }

  void DoBasicTest(const char* dt_name, std::vector<const zbi_dcfg_arm_smmu_v2_driver_t*> expected,
                   FILE* log = stdout) {
    DTResult maybe_devtree = LoadDevicetree(dt_name);
    ASSERT_TRUE(maybe_devtree.is_ok(), "%s", maybe_devtree.error_value().c_str());

    // Each zbi_dcfg_arm_smmu_v2_driver_t payload is ~1.1 KiB; reserve room for a ZBI
    // container header plus several SMMU items (for multi-SMMU tests).
    constexpr size_t kMaxTestSmmuItems = 12;
    constexpr size_t kZbiBufferSize =
        sizeof(zbi_header_t) +
        kMaxTestSmmuItems * (sizeof(zbi_header_t) + sizeof(zbi_dcfg_arm_smmu_v2_driver_t));
    std::array<std::byte, kZbiBufferSize> image_buffer;
    std::vector<void*> allocs;
    zbitl::Image<std::span<std::byte>> image(image_buffer);
    ASSERT_TRUE(image.clear().is_ok());

    boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuItem> shim("test",
                                                                         maybe_devtree->fdt(), log);
    shim.set_allocator(TestAllocator());

    ASSERT_TRUE(shim.Init());
    auto clear_errors = fit::defer([&]() { image.ignore_error(); });
    ASSERT_TRUE(shim.AppendItems(image).is_ok());

    size_t found{0};
    for (auto [header, payload] : image) {
      if (header->type == ZBI_TYPE_KERNEL_DRIVER &&
          header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V2) {
        const zbi_dcfg_arm_smmu_v2_driver_t* items =
            reinterpret_cast<const zbi_dcfg_arm_smmu_v2_driver_t*>(payload.data());
        const size_t avail = payload.size_bytes() / sizeof(zbi_dcfg_arm_smmu_v2_driver_t);

        for (size_t i = 0; i < avail; ++i) {
          ASSERT_LT(found, expected.size());
          const zbi_dcfg_arm_smmu_v2_driver_t& item = items[i];
          const zbi_dcfg_arm_smmu_v2_driver_t& e = *expected[found++];
          CheckSmmuItem(item, e);
        }
      }
    }
    EXPECT_EQ(expected.size(), found);
  }
};

constexpr zbi_dcfg_arm_smmu_v2_params_t kMmu500Params = {
    .flags = ZBI_ARM_SMMU_V2_FLAGS_MMU_500,
};

// Test a basic SMMU description, similar to what we would expect to see in the field.
TEST_F(ArmDevicetreeSmmuItemTest, Simple) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 4,
      .num_smr_override = 8,
      .irq_cnt = 5,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x71, .flags = 0x04},
          {.num = 0x77, .flags = 0x04},
          {.num = 0x78, .flags = 0x04},
          {.num = 0x79, .flags = 0x04},
          {.num = 0x7a, .flags = 0x04},
      },
      .handoff_smr_cnt = 1,
      .handoff_smrs{0x00020420},
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_simple.dtb", {&kExpected});
}

// Test a SMMU description which contains nothing but the MMIO register address.
// An MMU-500 compatible sets `MMU_500` in `params`; everything else defaults to zero.
TEST_F(ArmDevicetreeSmmuItemTest, Defaults) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 0,
      .num_smr_override = 0,
      .irq_cnt = 0,
      .global_irq_cnt = 0,
      .irqs = {},
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_defaults.dtb", {&kExpected});
}

// Test a SMMU description where the interrupt and handoff SMR vectors are asked to hold more
// entries than should be possible given the limits of the fixed structure size.  We expect the
// vectors to be truncated to hold the max that they can.
TEST_F(ArmDevicetreeSmmuItemTest, Overflow) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 0,
      .num_smr_override = 0,
      .irq_cnt = ZBI_KERNEL_DRIVER_SMMU_MAX_IRQS,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x21, .flags = 0x04}, {.num = 0x22, .flags = 0x04}, {.num = 0x23, .flags = 0x04},
          {.num = 0x24, .flags = 0x04}, {.num = 0x25, .flags = 0x04}, {.num = 0x26, .flags = 0x04},
          {.num = 0x27, .flags = 0x04}, {.num = 0x28, .flags = 0x04}, {.num = 0x29, .flags = 0x04},
          {.num = 0x2a, .flags = 0x04}, {.num = 0x2b, .flags = 0x04}, {.num = 0x2c, .flags = 0x04},
          {.num = 0x2d, .flags = 0x04}, {.num = 0x2e, .flags = 0x04}, {.num = 0x2f, .flags = 0x04},
          {.num = 0x30, .flags = 0x04}, {.num = 0x31, .flags = 0x04}, {.num = 0x32, .flags = 0x04},
          {.num = 0x33, .flags = 0x04}, {.num = 0x34, .flags = 0x04}, {.num = 0x35, .flags = 0x04},
          {.num = 0x36, .flags = 0x04}, {.num = 0x37, .flags = 0x04}, {.num = 0x38, .flags = 0x04},
          {.num = 0x39, .flags = 0x04}, {.num = 0x3a, .flags = 0x04}, {.num = 0x3b, .flags = 0x04},
          {.num = 0x3c, .flags = 0x04}, {.num = 0x3d, .flags = 0x04}, {.num = 0x3e, .flags = 0x04},
          {.num = 0x3f, .flags = 0x04}, {.num = 0x40, .flags = 0x04}, {.num = 0x41, .flags = 0x04},
          {.num = 0x42, .flags = 0x04}, {.num = 0x43, .flags = 0x04}, {.num = 0x44, .flags = 0x04},
          {.num = 0x45, .flags = 0x04}, {.num = 0x46, .flags = 0x04}, {.num = 0x47, .flags = 0x04},
          {.num = 0x48, .flags = 0x04}, {.num = 0x49, .flags = 0x04}, {.num = 0x4a, .flags = 0x04},
          {.num = 0x4b, .flags = 0x04}, {.num = 0x4c, .flags = 0x04}, {.num = 0x4d, .flags = 0x04},
          {.num = 0x4e, .flags = 0x04}, {.num = 0x4f, .flags = 0x04}, {.num = 0x50, .flags = 0x04},
          {.num = 0x51, .flags = 0x04}, {.num = 0x52, .flags = 0x04}, {.num = 0x53, .flags = 0x04},
          {.num = 0x54, .flags = 0x04}, {.num = 0x55, .flags = 0x04}, {.num = 0x56, .flags = 0x04},
          {.num = 0x57, .flags = 0x04}, {.num = 0x58, .flags = 0x04}, {.num = 0x59, .flags = 0x04},
          {.num = 0x5a, .flags = 0x04}, {.num = 0x5b, .flags = 0x04}, {.num = 0x5c, .flags = 0x04},
          {.num = 0x5d, .flags = 0x04}, {.num = 0x5e, .flags = 0x04}, {.num = 0x5f, .flags = 0x04},
          {.num = 0x60, .flags = 0x04}, {.num = 0x61, .flags = 0x04}, {.num = 0x62, .flags = 0x04},
          {.num = 0x63, .flags = 0x04}, {.num = 0x64, .flags = 0x04}, {.num = 0x65, .flags = 0x04},
          {.num = 0x66, .flags = 0x04}, {.num = 0x67, .flags = 0x04}, {.num = 0x68, .flags = 0x04},
          {.num = 0x69, .flags = 0x04}, {.num = 0x6a, .flags = 0x04}, {.num = 0x6b, .flags = 0x04},
          {.num = 0x6c, .flags = 0x04}, {.num = 0x6d, .flags = 0x04}, {.num = 0x6e, .flags = 0x04},
          {.num = 0x6f, .flags = 0x04}, {.num = 0x70, .flags = 0x04}, {.num = 0x71, .flags = 0x04},
          {.num = 0x72, .flags = 0x04}, {.num = 0x73, .flags = 0x04}, {.num = 0x74, .flags = 0x04},
          {.num = 0x75, .flags = 0x04}, {.num = 0x76, .flags = 0x04}, {.num = 0x77, .flags = 0x04},
          {.num = 0x78, .flags = 0x04}, {.num = 0x79, .flags = 0x04}, {.num = 0x7a, .flags = 0x04},
          {.num = 0x7b, .flags = 0x04}, {.num = 0x7c, .flags = 0x04}, {.num = 0x7d, .flags = 0x04},
          {.num = 0x7e, .flags = 0x04}, {.num = 0x7f, .flags = 0x04}, {.num = 0x80, .flags = 0x04},
          {.num = 0x81, .flags = 0x04}, {.num = 0x82, .flags = 0x04}, {.num = 0x83, .flags = 0x04},
          {.num = 0x84, .flags = 0x04}, {.num = 0x85, .flags = 0x04}, {.num = 0x86, .flags = 0x04},
          {.num = 0x87, .flags = 0x04}, {.num = 0x88, .flags = 0x04}, {.num = 0x89, .flags = 0x04},
          {.num = 0x8a, .flags = 0x04}, {.num = 0x8b, .flags = 0x04}, {.num = 0x8c, .flags = 0x04},
          {.num = 0x8d, .flags = 0x04}, {.num = 0x8e, .flags = 0x04}, {.num = 0x8f, .flags = 0x04},
          {.num = 0x90, .flags = 0x04}, {.num = 0x91, .flags = 0x04}, {.num = 0x92, .flags = 0x04},
          {.num = 0x93, .flags = 0x04}, {.num = 0x94, .flags = 0x04}, {.num = 0x95, .flags = 0x04},
          {.num = 0x96, .flags = 0x04}, {.num = 0x97, .flags = 0x04}, {.num = 0x98, .flags = 0x04},
          {.num = 0x99, .flags = 0x04}, {.num = 0x9a, .flags = 0x04}, {.num = 0x9b, .flags = 0x04},
          {.num = 0x9c, .flags = 0x04}, {.num = 0x9d, .flags = 0x04}, {.num = 0x9e, .flags = 0x04},
          {.num = 0x9f, .flags = 0x04}, {.num = 0xa0, .flags = 0x04},
      },
      .handoff_smr_cnt = ZBI_KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS,
      .handoff_smrs{
          0x00000420,
          0x00000421,
          0x00000422,
          0x00000423,
          0x00000424,
          0x00000425,
          0x00000426,
          0x00000427,
          0x00000428,
          0x00000429,
          0x0000042a,
          0x0000042b,
          0x0000042c,
          0x0000042d,
          0x0000042e,
          0x0000042f,
      },
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_overflow.dtb", {&kExpected});
}

// Test a SMMU description that includes a bad IRQ index.  We expect the
// reported IRQ index to be set to zero (invalid), but not removed from the
// array as the positions of the interrupt numbers in the array is important (it
// defines which context banks they apply to in SMMUv2.
TEST_F(ArmDevicetreeSmmuItemTest, BadIrqIndex) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 0,
      .num_smr_override = 0,
      .irq_cnt = 8,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x21, .flags = 0x04},
          {.num = 0x22, .flags = 0x04},
          {.num = 0x00, .flags = 0x00},
          {.num = 0x00, .flags = 0x00},
          {.num = 0x00, .flags = 0x00},
          {.num = 0x24, .flags = 0x04},
          {.num = 0x25, .flags = 0x04},
          {.num = 0x00, .flags = 0x00},
      },
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  boot_shim::testing::TestHelper helper;
  DoBasicTest("smmu_bad_irq.dtb", {&kExpected}, helper.log());

  size_t bad_num_warnings = 0;
  size_t bad_flags_warnings = 0;
  for (const std::string& line : helper.LogLines()) {
    if (line.find("with bad IRQ number in SMMU @0x04e54000; the kernel will reject this SMMU if "
                  "this IRQ is used and its mode is not `disabled`") != std::string::npos) {
      ++bad_num_warnings;
    }
    if (line.find("Irq ndx #7 has bad trigger flags in SMMU @0x04e54000; the kernel will reject "
                  "this SMMU if this IRQ is used and its mode is not `disabled`") !=
        std::string::npos) {
      ++bad_flags_warnings;
    }
  }
  EXPECT_EQ(bad_num_warnings, 3u);
  EXPECT_EQ(bad_flags_warnings, 1u);
}

// An SMMU node whose `reg` property does not fit the parent's cell counts is
// skipped on both passes without affecting valid SMMU nodes that follow it.
TEST_F(ArmDevicetreeSmmuItemTest, BadReg) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0xabcd000,
      .num_context_banks_override = 0,
      .num_smr_override = 0,
      .irq_cnt = 2,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x24, .flags = 0x04},
          {.num = 0x25, .flags = 0x04},
      },
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_bad_reg.dtb", {&kExpected});
}

// A `qcom,handoff-smrs` property whose byte length is not a multiple of two
// 32-bit cells is ignored with a warning rather than asserting.
TEST_F(ArmDevicetreeSmmuItemTest, BadHandoffSmrs) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 0,
      .num_smr_override = 0,
      .irq_cnt = 2,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x21, .flags = 0x04},
          {.num = 0x22, .flags = 0x04},
      },
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_bad_handoff.dtb", {&kExpected});
}

// Test a situation where we expect to have multiple SMMUs in the same devicetree.
TEST_F(ArmDevicetreeSmmuItemTest, Multi) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kFirst{
      .mmio_phys = 0x4e54000,
      .num_context_banks_override = 4,
      .num_smr_override = 8,
      .irq_cnt = 5,
      .global_irq_cnt = 1,
      .irqs = {
          {.num = 0x71, .flags = 0x04},
          {.num = 0x77, .flags = 0x04},
          {.num = 0x78, .flags = 0x04},
          {.num = 0x79, .flags = 0x04},
          {.num = 0x7a, .flags = 0x04},
      },
      .handoff_smr_cnt = 1,
      .handoff_smrs{0x00020420},
      .params = kMmu500Params,
  };

  constexpr zbi_dcfg_arm_smmu_v2_driver_t kSecond{
      .mmio_phys = 0xabcd000,
      .num_context_banks_override = 7,
      .num_smr_override = 0x17,
      .irq_cnt = 9,
      .global_irq_cnt = 2,
      .irqs = {
          {.num = 0xA1, .flags = 0x04},
          {.num = 0xA2, .flags = 0x04},
          {.num = 0xB0, .flags = 0x04},
          {.num = 0xB1, .flags = 0x04},
          {.num = 0xB2, .flags = 0x04},
          {.num = 0xB3, .flags = 0x04},
          {.num = 0xB4, .flags = 0x04},
          {.num = 0xB5, .flags = 0x04},
          {.num = 0xB6, .flags = 0x04},
      },
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  DoBasicTest("smmu_multi.dtb", {&kFirst, &kSecond});
}

// SMMUs which are disabled (pruned by `devicetree::Match` via `kMatchOkNodesOnly`), have
// four-cell interrupts on a later controller, or are not SMMUv2s.
TEST_F(ArmDevicetreeSmmuItemTest, DisabledAndFourCellIrqs) {
  // The disabled one, at 0x1000000, is not here.

  constexpr zbi_dcfg_arm_smmu_v2_driver_t kFourCellIrqs{
      .mmio_phys = 0x2000000,
      .num_context_banks_override = 8,
      .num_smr_override = 16,
      .irq_cnt = 4,
      .global_irq_cnt = 1,
      // Through a GICv2 with four interrupt cells, which comes after the node in the tree. SPI
      // numbers are offset by the 32 interrupts which precede the SPI range, the trigger is as
      // the devicetree has it, and the PPI is no interrupt of an SMMU.
      .irqs = {
          {.num = 0x30, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH},
          {.num = 0x31, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW},
          {.num = 0x00, .flags = 0x00},
          {.num = 0x32, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE},
      },
      .handoff_smr_cnt = 0,
      .handoff_smrs{},
      .params = kMmu500Params,
  };

  // The two SMMUv1s, at 0x6000000 and 0x7000000, are not here either: which version of the
  // architecture an instance implements is something only the tree says, so it is the shim
  // which keeps them from the kernel, and says so in the log.

  DoBasicTest("smmu_power.dtb", {&kFourCellIrqs});
}

TEST_F(ArmDevicetreeSmmuItemTest, SmmuV1NotDescribed) {
  DTResult maybe_devtree = LoadDevicetree("smmu_power.dtb");
  ASSERT_TRUE(maybe_devtree.is_ok(), "%s", maybe_devtree.error_value().c_str());

  boot_shim::testing::TestHelper helper;
  std::array<std::byte, 16384> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuItem> shim("test", maybe_devtree->fdt(),
                                                                       helper.log());
  shim.set_allocator(TestAllocator());

  ASSERT_TRUE(shim.Init());
  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());

  for (auto [header, payload] : image) {
    if (header->type == ZBI_TYPE_KERNEL_DRIVER && header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V2) {
      const auto* items = reinterpret_cast<const zbi_dcfg_arm_smmu_v2_driver_t*>(payload.data());
      const size_t avail = payload.size_bytes() / sizeof(zbi_dcfg_arm_smmu_v2_driver_t);
      for (size_t i = 0; i < avail; ++i) {
        EXPECT_NE(items[i].mmio_phys, 0x6000000u);
        EXPECT_NE(items[i].mmio_phys, 0x7000000u);
      }
    }
  }

  size_t smmu_6000000_warnings = 0;
  size_t smmu_7000000_warnings = 0;
  for (const std::string& line : helper.LogLines()) {
    if (line.find("is an SMMUv1, which is not supported") != std::string::npos) {
      if (line.find("test-smmu@6000000") != std::string::npos) {
        ++smmu_6000000_warnings;
      }
      if (line.find("test-smmu@7000000") != std::string::npos) {
        ++smmu_7000000_warnings;
      }
    }
  }
  EXPECT_EQ(smmu_6000000_warnings, 1u);
  EXPECT_EQ(smmu_7000000_warnings, 1u);
}

// A generic non-MMU-500 SMMUv2 node (`"arm,smmu-v2"`) leaves `params` at zero.
TEST_F(ArmDevicetreeSmmuItemTest, NonMmu500HasZeroParams) {
  constexpr zbi_dcfg_arm_smmu_v2_driver_t kExpected{
      .mmio_phys = 0x4e54000,
      .params = {},
  };

  DoBasicTest("smmu_generic.dtb", {&kExpected});
}

// Each emitted SMMUv2 instance reports its devicetree `reg` frame once to the
// shim's MMIO observer (skipping disabled and SMMUv1 nodes).
TEST_F(ArmDevicetreeSmmuItemTest, ReportsMmioRanges) {
  DTResult maybe_devtree = LoadDevicetree("smmu_power.dtb");
  ASSERT_TRUE(maybe_devtree.is_ok(), "%s", maybe_devtree.error_value().c_str());

  std::array<std::byte, 16384> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuItem> shim("test",
                                                                       maybe_devtree->fdt());
  shim.set_allocator(TestAllocator());
  std::vector<boot_shim::MmioRange> ranges;
  shim.set_mmio_observer([&ranges](boot_shim::MmioRange range) { ranges.push_back(range); });

  ASSERT_TRUE(shim.Init());
  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());

  ASSERT_EQ(ranges.size(), 1u);
  EXPECT_EQ(ranges[0].address, 0x2000000u);
  EXPECT_EQ(ranges[0].size, 0x80000u);
}

}  // namespace
