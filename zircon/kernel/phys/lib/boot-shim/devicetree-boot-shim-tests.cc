// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/arm64/system.h>
#include <lib/boot-shim/devicetree-boot-shim.h>
#include <lib/boot-shim/devicetree.h>
#include <lib/boot-shim/item-base.h>
#include <lib/boot-shim/uart.h>
#include <lib/devicetree/devicetree.h>
#include <lib/devicetree/matcher.h>
#include <lib/devicetree/testing/loaded-dtb.h>
#include <lib/fit/function.h>
#include <lib/zbi-format/driver-config.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbitl/image.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <initializer_list>
#include <iostream>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/alloc_checker.h>
#include <zxtest/zxtest.h>

namespace {

struct ArmZeroMpidr {
  static arch::ArmMultiprocessorAffinityRegister Read() {
    arch::ArmMultiprocessorAffinityRegister mpidr;
    mpidr.set_reg_value(0);
    return mpidr;
  }
};

class FakeMatcher : public boot_shim::DevicetreeItemBase<FakeMatcher, 2> {
 public:
  template <typename T>
  FakeMatcher(std::string_view target, std::string_view cmdline_name, int count, T&& set_payload)
      : target_(target),
        cmdline_name_(cmdline_name),
        max_count_(count),
        set_payload_(set_payload) {}

  devicetree::ScanState OnNode(const devicetree::NodePath& path,
                               const devicetree::PropertyDecoder& decoder) {
    auto resolved_path = decoder.ResolvePath(target_);
    if (resolved_path.is_error()) {
      return resolved_path.error_value() == devicetree::PropertyDecoder::PathResolveError::kBadAlias
                 ? devicetree::ScanState::kDoneWithSubtree
                 : devicetree::ScanState::kNeedsPathResolution;
    }
    switch (path.CompareWith(*resolved_path)) {
      case devicetree::NodePath::Comparison::kParent:
      case devicetree::NodePath::Comparison::kIndirectAncestor:
        return devicetree::ScanState::kActive;

      case devicetree::NodePath::Comparison::kEqual: {
        count_++;
        if (count_ == max_count_) {
          return devicetree::ScanState::kDone;
        }
        return devicetree::ScanState::kDoneWithSubtree;
      }

      case devicetree::NodePath::Comparison::kChild:
      case devicetree::NodePath::Comparison::kIndirectDescendent:
      case devicetree::NodePath::Comparison::kMismatch:
        return devicetree::ScanState::kDoneWithSubtree;
    }
  }

  devicetree::ScanState OnSubtree(const devicetree::NodePath& path) {
    return devicetree::ScanState::kActive;
  }

  devicetree::ScanState OnScan() {
    return value_.empty() ? devicetree::ScanState::kActive : devicetree::ScanState::kDone;
  }

  void OnDone() {
    value_ = cmdline_name_ + std::to_string(count_);
    set_payload_(value_);
  }

  void OnError(std::string_view err) { std::cout << " Matcher error " << err << std::endl; }

 private:
  std::string_view target_;
  std::string cmdline_name_;
  std::string value_;
  int count_ = 0;
  int max_count_ = 0;
  fit::function<void(std::string_view)> set_payload_;
};

class DevicetreeItem1
    : public FakeMatcher,
      public boot_shim::SingleOptionalItem<std::array<char, 30>, ZBI_TYPE_CMDLINE> {
 public:
  DevicetreeItem1()
      : FakeMatcher("bar/G/H", "--visit-count=", 1, [this](std::string_view payload) {
          std::array<char, 30> msg = {};
          memcpy(msg.data(), payload.data(), payload.size());
          this->set_payload(msg);
        }) {}

 private:
  std::string cmdline_;
};
static_assert(devicetree::Matcher<DevicetreeItem1>);

class DevicetreeItem2
    : public FakeMatcher,
      public boot_shim::SingleOptionalItem<std::array<char, 30>, ZBI_TYPE_CMDLINE> {
 public:
  DevicetreeItem2()
      : FakeMatcher("/E/F/G/H", "--visit-count-b=", 2, [this](std::string_view payload) {
          std::array<char, 30> msg = {};
          memcpy(msg.data(), payload.data(), payload.size());
          this->set_payload(msg);
        }) {}

  template <typename T>
  void Init(const T& shim) {}
};

using NonDeviceTreeItem = boot_shim::SingleItem<1>;
using devicetree::testing::LoadDtb;
using devicetree::testing::LoadedDtb;

class DevicetreeBootShimTest : public zxtest::Test {
 public:
  static void SetUpTestSuite() {
    if (!ldtb_) {
      auto loaded_dtb = LoadDtb("complex_with_alias_first.dtb");
      ASSERT_TRUE(loaded_dtb.is_ok(), "%s", loaded_dtb.error_value().c_str());
      ldtb_ = std::move(loaded_dtb).value();
    }
  }
  /*
  *
     /     / \
   //aliases A   E
     / \   \
         //B   C   F
     /   / \
           //D   G   I
  /
   H
   aliases:
   foo = /A/C
   bar = /E/F
  */
  devicetree::Devicetree fdt() { return ldtb_->fdt(); }

