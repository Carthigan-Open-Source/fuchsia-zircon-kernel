// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_SYSTEM_UTEST_CORE_CORE_TEST_UTILS_INCLUDE_LIB_CORE_TEST_UTILS_H_
#define ZIRCON_SYSTEM_UTEST_CORE_CORE_TEST_UTILS_INCLUDE_LIB_CORE_TEST_UTILS_H_

#include <stdint.h>

#include <optional>
#include <string_view>

namespace core_test_utils {

// Returns std::nullopt if skipping should not occur, or else will return the
// message that should be passed to ZXTEST_SKIP().
std::optional<std::string_view> SkipBug363254896();

// Returns a skip reason for ZXTEST_SKIP() when running on Iris, where
// standalone hardware suspend tests lack userspace CPM coordination
// (https://fxbug.dev/585556915) and an always-on wakeup timer
// (https://fxbug.dev/585679939), or std::nullopt otherwise.
std::optional<std::string_view> SkipSuspendOnIris();

// Returns true when running on arm64 QEMU TCG (as reported by the kernel's
// `midr.txt` VMO). Returns false on other architectures, on real hardware or
// KVM, or when `midr.txt` is unavailable (e.g., component tests without
// /boot/kernel, or release builds).
bool IsArm64QemuTcg();

// Retrieves the lowest non-canonical address on x86-64.
// This function asserts that the VMAR info query succeeds.
void X86LowestNonCanonicalAddr(uintptr_t& out);

}  // namespace core_test_utils

#endif  // ZIRCON_SYSTEM_UTEST_CORE_CORE_TEST_UTILS_INCLUDE_LIB_CORE_TEST_UTILS_H_
