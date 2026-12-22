// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_INIT_INFO_H_
#define ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_INIT_INFO_H_

#include <ktl/type_traits.h>

// Defines ArchInitInfo for the current machine.
// Note: Use `#if defined(...)` / `#elif defined(...)` rather than C++23
// `#elifdef`, which reclient's C++ include scanner fails to evaluate (see
// https://fxbug.dev/581592625).
#if defined(__aarch64__)
#include <phys/runtime/arm64/init-info.h>
#elif defined(__riscv)
#include <phys/runtime/riscv64/init-info.h>
#elif defined(__x86_64__)
#include <phys/runtime/x86/init-info.h>
#else
#error "unsupported machine"
#endif

static_assert(ktl::is_default_constructible_v<ArchInitInfo>);
static_assert(ktl::is_trivially_destructible_v<ArchInitInfo>);

// The global ArchInitInfo instance, statically initialized with defaults and
// populated during early start-up as needed.
extern ArchInitInfo gArchInitInfo;

#endif  // ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_INIT_INFO_H_
