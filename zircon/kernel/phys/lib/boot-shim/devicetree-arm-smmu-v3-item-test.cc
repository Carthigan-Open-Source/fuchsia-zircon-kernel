// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-shim/devicetree-boot-shim.h>
#include <lib/boot-shim/devicetree.h>
#include <lib/boot-shim/item-base.h>
#include <lib/boot-shim/testing/devicetree-test-fixture.h>
#include <lib/boot-shim/testing/test-helper.h>
#include <lib/fit/defer.h>
#include <lib/zbi-format/driver-config.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbitl/image.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <new>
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
  TestAllocator(TestAllocator&& other) noexcept : allocs_(std::move(other.allocs_)) {
    other.allocs_.clear();
  }

  ~TestAllocator() {
    for (const Allocation& alloc : allocs_) {
      // Pairs with `new (align, &ac) uint8_t[size]`; required by ASan for alignments >= 8.
      ::operator delete[](alloc.ptr, alloc.alignment);
    }
  }

  void* operator()(size_t size, size_t alignment, fbl::AllocChecker& ac) {
    const auto align = static_cast<std::align_val_t>(alignment);
    uint8_t* alloc = new (align, &ac) uint8_t[size];
    if (alloc != nullptr) {
      allocs_.push_back({.ptr = alloc, .alignment = align});
    }
    return alloc;
  }

 private:
  struct Allocation {
    uint8_t* ptr = nullptr;
    std::align_val_t alignment{};
  };

  std::vector<Allocation> allocs_;
};

class ArmDevicetreeSmmuV3ItemTest : public zxtest::Test {
 public:
  auto get_mmio_observer() {
    return [this](const boot_shim::MmioRange& r) { ranges_.push_back(r); };
  }

  std::span<const boot_shim::MmioRange> mmio_ranges() const { return ranges_; }

  static void CheckSmmuItem(const zbi_dcfg_arm_smmu_v3_driver_t& item,
                            const zbi_dcfg_arm_smmu_v3_driver_t& expected) {
    EXPECT_EQ(expected.mmio_phys, item.mmio_phys);
    EXPECT_EQ(expected.eventq_irq.num, item.eventq_irq.num);
    EXPECT_EQ(expected.eventq_irq.flags, item.eventq_irq.flags);
    EXPECT_EQ(expected.gerror_irq.num, item.gerror_irq.num);
    EXPECT_EQ(expected.gerror_irq.flags, item.gerror_irq.flags);
    EXPECT_EQ(expected.flags, item.flags);
    EXPECT_EQ(expected.handoff_stream_id_cnt, item.handoff_stream_id_cnt);
    EXPECT_BYTES_EQ(expected.handoff_stream_ids, item.handoff_stream_ids,
                    sizeof(item.handoff_stream_ids));
  }

 private:
  std::vector<boot_shim::MmioRange> ranges_;
};

