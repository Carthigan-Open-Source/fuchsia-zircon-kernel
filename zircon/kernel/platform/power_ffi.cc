// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <stdint.h>
#include <zircon/boot/crash-reason.h>

static_assert(sizeof(zircon_crash_reason_t) == sizeof(uint32_t));
static_assert(alignof(zircon_crash_reason_t) == alignof(uint32_t));
static_assert(static_cast<uint32_t>(ZirconCrashReason::Invalid) == 0);
static_assert(static_cast<uint32_t>(ZirconCrashReason::Unknown) == 1);
static_assert(static_cast<uint32_t>(ZirconCrashReason::NoCrash) == 2);
static_assert(static_cast<uint32_t>(ZirconCrashReason::Oom) == 3);
static_assert(static_cast<uint32_t>(ZirconCrashReason::Panic) == 4);
static_assert(static_cast<uint32_t>(ZirconCrashReason::SoftwareWatchdog) == 5);
static_assert(static_cast<uint32_t>(ZirconCrashReason::UserspaceRootJobTermination) == 6);
