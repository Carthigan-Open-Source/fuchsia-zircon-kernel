// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <stddef.h>

#include <iterator>

#include <hwreg/asm.h>
#include <phys/runtime/arm64/info.h>

int main(int argc, char** argv) {
  return hwreg::AsmHeader()  //
      .Macro("ARCH_PHYS_INFO_SMCCC_USE_HVC", offsetof(ArchPhysInfo, smccc_use_hvc))
      .Macro("ARCH_PHYS_INFO_SMCCC_DISABLED", offsetof(ArchPhysInfo, smccc_disabled))
      .Macro("ARCH_PHYS_INFO_PSCI_RESET_REGISTERS", offsetof(ArchPhysInfo, psci_reset_registers))
      .Macro("ARCH_PHYS_INFO_PSCI_RESET_REGISTERS_COUNT",
             std::size(ArchPhysInfo{}.psci_reset_registers))
      .Main(argc, argv);
}