 private:
  static std::optional<LoadedDtb> ldtb_;
};

std::optional<LoadedDtb> DevicetreeBootShimTest::ldtb_;

void CheckZbiHasItemWithContent(zbitl::Image<std::span<std::byte>> image, uint32_t item_type,
                                std::string_view contents) {
  int count = 0;
  for (auto it : image) {
    auto [h, p] = it;
    EXPECT_EQ(h->type, ZBI_TYPE_CMDLINE);
    EXPECT_EQ(h->extra, 0);
    std::string_view s(reinterpret_cast<const char*>(p.data()), p.size());
    if (s.find(contents) == 0) {
      count++;
    }
  }
  image.ignore_error();
  EXPECT_EQ(count, 1);
}

TEST_F(DevicetreeBootShimTest, DevicetreeItemWithAlias) {
  std::array<std::byte, 256> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());
  boot_shim::DevicetreeBootShim<DevicetreeItem1> shim("devicetree-boot-shim-test", fdt());
  ASSERT_TRUE(shim.Init());

  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count=1");
}

TEST_F(DevicetreeBootShimTest, DevicetreeItemWithNoAlias) {
  std::array<std::byte, 256> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());
  boot_shim::DevicetreeBootShim<DevicetreeItem2> shim("devicetree-boot-shim-test", fdt());
  ASSERT_TRUE(shim.Init());

  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count-b=2");
}

TEST_F(DevicetreeBootShimTest, MultipleDevicetreeItems) {
  std::array<std::byte, 256> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());
  boot_shim::DevicetreeBootShim<DevicetreeItem1, DevicetreeItem2> shim("devicetree-boot-shim-test",
                                                                       fdt());
  ASSERT_TRUE(shim.Init());

  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count=1");
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count-b=2");
}

TEST_F(DevicetreeBootShimTest, MultipleDevicetreeItemsWithNonDeviceTreeItems) {
  std::array<std::byte, 256> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  ASSERT_TRUE(image.clear().is_ok());
  boot_shim::DevicetreeBootShim<DevicetreeItem1, DevicetreeItem2, NonDeviceTreeItem> shim(
      "devicetree-boot-shim-test", fdt());
  ASSERT_TRUE(shim.Init());

  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count=1");
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count-b=2");
}

TEST_F(DevicetreeBootShimTest, ItemsWithoutMatchingNodes) {
  std::array<std::byte, 256> image_buffer;
  zbitl::Image<std::span<std::byte>> image(image_buffer);
  std::vector<void*> allocs;
  ASSERT_TRUE(image.clear().is_ok());
  // There are no nodes in the synthetic DTB that will match any real matcher, so they will produce
  // NOTHING, but the matchers described in here will still produce items and they will
  // not disturb each other.
  boot_shim::DevicetreeBootShim<
      DevicetreeItem1, DevicetreeItem2, NonDeviceTreeItem, boot_shim::UartItem<>,
      boot_shim::ArmDevicetreePsciItem, boot_shim::ArmDevicetreeGicItem,
      boot_shim::ArmDevicetreeCpuTopologyItem<ArmZeroMpidr>, boot_shim::ArmDevicetreeTimerItem,
      boot_shim::RiscvDevicetreePlicItem, boot_shim::RiscvDevicetreeTimerItem>
      shim("devicetree-boot-shim-test", fdt());
  shim.set_allocator([&allocs](size_t size, size_t alignment, fbl::AllocChecker& ac) -> void* {
    // Custom aligned_alloc since OS X doesnt support it in some versions.
    void* alloc = malloc(size + alignment);
    allocs.push_back(alloc);
    ac.arm(size + alignment, alloc != nullptr);
    return reinterpret_cast<void*>((reinterpret_cast<uintptr_t>(alloc) + alignment) &
                                   ~(alignment - 1));
  });
  ASSERT_TRUE(shim.Init());

  ASSERT_TRUE(shim.AppendItems(image).is_ok());
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count=1");
  CheckZbiHasItemWithContent(image, ZBI_TYPE_CMDLINE, "--visit-count-b=2");
}

