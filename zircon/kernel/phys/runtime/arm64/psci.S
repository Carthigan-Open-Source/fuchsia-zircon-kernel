// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/arm64/exception-asm.h>
#include <lib/arch/asm.h>
#include "psci-asm.h"

.macro smccc_call_fn name, insn
.function \name, global
  .prologue.shadow_call_sp
  .prologue.fp

  \insn #0

  .epilogue.fp
  .epilogue.shadow_call_sp
  ret
.end_function
.endm

// extern "C" uint64_t ArmSmcCall(...);
// extern "C" uint64_t ArmHvcCall(...);
//
// This is called with argument registers x0, x1, x2, and x3 set.
// It returns only a single uint64_t value in x0.
smccc_call_fn ArmSmcCall, smc
smccc_call_fn ArmHvcCall, hvc

// extern "C" [[noreturn]] void ArmPsciReset();
//
// This is called with no arguments and does not touch the stack.
// It reads only gArmPsciReset and can never return.
.function ArmPsciReset, global
  adr_global x16, gArmPsciReset
  ldrb w17, [x16, #ARM_PSCI_RESET_MODE_OFFSET]
#if ARM_PSCI_RESET_MODE_DISABLED != 0
#error "ARM_PSCI_RESET_MODE_DISABLED must be 0"
#endif
  cbz w17, .Lfail

  // Reset the exception vector base address registers in hopes that this will
  // cause any exceptions to lead to a hardware reset rather than a loop back
  // through the exception.S handler code.  There's not really much hope
  // without FEAT_DOUBLEFAULT, but the failure mode might be less confusing.
  msr_vbar_elx x0, xzr

  // Copy in all four SMCCC argument registers.
#if ARM_PSCI_RESET_REGS_COUNT != 4
#error "ArmPsciResetState::regs has unexpected size"
#endif
  ldp x0, x1, [x16, #(ARM_PSCI_RESET_REGS_OFFSET + 0)]
  ldp x2, x3, [x16, #(ARM_PSCI_RESET_REGS_OFFSET + 16)]

  // Do the call.
  cmp w17, #ARM_PSCI_RESET_MODE_HVC
  b.eq 0f
  smc #0
  b .Lfail
0:hvc #0

  // If it came back (or reset is disabled), try to crash somehow.
.Lfail:
  brk #0
  b .Lfail
.end_function
