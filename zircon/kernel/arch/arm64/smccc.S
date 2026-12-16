// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/asm.h>
#include <asm.h>
#include <arch/asm_macros.h>

#include "smccc.h"

// The ARM SMCCC v1.0 calling convention provides the following guarantees about registers:
//
//  Register     Modified    Return State
//  X0...X3      Yes         Result values
//  X4...X17     Yes         Unpredictable
//  X18...X30    No          Preserved
//  SP_EL0       No          Preserved
//  SP_ELx       No          Preserved
//

// The arm_smccc_smc/hvc functions are almost direct calls to EL3/EL2.  The
// AAPCS64 places the function parameters in x0-x7, which matches the SMCCC
// input parameters.  The return value type (`ArmSmcccResult` in src/smccc.rs)
// is greater than 16 bytes, so the indirect result location register (x8)
// must be used to populate the result. Since this register is not preserved
// across the SMC call, it must be stored on the stack. For the purposes of
// AAPCS64 compatibility, the frame pointer (x29) is also stored on the stack.
// Returns x0-x3, x6.

.macro smccc_call insn
    push_regs x8, x29
    \insn     #0
    pop_regs  x8, x29
    stp       x0, x1, [x8]
    stp       x2, x3, [x8, #16]
    str       x6, [x8, #32]
    ret
    SPECULATION_POSTFENCE
.endm

// extern "C" fn arm_smccc_smc_internal(w0: u32, x1: u64, x2: u64, x3: u64, x4: u64, x5: u64,
//                                      x6: u64, w7: u32) -> ArmSmcccResult;
FUNCTION(arm_smccc_smc_internal)
    smccc_call smc
END_FUNCTION(arm_smccc_smc_internal)

// extern "C" fn arm_smccc_hvc_internal(w0: u32, x1: u64, x2: u64, x3: u64, x4: u64, x5: u64,
//                                      x6: u64, w7: u32) -> ArmSmcccResult;
FUNCTION(arm_smccc_hvc_internal)
    smccc_call hvc
END_FUNCTION(arm_smccc_hvc_internal)

// Same as above, but code-patched.  The conventions require that firmware save
// the shadow_call_sp (x18) and fp (x29) registers, but we add a frame just for
// the benefit of backtraces or whatnot since this is not used in hot paths.
.function ArmSmcccCall, global
  .prologue.shadow_call_sp
  .prologue.fp
  smccc_conduit
  .epilogue.fp
  .epilogue.shadow_call_sp
  ret
  speculation_postfence
.end_function