// Each kind of SMMUv3 description: the interrupts told apart by name (and the ones we do not
// use skipped), a combined interrupt, and a node with nothing but its registers.
TEST_F(ArmDevicetreeSmmuV3ItemTest, ParsesAllInstances) {
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kNamedIrqs{
      .mmio_phys = 0x9050000,
      // SPI numbers 0x4a and 0x4d, offset by the 32 interrupts which precede the SPI range.
      .eventq_irq = {.num = 0x6a, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .gerror_irq = {.num = 0x6d, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .flags = 0,
      .handoff_stream_id_cnt = 0,
      .handoff_stream_ids{},
  };
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kCombinedIrq{
      .mmio_phys = 0xa000000,
      .eventq_irq = {.num = 0x80, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH},
      .gerror_irq = {},
      .flags = ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ,
      .handoff_stream_id_cnt = 0,
      .handoff_stream_ids{},
  };
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kDefaults{
      .mmio_phys = 0xb000000,
  };
  const std::array expected = {&kNamedIrqs, &kCombinedIrq, &kDefaults};
  constexpr std::array<boot_shim::MmioRange, 3> kExpectedMmio{{
      {.address = 0x9050000, .size = 0x20000},
      {.address = 0xa000000, .size = 0x20000},
      {.address = 0xb000000, .size = 0x20000},
  }};

  auto loaded_dtb = LoadDtb("smmu_v3.dtb");
  ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());

  alignas(ZBI_ALIGNMENT) std::array<std::byte, 4096> image_buffer{};
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuV3Item> shim("test", loaded_dtb->fdt());
  shim.set_allocator(TestAllocator());
  shim.set_mmio_observer(get_mmio_observer());

  ASSERT_TRUE(shim.Init());
  boot_shim::testing::CheckMmioRanges(mmio_ranges(), kExpectedMmio);
  EXPECT_EQ(boot_shim::ItemBase::ItemSize(expected.size() * sizeof(zbi_dcfg_arm_smmu_v3_driver_t)),
            shim.Get<boot_shim::ArmDevicetreeSmmuV3Item>().size_bytes());

  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  EXPECT_EQ(shim.size_bytes(), image.size_bytes() - sizeof(zbi_header_t));

  size_t found{0};
  for (auto [header, payload] : image) {
    // The SMMUv2 node in the same tree must not produce an SMMUv3 item.
    if (header->type == ZBI_TYPE_KERNEL_DRIVER && header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V3) {
      const auto* items = reinterpret_cast<const zbi_dcfg_arm_smmu_v3_driver_t*>(payload.data());
      const size_t avail = payload.size_bytes() / sizeof(zbi_dcfg_arm_smmu_v3_driver_t);

      for (size_t i = 0; i < avail; ++i) {
        ASSERT_LT(found, expected.size());
        CheckSmmuItem(items[i], *expected[found++]);
      }
    }
  }
  EXPECT_EQ(expected.size(), found);
}

// An instance which is disabled is not described at all. An enabled one whose interrupts are
// found through a later four-cell controller is described with its resolved IRQs.
TEST_F(ArmDevicetreeSmmuV3ItemTest, DisabledAndFourCellIrqs) {
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kFourCellIrqs{
      .mmio_phys = 0xa000000,
      .eventq_irq = {.num = 0x41, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .gerror_irq = {.num = 0x40, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH},
      .flags = 0,
  };

  auto loaded_dtb = LoadDtb("smmu_v3_power.dtb");
  ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());

  alignas(ZBI_ALIGNMENT) std::array<std::byte, 4096> image_buffer{};
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuV3Item> shim("test", loaded_dtb->fdt());
  shim.set_allocator(TestAllocator());

  ASSERT_TRUE(shim.Init());
  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());

  size_t found{0};
  for (auto [header, payload] : image) {
    if (header->type == ZBI_TYPE_KERNEL_DRIVER && header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V3) {
      const auto* items = reinterpret_cast<const zbi_dcfg_arm_smmu_v3_driver_t*>(payload.data());
      ASSERT_EQ(payload.size_bytes(), sizeof(zbi_dcfg_arm_smmu_v3_driver_t));
      CheckSmmuItem(items[0], kFourCellIrqs);
      ++found;
    }
  }
  EXPECT_EQ(1u, found);
}

// A tree with no SMMUv3 in it produces no item.
TEST_F(ArmDevicetreeSmmuV3ItemTest, NoInstances) {
  auto loaded_dtb = LoadDtb("smmu_simple.dtb");
  ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());

  alignas(ZBI_ALIGNMENT) std::array<std::byte, 4096> image_buffer{};
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuV3Item> shim("test", loaded_dtb->fdt());
  shim.set_allocator(TestAllocator());
  shim.set_mmio_observer(get_mmio_observer());

  ASSERT_TRUE(shim.Init());
  EXPECT_TRUE(mmio_ranges().empty());
  EXPECT_EQ(0u, shim.Get<boot_shim::ArmDevicetreeSmmuV3Item>().size_bytes());

  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  EXPECT_EQ(shim.size_bytes(), image.size_bytes() - sizeof(zbi_header_t));
  for (auto [header, payload] : image) {
    EXPECT_FALSE(header->type == ZBI_TYPE_KERNEL_DRIVER &&
                 header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V3);
  }
}

