// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-shim/devicetree.h>
#include <lib/devicetree/devicetree.h>
#include <lib/devicetree/matcher.h>

#include <algorithm>
#include <cinttypes>
#include <cstring>
#include <limits>
#include <new>
#include <string_view>
#include <type_traits>

namespace boot_shim {

void ArmDevicetreeSmmuV3Item::SetIrqs(size_t index) {
  zbi_dcfg_arm_smmu_v3_driver_t& item = data_[index];
  const PendingIrqs& pending = pending_irqs_[index];

  // They are told apart by name, not by position.
  std::optional names = devicetree::PropertyValue(pending.names).AsStringList();
  if (!names) {
    Log("WARNING - Failed to find the named interrupts of SMMUv3 @0x%08" PRIx64 "\n",
        item.mmio_phys);
    return;
  }

  const size_t irq_cnt = pending.resolver.num_entries();
  size_t i = 0;
  for (std::string_view name : *names) {
    if (i >= irq_cnt) {
      Log("WARNING - More interrupt names than interrupts for SMMUv3 @0x%08" PRIx64 "\n",
          item.mmio_phys);
      break;
    }
    const zbi_dcfg_arm_smmu_irq_t irq =
        ArmDevicetreeSmmuItem::ToSmmuIrq(pending.resolver.GetIrqConfig(i));
    ++i;

    zbi_dcfg_arm_smmu_irq_t* target = nullptr;
    bool combined = false;
    if (name == "eventq") {
      target = &item.eventq_irq;
    } else if (name == "gerror") {
      target = &item.gerror_irq;
    } else if (name == "combined") {
      target = &item.eventq_irq;
      combined = true;
    } else {
      // "priq" and "cmdq-sync": not used.
      continue;
    }

    if (irq.num == 0) {
      Log("WARNING - Skipping interrupt \"%.*s\" with bad IRQ number in SMMUv3 @0x%08" PRIx64
          "; the kernel will reject this SMMU unless this IRQ is superseded or its mode is "
          "`disabled`\n",
          static_cast<int>(name.size()), name.data(), item.mmio_phys);
      continue;
    }
    if (irq.flags == 0) {
      Log("WARNING - Interrupt \"%.*s\" has bad trigger flags in SMMUv3 @0x%08" PRIx64
          "; the kernel will reject this SMMU unless this IRQ is superseded or its mode is "
          "`disabled`\n",
          static_cast<int>(name.size()), name.data(), item.mmio_phys);
      continue;
    }
    if (combined) {
      item.eventq_irq = irq;
      item.gerror_irq = {};
      item.flags |= ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ;
      break;
    }
    *target = irq;
  }
}

void ArmDevicetreeSmmuV3Item::ResolvePendingIrqs(const devicetree::PropertyDecoder& decoder) {
  for (size_t i = 0; i < pending_irqs_.size() && unresolved_irqs_ > 0; ++i) {
    DevicetreeIrqResolver& resolver = pending_irqs_[i].resolver;
    if (!resolver.NeedsInterruptParent()) {
      continue;
    }
    auto result = resolver.ResolveIrqController(decoder);
    if (result.is_error()) {
      Log("WARNING - Failed to resolve interrupt controller for SMMUv3 @0x%08" PRIx64 "\n",
          data_[i].mmio_phys);
      --unresolved_irqs_;
    } else if (*result) {
      SetIrqs(i);
      --unresolved_irqs_;
    }
  }
}

devicetree::ScanState ArmDevicetreeSmmuV3Item::OnNode(const devicetree::NodePath& path,
                                                      const devicetree::PropertyDecoder& decoder) {
  if (std::optional state = ArmDevicetreeSmmuItem::PrepareOnNode(
          *this, decoder, "SMMUv3 parser is missing its allocator!")) {
    return *state;
  }

  // Check to see if this node is an SMMUv3 node.
  std::optional compatible =
      decoder.FindAndDecodeProperty<&devicetree::PropertyValue::AsStringList>("compatible");

  if (!compatible ||
      std::find_first_of(compatible->begin(), compatible->end(), kCompatibleDevices.begin(),
                         kCompatibleDevices.end()) == compatible->end()) {
    return devicetree::ScanState::kActive;
  }

  // Look for the base address register definition.  This is an _absolute_
  // minimum for this node to be a valid SMMU.
  auto [reg] = decoder.FindProperties("reg");
  if (!reg) {
    OnError("SMMUv3 `reg` property is missing.\n");
    return devicetree::ScanState::kDoneWithSubtree;
  }

  auto reg_prop = reg->AsReg(decoder);
  if (!reg_prop || reg_prop->size() < 1) {
    OnError("SMMUv3 `reg` property is malformed or empty.\n");
    return devicetree::ScanState::kDoneWithSubtree;
  }

  // zbi_dcfg_arm_smmu_v3_driver_t describes a 128 KiB two-page register frame
  // (Page 0 + Page 1, 64 KiB each).
  constexpr uint64_t kMinRegSize = 0x20000;
  std::optional<uint64_t> base_address;
  std::optional<uint64_t> reg_size;
  if (std::optional reg_addr = (*reg_prop)[0].address(); reg_addr) {
    if (std::optional size = (*reg_prop)[0].size(); size && *size >= kMinRegSize) {
      base_address = decoder.TranslateAddress(*reg_addr);
      reg_size = size;
    }
  }
  if (!base_address || !reg_size) {
    OnError("Failed to parse base address for SMMUv3.\n");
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
  zbi_dcfg_arm_smmu_v3_driver_t& item = data_[index];

  // Start by recording our base address.
  item.mmio_phys = *base_address;
  (*mmio_observer_)(MmioRange{.address = *base_address, .size = static_cast<size_t>(*reg_size)});

  // Now figure out which interrupts we have been assigned. They are numbered by the node's
  // interrupt controller, which may be a node we only come to later: `SetIrqs` fills them in
  // when it is known.
  // Resolve wired GIC SPIs named in `interrupts` + `interrupt-names`. If a node uses
  // `interrupts-extended`, MSIs only, or a board-specific interrupt aggregator that
  // `DevicetreeIrqResolver` does not decode, the item is still emitted with zeroed IRQ
  // descriptors: it is harmless while the SMMU stays in the default `disabled` mode, allows board
  // boot shims to patch `items()` before ZBI handoff, and is rejected (`ZX_ERR_INVALID_ARGS`) by
  // the kernel if `passthru` or `enforced` mode is requested without valid IRQs.
  auto [interrupts, interrupt_names] = decoder.FindProperties("interrupts", "interrupt-names");
  if (interrupts && interrupt_names) {
    PendingIrqs& pending = pending_irqs_[index];
    pending.resolver = DevicetreeIrqResolver(interrupts->AsBytes());
    pending.names = interrupt_names->AsBytes();
    auto result = pending.resolver.ResolveIrqController(decoder);
    if (result.is_ok() && *result) {
      SetIrqs(index);
    } else if (result.is_ok() && pending.resolver.NeedsInterruptParent()) {
      ++unresolved_irqs_;
    } else {
      Log("WARNING - Failed to resolve interrupt controller for SMMUv3 @0x%08" PRIx64 "\n",
          item.mmio_phys);
    }
  } else {
    Log("WARNING - Failed to find the named interrupts of SMMUv3 @0x%08" PRIx64 "\n",
        item.mmio_phys);
  }

  // We are done with this SMMU now, we don't need to continue to parse anything
  // underneath here.
  return devicetree::ScanState::kDoneWithSubtree;
}

devicetree::ScanState ArmDevicetreeSmmuV3Item::OnScan() {
  // If we just finished the first pass, then we are done if we didn't find any
  // SMMUs during the scanning pass, or if we cannot manage to allocate the
  // memory we will need for them.
  if (++pass_cnt_ == 1) {
    if (!smmu_cnt_) {
      return devicetree::ScanState::kDone;
    }

    fbl::AllocChecker ac;
    const size_t alloc_size = sizeof(zbi_dcfg_arm_smmu_v3_driver_t) * smmu_cnt_;
    auto* alloc = static_cast<zbi_dcfg_arm_smmu_v3_driver_t*>(
        (*allocator_)(alloc_size, alignof(zbi_dcfg_arm_smmu_v3_driver_t), ac));
    const uint32_t count = smmu_cnt_;
    // Success or failure, it is time to reset our counter.  On failure, we will be done and should
    // report that we have 0 successfully parsed SMMUs.  On success, we are about to begin our
    // second pass and will use this field to keep track of which SMMU instance we are parsing at
    // any given point in time.
    smmu_cnt_ = 0;
    if (!ac.check() || !alloc) {
      OnError("SMMUv3 allocation failed.");
      return devicetree::ScanState::kDone;
    }
    std::memset(alloc, 0, alloc_size);

    fbl::AllocChecker pending_ac;
    auto* pending = static_cast<PendingIrqs*>(
        (*allocator_)(sizeof(PendingIrqs) * count, alignof(PendingIrqs), pending_ac));
    if (!pending_ac.check() || !pending) {
      OnError("SMMUv3 allocation failed.");
      return devicetree::ScanState::kDone;
    }
    for (uint32_t i = 0; i < count; ++i) {
      new (&pending[i]) PendingIrqs();
    }
    data_ = std::span<zbi_dcfg_arm_smmu_v3_driver_t>(alloc, count);
    pending_irqs_ = std::span<PendingIrqs>(pending, count);
    return devicetree::ScanState::kActive;
  }

  // The second pass has parsed every SMMU. A third is only needed if one of them names, by
  // phandle, an interrupt controller which came before it in the tree.
  if (pass_cnt_ == 2 && unresolved_irqs_ > 0) {
    return devicetree::ScanState::kActive;
  }

  for (size_t i = 0; i < pending_irqs_.size(); ++i) {
    if (pending_irqs_[i].resolver.NeedsInterruptParent()) {
      Log("WARNING - Failed to resolve interrupt controller for SMMUv3 @0x%08" PRIx64 "\n",
          data_[i].mmio_phys);
    }
  }
  unresolved_irqs_ = 0;
  return devicetree::ScanState::kDone;
}

fit::result<ArmDevicetreeSmmuV3Item::DataZbi::Error> ArmDevicetreeSmmuV3Item::AppendItems(
    DataZbi& zbi) const {
  if (!data_.empty()) {
    auto result = zbi.Append(
        {
            .type = ZBI_TYPE_KERNEL_DRIVER,
            .extra = ZBI_KERNEL_DRIVER_ARM_SMMU_V3,
        },
        std::as_bytes(data_));

    if (!result.is_ok()) {
      return result.take_error();
    }
  }
  return fit::ok();
}

}  // namespace boot_shim
