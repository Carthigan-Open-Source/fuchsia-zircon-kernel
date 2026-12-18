// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_HYPERVISOR_EL2_STATE_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_HYPERVISOR_EL2_STATE_H_

// Field offsets and array bounds for `El2State` and its sub-structs, shared
// with `el2.S` and `gic/el2.S`. Validated at compile time against the Rust
// definitions in `//zircon/kernel/arch/arm64/hypervisor/el2_state.rs`.
//
// clang-format off

#define FS_Q0               0
#define FS_Q(num)           (FS_Q0 + ((num) * 16))
#define FS_NUM_REGS         32
#define FS_FPSR             (FS_Q0 + (FS_NUM_REGS * 16))
#define FS_FPCR             (FS_FPSR + 8)

#define SS_SP_EL0           0
#define SS_TPIDR_EL0        (SS_SP_EL0 + 8)
#define SS_TPIDRRO_EL0      (SS_TPIDR_EL0 + 8)
#define SS_CNTKCTL_EL1      (SS_TPIDRRO_EL0 + 8)
#define SS_CONTEXTIDR_EL1   (SS_CNTKCTL_EL1 + 8)
#define SS_CPACR_EL1        (SS_CONTEXTIDR_EL1 + 8)
#define SS_CSSELR_EL1       (SS_CPACR_EL1 + 8)
#define SS_ELR_EL1          (SS_CSSELR_EL1 + 8)
#define SS_ESR_EL1          (SS_ELR_EL1 + 8)
#define SS_FAR_EL1          (SS_ESR_EL1 + 8)
#define SS_AFSR0_EL1        (SS_FAR_EL1 + 8)
#define SS_AFSR1_EL1        (SS_AFSR0_EL1 + 8)
#define SS_MAIR_EL1         (SS_AFSR1_EL1 + 8)
#define SS_MDSCR_EL1        (SS_MAIR_EL1 + 8)
#define SS_PAR_EL1          (SS_MDSCR_EL1 + 8)
#define SS_SCTLR_EL1        (SS_PAR_EL1 + 8)
#define SS_SP_EL1           (SS_SCTLR_EL1 + 8)
#define SS_SPSR_EL1         (SS_SP_EL1 + 8)
#define SS_TCR_EL1          (SS_SPSR_EL1 + 8)
#define SS_TPIDR_EL1        (SS_TCR_EL1 + 8)
#define SS_TTBR0_EL1        (SS_TPIDR_EL1 + 8)
#define SS_TTBR1_EL1        (SS_TTBR0_EL1 + 8)
#define SS_VBAR_EL1         (SS_TTBR1_EL1 + 8)
#define SS_AMAIR_EL1        (SS_VBAR_EL1 + 8)
#define SS_ELR_EL2          (SS_AMAIR_EL1 + 8)
#define SS_SPSR_EL2         (SS_ELR_EL2 + 8)

#define HSS_TPIDR_EL0       0
#define HSS_TPIDRRO_EL0     (HSS_TPIDR_EL0 + 8)
#define HSS_CPACR_EL1       (HSS_TPIDRRO_EL0 + 8)
#define HSS_MDSCR_EL1       (HSS_CPACR_EL1 + 8)
#define HSS_TPIDR_EL1       (HSS_MDSCR_EL1 + 8)

#define ES_RESUME           0

#define GS_X0               (ES_RESUME + 16)
#define GS_X(num)           (GS_X0 + ((num) * 8))
#define GS_NUM_REGS         31
#define GS_FP_STATE         (GS_X0 + (GS_NUM_REGS * 8) + 8)
#define GS_SYSTEM_STATE     (GS_FP_STATE + FS_FPCR + 8)
#define GS_CNTV_CTL_EL0     (GS_SYSTEM_STATE + SS_SPSR_EL2 + 8)
#define GS_CNTV_CVAL_EL0    (GS_CNTV_CTL_EL0 + 8)
#define GS_ESR_EL2          (GS_CNTV_CVAL_EL0 + 8)
#define GS_FAR_EL2          (GS_ESR_EL2 + 8)
#define GS_HPFAR_EL2        (GS_FAR_EL2 + 8)
#define GS_VMPIDR_EL2       (GS_HPFAR_EL2 + 8)

#define HS_XREGS            (GS_VMPIDR_EL2 + 8)
// NOTE(abdulla): This differs from GS_X in that it calculates a value relative
// to host_state.x, and not relative to El2State.
#define HS_X(num)           ((num) * 8)
#define HS_NUM_REGS         13
#define HS_SYSTEM_STATE     (HS_XREGS + (HS_NUM_REGS * 8))

#define IS_NUM_APRS         0
#define IS_NUM_LRS          (IS_NUM_APRS + 1)
#define IS_VMCR             (IS_NUM_LRS + 7)
#define IS_MISR             (IS_VMCR + 8)
#define IS_ELRSR            (IS_MISR + 8)
#define IS_AP0R0            (IS_ELRSR + 8)
#define IS_MAX_APRS         4
#define IS_APR(group, num)  (IS_AP0R0 + ((((group) * IS_MAX_APRS) + (num)) * 8))
#define IS_MAX_APR_GROUPS   2
#define IS_LR0              (IS_AP0R0 + (IS_MAX_APR_GROUPS * IS_MAX_APRS * 8))
#define IS_LR(num)          (IS_LR0 + ((num) * 8))
#define IS_MAX_LRS          64
#define IS_SIZE             (IS_LR0 + (IS_MAX_LRS * 8))

// clang-format on

// Bindgen skips function-like macros, so check their formulas in the
// preprocessor against the object-like macros validated in `el2_state.rs`
// (evaluated during both `.S` preprocessing and bindgen, without relying on
// C/C++ compilation).
#if FS_Q(0) != FS_Q0 || FS_Q(FS_NUM_REGS) != FS_FPSR
#error "FS_Q offset formula mismatch"
#endif
#if GS_X(0) != GS_X0 || (GS_X(GS_NUM_REGS) + 8) != GS_FP_STATE
#error "GS_X offset formula mismatch"
#endif
#if HS_X(0) != 0 || (HS_XREGS + HS_X(HS_NUM_REGS)) != HS_SYSTEM_STATE
#error "HS_X offset formula mismatch"
#endif
#if IS_APR(0, 0) != IS_AP0R0 || IS_APR(0, IS_MAX_APRS) != IS_APR(1, 0) || \
    IS_APR(IS_MAX_APR_GROUPS, 0) != IS_LR0
#error "IS_APR offset formula mismatch"
#endif
#if IS_LR(0) != IS_LR0 || IS_LR(IS_MAX_LRS) != IS_SIZE
#error "IS_LR offset formula mismatch"
#endif

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_ARM64_HYPERVISOR_EL2_STATE_H_
