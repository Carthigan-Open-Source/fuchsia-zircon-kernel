// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "psci.h"

#include <lib/arch/arm64/smccc.h>
#include <lib/arch/arm64/system.h>
#include <lib/boot-options/arm64.h>
#include <lib/boot-options/boot-options.h>
#include <lib/zbi-format/driver-config.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <zircon/assert.h>

#include <ktl/array.h>
#include <phys/runtime/arm64/smccc.h>
#include <phys/runtime/init-info.h>
#include <phys/runtime/main.h>

#include <ktl/enforce.h>

extern "C" {

// Read directly by ArmPsciReset() in psci.S.
constinit ArmPsciResetState gArmPsciReset;

}  // extern "C"

namespace {

constexpr uint64_t kReset2 = static_cast<uint64_t>(arch::ArmSmcccFunction::kPsciSystemReset2);

}  // namespace

ArchInitInfo ArmPsciSetup(const zbi_dcfg_arm_psci_driver_t* cfg) {
  if (!cfg) {
    printf("%s: No ZBI_KERNEL_DRIVER_ARM_PSCI item found in ZBI.  Early PSCI disabled.\n",
           ProgramName());
    return {.smccc_disabled = true};
  }

  const bool use_hvc = cfg->use_hvc && arch::ArmCurrentEl::Read().el() < 2;
  ArchInitInfo info = {.smccc_use_hvc = use_hvc};

  const uint64_t* reset_args = nullptr;
  const Arm64PhysPsciReset psci_reset =
      rust_boot_options_arm64_phys_psci_reset(rust_boot_options_get());
  switch (psci_reset) {
    case Arm64PhysPsciReset::kDisabled:
      info.smccc_disabled = true;
      printf("%s: Early PSCI disabled by boot option.\n", ProgramName());
      return info;
    case Arm64PhysPsciReset::kShutdown:
      reset_args = cfg->shutdown_args;
      break;
    case Arm64PhysPsciReset::kReboot:
      reset_args = cfg->reboot_args;
      break;
    case Arm64PhysPsciReset::kRebootBootloader:
      reset_args = cfg->reboot_bootloader_args;
      break;
    case Arm64PhysPsciReset::kRebootRecovery:
      reset_args = cfg->reboot_recovery_args;
      break;
    default:
      ZX_PANIC("impossible phys_psci_reset value %#x", static_cast<uint32_t>(psci_reset));
  }

  const arch::ArmSmcccConduit conduit =
      use_hvc ? arch::ArmSmcccConduit::kHvc : arch::ArmSmcccConduit::kSmc;

  ktl::array<uint64_t, arch::kArmPsciRegisters> reset_regs = {
      static_cast<uint64_t>(arch::ArmSmcccFunction::kPsciSystemReset),
      reset_args[0],
      reset_args[1],
      reset_args[2],
  };

  // Probe firmware before publishing gArmPsciReset so a fault during probing
  // leaves panic reset disabled.
  const arch::ArmSmcccVersion version = arch::ArmSmcccVersionResult(
      ArmSmcccCall(conduit, arch::ArmSmcccFunction::kPsciPsciVersion), {0, 0});
  const bool have_psci_features = version.major >= 1;
  const bool have_reset2 =
      have_psci_features &&
      ArmSmcccCall(conduit, arch::ArmSmcccFunction::kPsciPsciFeatures, kReset2) == 0;
  if (have_reset2) {
    reset_regs.front() = kReset2;
  }

  info.have_psci_features = have_psci_features;
  info.smccc_disabled = false;

  ZX_ASSERT(gArmPsciReset.mode == ArmPsciResetMode::kDisabled);
  for (size_t i = 0; i < reset_regs.size(); ++i) {
    gArmPsciReset.regs[i] = reset_regs[i];
  }
  gArmPsciReset.mode =
      conduit == arch::ArmSmcccConduit::kHvc ? ArmPsciResetMode::kHvc : ArmPsciResetMode::kSmc;

  const char* insn = use_hvc ? "HVC" : "SMC";
  const char* cmd = have_reset2 ? "RESET2" : "RESET";
  printf("%s: Early PSCI via %s insn and %s with arguments: {%#zx, %#zx, %#zx}\n", ProgramName(),
         insn, cmd, reset_regs[1], reset_regs[2], reset_regs[3]);
  return info;
}
