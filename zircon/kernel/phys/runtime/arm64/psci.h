// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_RUNTIME_ARM64_PSCI_H_
#define ZIRCON_KERNEL_PHYS_RUNTIME_ARM64_PSCI_H_

#include <lib/arch/arm64/smccc.h>
#include <lib/zbi-format/driver-config.h>
#include <stdint.h>

// Zero means disabled so .bss initialization leaves reset disabled from the
// very first instruction.
enum class ArmPsciResetMode : uint8_t {
  kDisabled = 0,
  kSmc,
  kHvc,
};

struct ArmPsciResetState {
  uint64_t regs[arch::kArmPsciRegisters] = {};
  ArmPsciResetMode mode = ArmPsciResetMode::kDisabled;
};

struct ArchInitInfo;

ArchInitInfo ArmPsciSetup(const zbi_dcfg_arm_psci_driver_t* cfg);

// Defined in assembly (psci.S).  Reads only gArmPsciReset and does not touch
// the stack.  Traps with `brk #0` if reset has not been published yet.
extern "C" [[noreturn]] void ArmPsciReset();

#endif  // ZIRCON_KERNEL_PHYS_RUNTIME_ARM64_PSCI_H_