struct TestPropertyBuilder {
  static constexpr std::array<uint8_t, 4> EncodeU32Be(uint32_t v) {
    return {
        static_cast<uint8_t>((v >> 24) & 0xff),
        static_cast<uint8_t>((v >> 16) & 0xff),
        static_cast<uint8_t>((v >> 8) & 0xff),
        static_cast<uint8_t>(v & 0xff),
    };
  }

  static void AppendU32Be(std::vector<uint8_t>& out, uint32_t v) {
    const auto bytes = EncodeU32Be(v);
    out.insert(out.end(), bytes.begin(), bytes.end());
  }

  void AddRaw(std::string_view name, std::span<const uint8_t> value) {
    if (!property_block.empty()) {
      AppendU32Be(property_block, 0x00000003);  // FDT_PROP
    }
    const auto name_off = static_cast<uint32_t>(string_block.size());
    string_block.append(name);
    string_block.push_back('\0');

    AppendU32Be(property_block, static_cast<uint32_t>(value.size()));
    AppendU32Be(property_block, name_off);
    property_block.insert(property_block.end(), value.begin(), value.end());
    while ((property_block.size() % sizeof(uint32_t)) != 0) {
      property_block.push_back(0);
    }
  }

  void AddEmpty(std::string_view name) { AddRaw(name, {}); }

  void AddU32(std::string_view name, uint32_t v) { AddRaw(name, EncodeU32Be(v)); }

  void AddString(std::string_view name, std::string_view s) {
    std::vector<uint8_t> bytes(s.begin(), s.end());
    bytes.push_back('\0');
    AddRaw(name, bytes);
  }

  devicetree::Properties Build() const {
    return devicetree::Properties({property_block.data(), property_block.size()}, string_block);
  }

  std::vector<uint8_t> property_block;
  std::string string_block;
};

TEST(DevicetreeIrqResolverTest, RejectsMissingOrZeroInterruptCells) {
  constexpr std::array<uint8_t, 12> kIrqBytes = {0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 4};

  // 1. Direct ancestor `interrupt-controller` missing `#interrupt-cells` or with `0` cells fails.
  for (std::optional<uint32_t> cells : {std::optional<uint32_t>{}, std::optional<uint32_t>{0}}) {
    TestPropertyBuilder ic_builder;
    ic_builder.AddEmpty("interrupt-controller");
    ic_builder.AddString("compatible", "arm,gic-v3");
    if (cells) {
      ic_builder.AddU32("#interrupt-cells", *cells);
    }
    auto ic_props = ic_builder.Build();
    devicetree::PropertyDecoder ic_decoder(ic_props);
    TestPropertyBuilder child_builder;
    auto child_props = child_builder.Build();
    devicetree::PropertyDecoder child_decoder(&ic_decoder, child_props);

    boot_shim::DevicetreeIrqResolver resolver(kIrqBytes);
    auto res = resolver.ResolveIrqController(child_decoder);
    EXPECT_TRUE(res.is_error());
  }

  // 2. `interrupt-parent` phandle target missing `#interrupt-cells` or with `0` cells fails.
  for (std::optional<uint32_t> cells : {std::optional<uint32_t>{}, std::optional<uint32_t>{0}}) {
    TestPropertyBuilder dev_builder;
    dev_builder.AddU32("interrupt-parent", 0x42);
    auto dev_props = dev_builder.Build();
    devicetree::PropertyDecoder dev_decoder(dev_props);

    boot_shim::DevicetreeIrqResolver resolver(kIrqBytes);
    auto first = resolver.ResolveIrqController(dev_decoder);
    ASSERT_TRUE(first.is_ok());
    ASSERT_FALSE(*first);
    ASSERT_TRUE(resolver.NeedsInterruptParent());

    TestPropertyBuilder ic_builder;
    ic_builder.AddU32("phandle", 0x42);
    ic_builder.AddString("compatible", "arm,gic-v3");
    if (cells) {
      ic_builder.AddU32("#interrupt-cells", *cells);
    }
    auto ic_props = ic_builder.Build();
    devicetree::PropertyDecoder ic_decoder(ic_props);

    auto second = resolver.ResolveIrqController(ic_decoder);
    EXPECT_TRUE(second.is_error());
    EXPECT_FALSE(resolver.NeedsInterruptParent());
  }

  constexpr uint32_t kExpectedIrq = 42u;
  constexpr uint32_t kExpectedFlags =
      ZBI_KERNEL_DRIVER_IRQ_FLAGS_LEVEL_TRIGGERED | ZBI_KERNEL_DRIVER_IRQ_FLAGS_POLARITY_HIGH;

  // 3. Direct `interrupt-controller` with valid `#interrupt-cells = <3>` succeeds.
  {
    TestPropertyBuilder ok_builder;
    ok_builder.AddEmpty("interrupt-controller");
    ok_builder.AddString("compatible", "arm,gic-v3");
    ok_builder.AddU32("#interrupt-cells", 3);
    auto ok_props = ok_builder.Build();
    devicetree::PropertyDecoder ok_decoder(ok_props);

    boot_shim::DevicetreeIrqResolver ok_resolver(kIrqBytes);
    auto ok_res = ok_resolver.ResolveIrqController(ok_decoder);
    ASSERT_TRUE(ok_res.is_ok());
    ASSERT_TRUE(*ok_res);
    EXPECT_EQ(ok_resolver.num_entries(), 1u);
    auto cfg = ok_resolver.GetIrqConfig(0);
    EXPECT_EQ(cfg.irq, kExpectedIrq);
    EXPECT_EQ(cfg.flags, kExpectedFlags);
  }

  // 4. `interrupt-parent` phandle target with valid `#interrupt-cells = <3>` succeeds.
  {
    TestPropertyBuilder dev_builder;
    dev_builder.AddU32("interrupt-parent", 0x42);
    auto dev_props = dev_builder.Build();
    devicetree::PropertyDecoder dev_decoder(dev_props);

    boot_shim::DevicetreeIrqResolver resolver(kIrqBytes);
    auto first = resolver.ResolveIrqController(dev_decoder);
    ASSERT_TRUE(first.is_ok());
    ASSERT_FALSE(*first);
    ASSERT_TRUE(resolver.NeedsInterruptParent());

    TestPropertyBuilder ic_builder;
    ic_builder.AddU32("phandle", 0x42);
    ic_builder.AddString("compatible", "arm,gic-v3");
    ic_builder.AddU32("#interrupt-cells", 3);
    auto ic_props = ic_builder.Build();
    devicetree::PropertyDecoder ic_decoder(ic_props);

    auto second = resolver.ResolveIrqController(ic_decoder);
    ASSERT_TRUE(second.is_ok());
    ASSERT_TRUE(*second);
    EXPECT_FALSE(resolver.NeedsInterruptParent());
    EXPECT_EQ(resolver.num_entries(), 1u);
    auto cfg = resolver.GetIrqConfig(0);
    EXPECT_EQ(cfg.irq, kExpectedIrq);
    EXPECT_EQ(cfg.flags, kExpectedFlags);
  }
}