// Covers combined IRQ precedence (before and after eventq/gerror), non-SPI IRQ rejection, and
// undersized < 0x20000 reg rejection.
TEST_F(ArmDevicetreeSmmuV3ItemTest, EdgeCases) {
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kCombinedFirst{
      .mmio_phys = 0x10000000,
      .eventq_irq = {.num = 0x80, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH},
      .gerror_irq = {},
      .flags = ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ,
  };
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kCombinedLast{
      .mmio_phys = 0x20000000,
      .eventq_irq = {.num = 0x81, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH},
      .gerror_irq = {},
      .flags = ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ,
  };
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kBadEventqIrq{
      .mmio_phys = 0x30000000,
      .eventq_irq = {},
      .gerror_irq = {.num = 0x70, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
  };
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kBadCombinedFlags{
      .mmio_phys = 0x70000000,
      .eventq_irq = {.num = 0x6b, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .gerror_irq = {.num = 0x6e, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .flags = 0,
  };
  const std::array expected = {
      &kCombinedFirst,
      &kCombinedLast,
      &kBadEventqIrq,
      &kBadCombinedFlags,
  };
  constexpr std::array<boot_shim::MmioRange, 4> kExpectedMmio{{
      {.address = 0x10000000, .size = 0x20000},
      {.address = 0x20000000, .size = 0x20000},
      {.address = 0x30000000, .size = 0x20000},
      {.address = 0x70000000, .size = 0x20000},
  }};

  auto loaded_dtb = LoadDtb("smmu_v3_edge_cases.dtb");
  ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());

  boot_shim::testing::TestHelper helper;
  alignas(ZBI_ALIGNMENT) std::array<std::byte, 4096> image_buffer{};
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuV3Item> shim("test", loaded_dtb->fdt(),
                                                                         helper.log());
  shim.set_allocator(TestAllocator());
  shim.set_mmio_observer(get_mmio_observer());

  ASSERT_TRUE(shim.Init());
  boot_shim::testing::CheckMmioRanges(mmio_ranges(), kExpectedMmio);
  EXPECT_EQ(boot_shim::ItemBase::ItemSize(expected.size() * sizeof(zbi_dcfg_arm_smmu_v3_driver_t)),
            shim.Get<boot_shim::ArmDevicetreeSmmuV3Item>().size_bytes());

  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  EXPECT_EQ(shim.size_bytes(), image.size_bytes() - sizeof(zbi_header_t));

  size_t found{0};
  for (auto [header, payload] : image) {
    if (header->type == ZBI_TYPE_KERNEL_DRIVER && header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V3) {
      const auto* items = reinterpret_cast<const zbi_dcfg_arm_smmu_v3_driver_t*>(payload.data());
      const size_t avail = payload.size_bytes() / sizeof(zbi_dcfg_arm_smmu_v3_driver_t);

      for (size_t i = 0; i < avail; ++i) {
        ASSERT_LT(found, expected.size());
        CheckSmmuItem(items[i], *expected[found++]);
      }
    }
  }
  EXPECT_EQ(expected.size(), found);

  size_t bad_num_warnings = 0;
  size_t bad_flags_warnings = 0;
  for (const std::string& line : helper.LogLines()) {
    if (line.find("Skipping interrupt \"eventq\" with bad IRQ number in SMMUv3 @0x30000000; "
                  "the kernel will reject this SMMU unless this IRQ is superseded or its mode is "
                  "`disabled`") != std::string::npos) {
      ++bad_num_warnings;
    }
    if (line.find("Interrupt \"combined\" has bad trigger flags in SMMUv3 @0x70000000; "
                  "the kernel will reject this SMMU unless this IRQ is superseded or its mode is "
                  "`disabled`") != std::string::npos) {
      ++bad_flags_warnings;
    }
  }
  EXPECT_EQ(bad_num_warnings, 1u);
  EXPECT_EQ(bad_flags_warnings, 1u);
}

// An SMMUv3 node whose `reg` property does not fit the parent's cell counts is
// skipped on both passes without affecting valid SMMUv3 nodes that follow it.
TEST_F(ArmDevicetreeSmmuV3ItemTest, BadReg) {
  constexpr zbi_dcfg_arm_smmu_v3_driver_t kExpected{
      .mmio_phys = 0xa000000,
      .eventq_irq = {.num = 0x6a, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
      .gerror_irq = {.num = 0x6d, .flags = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE},
  };

  auto loaded_dtb = LoadDtb("smmu_v3_bad_reg.dtb");
  ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());

  alignas(ZBI_ALIGNMENT) std::array<std::byte, 4096> image_buffer{};
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());

  boot_shim::DevicetreeBootShim<boot_shim::ArmDevicetreeSmmuV3Item> shim("test", loaded_dtb->fdt());
  shim.set_allocator(TestAllocator());

  ASSERT_TRUE(shim.Init());
  auto clear_errors = fit::defer([&]() { image.ignore_error(); });
  ASSERT_TRUE(shim.AppendItems(image).is_ok());

  size_t found{0};
  for (auto [header, payload] : image) {
    if (header->type == ZBI_TYPE_KERNEL_DRIVER && header->extra == ZBI_KERNEL_DRIVER_ARM_SMMU_V3) {
      const auto* items = reinterpret_cast<const zbi_dcfg_arm_smmu_v3_driver_t*>(payload.data());
      ASSERT_EQ(payload.size_bytes(), sizeof(zbi_dcfg_arm_smmu_v3_driver_t));
      CheckSmmuItem(items[0], kExpected);
      ++found;
    }
  }
  EXPECT_EQ(1u, found);
}

}  // namespace
