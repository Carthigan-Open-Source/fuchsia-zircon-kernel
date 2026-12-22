// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <stddef.h>

#include <iterator>

#include <hwreg/asm.h>

#include "psci.h"

int main(int argc, char** argv) {
  return hwreg::AsmHeader()  //
      .Macro("ARM_PSCI_RESET_REGS_OFFSET", offsetof(ArmPsciResetState, regs))
      .Macro("ARM_PSCI_RESET_REGS_COUNT", std::size(ArmPsciResetState{}.regs))
      .Macro("ARM_PSCI_RESET_MODE_OFFSET", offsetof(ArmPsciResetState, mode))
      .Macro("ARM_PSCI_RESET_MODE_DISABLED", ArmPsciResetMode::kDisabled)
      .Macro("ARM_PSCI_RESET_MODE_SMC", ArmPsciResetMode::kSmc)
      .Macro("ARM_PSCI_RESET_MODE_HVC", ArmPsciResetMode::kHvc)
      .Main(argc, argv);
}