TEST(DevicetreeIrqResolverTest, ValidatesGicIrqTypeAndBounds) {
  auto resolve_one = [](uint32_t type, uint32_t offset, uint32_t flags) {
    std::vector<uint8_t> irq_bytes;
    TestPropertyBuilder::AppendU32Be(irq_bytes, type);
    TestPropertyBuilder::AppendU32Be(irq_bytes, offset);
    TestPropertyBuilder::AppendU32Be(irq_bytes, flags);

    TestPropertyBuilder ic_builder;
    ic_builder.AddEmpty("interrupt-controller");
    ic_builder.AddString("compatible", "arm,gic-v3");
    ic_builder.AddU32("#interrupt-cells", 3);
    auto ic_props = ic_builder.Build();
    devicetree::PropertyDecoder ic_decoder(ic_props);

    boot_shim::DevicetreeIrqResolver resolver(irq_bytes);
    auto res = resolver.ResolveIrqController(ic_decoder);
    EXPECT_TRUE(res.is_ok());
    EXPECT_TRUE(*res);
    return resolver.GetIrqConfig(0);
  };

  // Unknown GIC interrupt type (`2`) is rejected (GetGicIrq returns std::nullopt -> {0, 0}).
  auto bad_type = resolve_one(2, 0, 4);
  EXPECT_EQ(bad_type.irq, 0u);
  EXPECT_EQ(bad_type.flags, 0u);

  // SPI offset upper bound: 987 -> INTID 1019 (valid), 988 -> out of range (rejected).
  auto max_spi = resolve_one(0, 987, 4);
  EXPECT_EQ(max_spi.irq, 1019u);
  auto bad_spi = resolve_one(0, 988, 4);
  EXPECT_EQ(bad_spi.irq, 0u);
  EXPECT_EQ(bad_spi.flags, 0u);

  // PPI offset upper bound: 15 -> INTID 31 (valid), 16 -> out of range (rejected).
  auto max_ppi = resolve_one(1, 15, 4);
  EXPECT_EQ(max_ppi.irq, 31u);
  auto bad_ppi = resolve_one(1, 16, 4);
  EXPECT_EQ(bad_ppi.irq, 0u);
  EXPECT_EQ(bad_ppi.flags, 0u);
}

}  // namespace
