// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-shim/devicetree.h>
#include <lib/devicetree/devicetree.h>
#include <lib/devicetree/matcher.h>

#include <algorithm>
#include <limits>
#include <type_traits>

namespace boot_shim {

namespace {

template <size_t Index>
std::optional<uint64_t> GetAddress(devicetree::RegProperty& reg,
                                   const devicetree::PropertyDecoder& decoder) {
  if (reg.size() <= Index) {
    return std::nullopt;
  }

  std::optional base_addr = reg[Index].address();
  if (!base_addr) {
    return std::nullopt;
  }

  // There should be a non zero address region where the registers are.
  std::optional size = reg[Index].size();
  if (!size || *size == 0) {
    return std::nullopt;
  }

  return decoder.TranslateAddress(*base_addr);
}

uint32_t GetUint32(const devicetree::PropertyDecoder& decoder, const char* name,
                   uint32_t default_value = 0) {
  std::optional<devicetree::PropertyValue> prop = decoder.FindProperties(name)[0];
  std::optional<uint32_t> maybe_value = prop ? prop->AsUint32() : std::nullopt;
  return maybe_value.value_or(default_value);
}

}  // namespace

zbi_dcfg_arm_smmu_irq_t ArmDevicetreeSmmuItem::ToSmmuIrq(
    const DevicetreeIrqResolver::IrqConfig& config) {
  // The GIC SPI range is INTID [32, 1020). An SMMU's interrupts are SPIs.
  if (config.irq < 32 || config.irq >= 1020) {
    return {};
  }
  // `zbi_dcfg_arm_smmu_irq_t::flags` are the trigger flags as a devicetree gives them.
  uint32_t flags = 0;
  // NOLINTBEGIN(bugprone-signed-bitwise): Zither bits macros shift by signed int.
  const bool low = (config.flags & ZBI_KERNEL_DRIVER_IRQ_FLAGS_POLARITY_LOW) != 0;
  if ((config.flags & ZBI_KERNEL_DRIVER_IRQ_FLAGS_EDGE_TRIGGERED) != 0) {
    flags = low ? ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE : ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE;
  } else if ((config.flags & ZBI_KERNEL_DRIVER_IRQ_FLAGS_LEVEL_TRIGGERED) != 0) {
    flags = low ? ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW : ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH;
  }
  // NOLINTEND(bugprone-signed-bitwise)
  return {.num = config.irq, .flags = flags};
}

void ArmDevicetreeSmmuItem::SetIrqs(size_t index) {
  zbi_dcfg_arm_smmu_v2_driver_t& item = data_[index];
  const DevicetreeIrqResolver& resolver = irq_resolvers_[index];

  constexpr size_t max = std::extent_v<decltype(item.irqs)>;
  static_assert(max <= std::numeric_limits<uint32_t>::max());
  const size_t irq_cnt = resolver.num_entries();
  if (irq_cnt > max) {
    Log("WARNING - Too many interrupts (%zu > %zu) for SMMU @0x%08" PRIx64 "\n", irq_cnt, max,
        item.mmio_phys);
    // Fall through to register however many we can.
  }
  item.irq_cnt = static_cast<uint32_t>(std::min(irq_cnt, max));

  // (`global_irq_cnt` has held "#global-interrupts" since the node was parsed.)
  if (item.global_irq_cnt > item.irq_cnt) {
    Log("WARNING - Too many global interrupts (%" PRIu32 " > %" PRIu32 ") for SMMU @0x%08" PRIx64
        "\n",
        item.global_irq_cnt, item.irq_cnt, item.mmio_phys);
    item.global_irq_cnt = item.irq_cnt;
  }

  for (uint32_t i = 0; i < item.irq_cnt; ++i) {
    // Note: if we detect something fishy about an entry in the interrupt
    // list, leave the irq number and flags as zero (indicating an invalid
    // interrupt), but do not repack the array. The specific position of the
    // interrupts in the array determine which interrupts are global
    // interrupts vs. context bank interrupts, and which context bank a CB
    // interrupt is matched to.
    const zbi_dcfg_arm_smmu_irq_t irq = ToSmmuIrq(resolver.GetIrqConfig(i));
    if (irq.num == 0) {
      Log("WARNING - Skipping irq ndx #%" PRIu32 " with bad IRQ number in SMMU @0x%08" PRIx64
          "; the kernel will reject this SMMU if this IRQ is used and its mode is not `disabled`\n",
          i, item.mmio_phys);
      continue;
    }
    if (irq.flags == 0) {
      Log("WARNING - Irq ndx #%" PRIu32 " has bad trigger flags in SMMU @0x%08" PRIx64
          "; the kernel will reject this SMMU if this IRQ is used and its mode is not `disabled`\n",
          i, item.mmio_phys);
      continue;
    }
    item.irqs[i] = irq;
  }
}

void ArmDevicetreeSmmuItem::ResolvePendingIrqs(const devicetree::PropertyDecoder& decoder) {
  for (size_t i = 0; i < irq_resolvers_.size() && unresolved_irqs_ > 0; ++i) {
    DevicetreeIrqResolver& resolver = irq_resolvers_[i];
    if (!resolver.NeedsInterruptParent()) {
      continue;
    }
    auto result = resolver.ResolveIrqController(decoder);
    if (result.is_error()) {
      Log("WARNING - Failed to resolve interrupt controller for SMMU @0x%08" PRIx64 "\n",
          data_[i].mmio_phys);
      data_[i].global_irq_cnt = 0;
      --unresolved_irqs_;
    } else if (*result) {
      SetIrqs(i);
      --unresolved_irqs_;
    }
  }
}

devicetree::ScanState ArmDevicetreeSmmuItem::OnNode(const devicetree::NodePath& path,
                                                    const devicetree::PropertyDecoder& decoder) {
  if (std::optional state =
          PrepareOnNode(*this, decoder, "SMMU parser is missing its allocator!")) {
    return *state;
  }

  // Check to see if this node is an SMMU node.
  std::optional compatible =
      decoder.FindAndDecodeProperty<&devicetree::PropertyValue::AsStringList>("compatible");

  if (!compatible ||
      std::find_first_of(compatible->begin(), compatible->end(), kCompatibleDevices.begin(),
                         kCompatibleDevices.end()) == compatible->end()) {
    return devicetree::ScanState::kActive;
  }

  // Which version of the architecture this is, only the tree can say, and the kernel has no
  // driver for an SMMUv1: see `kSmmuV1CompatibleDevices`. Said once, on the first pass.
  if (std::find_first_of(compatible->begin(), compatible->end(), kSmmuV1CompatibleDevices.begin(),
                         kSmmuV1CompatibleDevices.end()) != compatible->end()) {
    if (pass_cnt_ == 0) {
      const std::string_view name = path.back();
      Log("WARNING - The SMMU at \"%.*s\" is an SMMUv1, which is not supported. It will not be "
          "used, and DMA by the devices behind it is not managed.\n",
          static_cast<int>(name.size()), name.data());
    }
    return devicetree::ScanState::kDoneWithSubtree;
  }
  // Look for the base address register definition.  This is an _absolute_
  // minimum for this node to be a valid SMMU.
  auto [reg, phandle] = decoder.FindProperties("reg", "phandle");
  std::optional<devicetree::RegProperty> reg_prop = reg ? reg->AsReg(decoder) : std::nullopt;
  if (!reg_prop || reg_prop->size() < 1) {
    OnError("SMMU `reg` property is missing, malformed or empty.\n");
    return devicetree::ScanState::kDoneWithSubtree;
  }

  std::optional<uint64_t> base_address = GetAddress<0>(*reg_prop, decoder);
  if (!base_address) {
    OnError("Failed to parse base address for SMMU.\n");
    return devicetree::ScanState::kDoneWithSubtree;
  }

  // We found a valid SMMU node.  If this is our first pass, just bump our counter
  // and let the device tree scanner know that we are done with this subtree.
  if (pass_cnt_ == 0) {
    ++smmu_cnt_;
    return devicetree::ScanState::kDoneWithSubtree;
  }

  // Looks like this is the second pass.  This time, parse all of our
  // interesting info into the structures we allocated at the end of the first
  // pass.
  ZX_DEBUG_ASSERT(pass_cnt_ == 1);
  ZX_DEBUG_ASSERT(smmu_cnt_ < data_.size());
  const size_t index = smmu_cnt_++;
  zbi_dcfg_arm_smmu_v2_driver_t& item = data_[index];

  // Start by recording our base address.
  item.mmio_phys = *base_address;
  if (std::optional size = (*reg_prop)[0].size(); size && *size != 0) {
    (*mmio_observer_)(MmioRange{.address = *base_address, .size = static_cast<size_t>(*size)});
  }

  // Look for the optional tags which instruct our driver to limit the number of
  // context banks and SMRs to use in operation.
  item.num_context_banks_override = GetUint32(decoder, "qcom,num-context-banks-override");
  item.num_smr_override = GetUint32(decoder, "qcom,num-smr-override");

  // Record MMU-500 identity from `compatible`: no SMMUv2 ID register distinguishes MMU-500 from
  // other SMMUv2 implementations whose IMPLEMENTATION DEFINED `SMMU_sACR` and `SMMU_CBn_ACTLR`
  // bits mean something else.
  if (std::find_first_of(compatible->begin(), compatible->end(), kMmu500CompatibleDevices.begin(),
                         kMmu500CompatibleDevices.end()) != compatible->end()) {
    item.params.flags |= ZBI_ARM_SMMU_V2_FLAGS_MMU_500;
  }
  // Now figure out which interrupts we have been assigned. They are numbered by the node's
  // interrupt controller, which may be a node we only come to later: `SetIrqs` fills them in
  // when it is known.
  if (auto [interrupts] = decoder.FindProperties("interrupts"); interrupts) {
    item.global_irq_cnt = GetUint32(decoder, "#global-interrupts", 1);
    DevicetreeIrqResolver& resolver = irq_resolvers_[index];
    resolver = DevicetreeIrqResolver(interrupts->AsBytes());
    auto result = resolver.ResolveIrqController(decoder);
    if (result.is_ok() && *result) {
      SetIrqs(index);
    } else if (result.is_ok() && resolver.NeedsInterruptParent()) {
      ++unresolved_irqs_;
    } else {
      Log("WARNING - Failed to resolve interrupt controller for SMMU @0x%08" PRIx64 "\n",
          item.mmio_phys);
      item.global_irq_cnt = 0;
    }
  } else {
    Log("WARNING - No interrupts for SMMU @0x%08" PRIx64 "\n", item.mmio_phys);
  }

  // Finally, determine if we have any "handoff" SMR values.
  auto [handoff_smrs] = decoder.FindProperties("qcom,handoff-smrs");
  if (handoff_smrs) {
    using SmrElement = devicetree::PropEncodedArrayElement<2>;
    using SmrArray = devicetree::PropEncodedArray<SmrElement>;
    constexpr size_t kEntryBytes = 2 * sizeof(uint32_t);
    const devicetree::ByteView bytes = handoff_smrs->AsBytes();
    if (bytes.size() % kEntryBytes != 0) {
      Log("WARNING - Ignoring malformed qcom,handoff-smrs (%zu bytes) in SMMU @0x%08" PRIx64 "\n",
          bytes.size(), item.mmio_phys);
    } else {
      SmrArray smrs = SmrArray{bytes, 1, 1};
      constexpr size_t max = std::extent_v<decltype(item.handoff_smrs)>;
      static_assert(max <= std::numeric_limits<uint32_t>::max());

      if (smrs.size() > max) {
        Log("WARNING - Too many handoff SMRs (%zu > %zu) for SMMU @0x%08" PRIx64 "\n", smrs.size(),
            max, item.mmio_phys);
      }

      uint32_t found_smrs{0};
      const uint32_t parse_smr_cnt = static_cast<uint32_t>(std::min(smrs.size(), max));
      for (uint32_t i = 0; i < parse_smr_cnt; ++i) {
        // Each field is one 32-bit cell, so both elements are always engaged.
        const std::optional<uint64_t> maybe_value = smrs[i][0];
        const std::optional<uint64_t> maybe_mask = smrs[i][1];
        ZX_ASSERT(maybe_value && maybe_mask);
        const uint32_t value = static_cast<uint32_t>(*maybe_value);
        const uint32_t mask = static_cast<uint32_t>(*maybe_mask);

        if ((value > 0xFFFF) || (mask > 0xFFFF)) {
          Log("WARNING - Skipping bad handoff-SMR #%" PRIu32 " (0x%08" PRIx32 "/0x%08" PRIx32
              ") in SMMU @0x%08" PRIx64 "\n",
              i, value, mask, item.mmio_phys);
          continue;
        }

        item.handoff_smrs[found_smrs++] = (value & 0xFFFFu) | (mask << 16u);
      }
      item.handoff_smr_cnt = found_smrs;
    }
  }

  // We are done with this SMMU now, we don't need to continue to parse anything
  // underneath here.
  return devicetree::ScanState::kDoneWithSubtree;
}

devicetree::ScanState ArmDevicetreeSmmuItem::OnScan() {
  // If we just finished the first pass, then we are done if we didn't find any
  // SMMUs during the scanning pass, or if we cannot manage to allocate the
  // memory we will need for them.
  if (++pass_cnt_ == 1) {
    if (!smmu_cnt_) {
      return devicetree::ScanState::kDone;
    }

    const uint32_t count = smmu_cnt_;
    // Success or failure, it is time to reset our counter.  On failure, we will be done and should
    // report that we have 0 successfully parsed SMMUs.  On success, we are about to begin our
    // second pass and will use this field to keep track of which SMMU instance we are parsing at
    // any given point in time.
    smmu_cnt_ = 0;
    fbl::AllocChecker ac;
    auto data = Allocate<zbi_dcfg_arm_smmu_v2_driver_t>(count, ac);
    if (!ac.check() || data.empty()) {
      return devicetree::ScanState::kDone;
    }
    fbl::AllocChecker resolvers_ac;
    auto resolvers = Allocate<DevicetreeIrqResolver>(count, resolvers_ac);
    if (!resolvers_ac.check() || resolvers.empty()) {
      return devicetree::ScanState::kDone;
    }
    data_ = data;
    irq_resolvers_ = resolvers;
    return devicetree::ScanState::kActive;
  }

  // The second pass has parsed every SMMU. A third is only needed if one of them names, by
  // phandle, an interrupt controller which came before it in the tree.
  if (pass_cnt_ == 2 && unresolved_irqs_ > 0) {
    return devicetree::ScanState::kActive;
  }

  for (size_t i = 0; i < irq_resolvers_.size(); ++i) {
    if (irq_resolvers_[i].NeedsInterruptParent()) {
      Log("WARNING - Failed to resolve interrupt controller for SMMU @0x%08" PRIx64 "\n",
          data_[i].mmio_phys);
      data_[i].global_irq_cnt = 0;
    }
  }
  unresolved_irqs_ = 0;
  return devicetree::ScanState::kDone;
}

fit::result<ArmDevicetreeSmmuItem::DataZbi::Error> ArmDevicetreeSmmuItem::AppendItems(
    DataZbi& zbi) const {
  if (data_.size()) {
    auto result = zbi.Append(
        {
            .type = ZBI_TYPE_KERNEL_DRIVER,
            .extra = ZBI_KERNEL_DRIVER_ARM_SMMU_V2,
        },
        std::as_bytes(data_));

    if (!result.is_ok()) {
      return result.take_error();
    }
  }
  return fit::ok();
}

}  // namespace boot_shim
