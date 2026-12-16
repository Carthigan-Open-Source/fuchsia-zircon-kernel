// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_FEATURES_H_
#define ZIRCON_FEATURES_H_

// clang-format off

// types of features that can be retrieved via |zx_system_get_features|
#define ZX_FEATURE_KIND_CPU                   ((uint32_t)0)
#define ZX_FEATURE_KIND_HW_BREAKPOINT_COUNT   ((uint32_t)1)
#define ZX_FEATURE_KIND_HW_WATCHPOINT_COUNT   ((uint32_t)2)
#define ZX_FEATURE_KIND_ADDRESS_TAGGING       ((uint32_t)3)
#define ZX_FEATURE_KIND_VM                    ((uint32_t)4)
#define ZX_FEATURE_KIND_CPU_SVE               ((uint32_t)5)

// arch-independent CPU features
#define ZX_HAS_CPU_FEATURES            ((uint32_t)(1u << 0u))

// Virtual memory features.
#define ZX_VM_FEATURE_CAN_MAP_XOM ((uint32_t)(1u << 0u))

#if defined(__x86_64__)

// x86-64 CPU features
// None; use cpuid instead

#elif defined(__aarch64__)

// arm64 CPU features
#define ZX_ARM64_FEATURE_ISA_FP        ((uint32_t)(1u << 1u))
#define ZX_ARM64_FEATURE_ISA_ASIMD     ((uint32_t)(1u << 2u))
#define ZX_ARM64_FEATURE_ISA_AES       ((uint32_t)(1u << 3u))
#define ZX_ARM64_FEATURE_ISA_PMULL     ((uint32_t)(1u << 4u))
#define ZX_ARM64_FEATURE_ISA_SHA1      ((uint32_t)(1u << 5u))
#define ZX_ARM64_FEATURE_ISA_SHA256    ((uint32_t)(1u << 6u))
#define ZX_ARM64_FEATURE_ISA_CRC32     ((uint32_t)(1u << 7u))
#define ZX_ARM64_FEATURE_ISA_ATOMICS   ((uint32_t)(1u << 8u))
#define ZX_ARM64_FEATURE_ISA_RDM       ((uint32_t)(1u << 9u))
#define ZX_ARM64_FEATURE_ISA_SHA3      ((uint32_t)(1u << 10u))
#define ZX_ARM64_FEATURE_ISA_SM3       ((uint32_t)(1u << 11u))
#define ZX_ARM64_FEATURE_ISA_SM4       ((uint32_t)(1u << 12u))
#define ZX_ARM64_FEATURE_ISA_DP        ((uint32_t)(1u << 13u))
#define ZX_ARM64_FEATURE_ISA_DPB       ((uint32_t)(1u << 14u))
#define ZX_ARM64_FEATURE_ISA_FHM       ((uint32_t)(1u << 15u))
#define ZX_ARM64_FEATURE_ISA_TS        ((uint32_t)(1u << 16u))
#define ZX_ARM64_FEATURE_ISA_RNDR      ((uint32_t)(1u << 17u))
#define ZX_ARM64_FEATURE_ISA_SHA512    ((uint32_t)(1u << 18u))
#define ZX_ARM64_FEATURE_ISA_I8MM      ((uint32_t)(1u << 19u))
#define ZX_ARM64_FEATURE_ISA_SVE       ((uint32_t)(1u << 20u))
#define ZX_ARM64_FEATURE_ISA_ARM32     ((uint32_t)(1u << 21u)) // Supports ARM32 in EL0.
#define ZX_ARM64_FEATURE_ISA_MOPS      ((uint32_t)(1u << 22u))

// This is an obsolete name for the same thing.
#define ZX_ARM64_FEATURE_ISA_SHA2      ZX_ARM64_FEATURE_ISA_SHA256

// arm64 address-tagging features
#define ZX_ARM64_FEATURE_ADDRESS_TAGGING_TBI  ((uint32_t)(1u << 0u))

// arm64 SVE CPU features (retrieved via ZX_FEATURE_KIND_CPU_SVE).
// These bits are only set when ZX_ARM64_FEATURE_ISA_SVE is reported in
// ZX_FEATURE_KIND_CPU. On non-arm64 architectures or when SVE is not
// supported, ZX_FEATURE_KIND_CPU_SVE returns ZX_OK with 0.
// Note: ZX_ARM64_FEATURE_ISA_SVEF64MM requires an SVE vector length >= 256 bits
// and is not reported when the kernel configures a 128-bit vector length.
#define ZX_ARM64_FEATURE_ISA_SVEI8MM    ((uint32_t)(1u << 0u))
#define ZX_ARM64_FEATURE_ISA_SVEF32MM   ((uint32_t)(1u << 1u))
#define ZX_ARM64_FEATURE_ISA_SVEF64MM   ((uint32_t)(1u << 2u))
#define ZX_ARM64_FEATURE_ISA_SVEBF16    ((uint32_t)(1u << 3u))
#define ZX_ARM64_FEATURE_ISA_SVE2       ((uint32_t)(1u << 4u))
#define ZX_ARM64_FEATURE_ISA_SVEAES     ((uint32_t)(1u << 5u))
#define ZX_ARM64_FEATURE_ISA_SVEPMULL   ((uint32_t)(1u << 6u))
#define ZX_ARM64_FEATURE_ISA_SVEBITPERM ((uint32_t)(1u << 7u))
#define ZX_ARM64_FEATURE_ISA_SVESHA3    ((uint32_t)(1u << 8u))
#define ZX_ARM64_FEATURE_ISA_SVESM4     ((uint32_t)(1u << 9u))

#elif defined(__riscv)

// TODO(mcgrathr): RISC-V CPU features.

#else

#error what architecture?

#endif

#endif // ZIRCON_FEATURES_H_
