// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_OBJECT_CONSTANTS_INCLUDE_LIB_OBJECT_CONSTANTS_H_
#define ZIRCON_KERNEL_LIB_OBJECT_CONSTANTS_INCLUDE_LIB_OBJECT_CONSTANTS_H_

#include <stddef.h>
#include <zircon/syscalls/debug.h>

// Size and alignment constants shared between C++ and Rust kernel structures.
// These values must match the exact size and alignment of their corresponding Rust structs,
// which is enforced by static_asserts in both Rust and C++.

#if defined(WITH_LOCK_DEP) || \
    (defined(LOCK_DEP_ENABLED_FEATURE_LEVEL) && LOCK_DEP_ENABLED_FEATURE_LEVEL >= 1)
constexpr size_t kLockClassIdSize = 8;
#else
constexpr size_t kLockClassIdSize = 0;
#endif

// Size and alignment for FutexContext (Rust state).
constexpr size_t kFutexContextStorageSize = 56;
constexpr size_t kFutexContextStorageAlign = 8;

// Size and alignment for HandleTableStorage (HandleTable).
#if defined(__riscv)
#if defined(WITH_LOCK_DEP)
constexpr size_t kHandleTableStorageSize = 120;
#else
constexpr size_t kHandleTableStorageSize = 112;
#endif
constexpr size_t kHandleTableStorageAlign = 8;
#else  // __x86_64__ or __aarch64__
#if defined(WITH_LOCK_DEP)
constexpr size_t kHandleTableStorageSize = 192;
#else
constexpr size_t kHandleTableStorageSize = 176;
#endif
constexpr size_t kHandleTableStorageAlign = 16;
#endif

// Sizes and alignments for thread architectural register state topics.
constexpr size_t kThreadStateGeneralRegsSize = sizeof(zx_thread_state_general_regs_t);
constexpr size_t kThreadStateGeneralRegsAlign = alignof(zx_thread_state_general_regs_t);
constexpr size_t kThreadStateFpRegsSize = sizeof(zx_thread_state_fp_regs_t);
constexpr size_t kThreadStateFpRegsAlign = alignof(zx_thread_state_fp_regs_t);
constexpr size_t kThreadStateVectorRegsSize = sizeof(zx_thread_state_vector_regs_t);
constexpr size_t kThreadStateVectorRegsAlign = alignof(zx_thread_state_vector_regs_t);
constexpr size_t kThreadStateDebugRegsSize = sizeof(zx_thread_state_debug_regs_t);
constexpr size_t kThreadStateDebugRegsAlign = alignof(zx_thread_state_debug_regs_t);
constexpr size_t kThreadStateSingleStepSize = sizeof(zx_thread_state_single_step_t);
constexpr size_t kThreadStateSingleStepAlign = alignof(zx_thread_state_single_step_t);

#ifdef __aarch64__
constexpr size_t kThreadStateArm64SveSize = sizeof(zx_arm64_thread_state_sve_regs_t);
constexpr size_t kThreadStateArm64SveAlign = alignof(zx_arm64_thread_state_sve_regs_t);
#endif

// Size and alignment for crypto::Prng (Rust implementation behind the C++ facade).
constexpr size_t kPrngSize = 176 + (2 * kLockClassIdSize);
constexpr size_t kPrngAlign = 16;

// Size and alignment for crypto::EntropyPool (shared layout between C++ and Rust).
constexpr size_t kEntropyPoolSize = 32;
constexpr size_t kEntropyPoolAlign = 1;

// Size and alignment for BoringSSL's SHA256_CTX (opaque storage in Rust).
constexpr size_t kSha256CtxSize = 112;
constexpr size_t kSha256CtxAlign = 4;

// Size and alignment for jitterentropy's struct rand_data (opaque storage in Rust).
constexpr size_t kJitterentropyRandDataSize = 80;
constexpr size_t kJitterentropyRandDataAlign = 8;

#endif  // ZIRCON_KERNEL_LIB_OBJECT_CONSTANTS_INCLUDE_LIB_OBJECT_CONSTANTS_H_
