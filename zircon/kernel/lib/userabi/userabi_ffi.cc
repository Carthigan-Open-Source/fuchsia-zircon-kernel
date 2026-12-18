// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/fasttime/internal/abi.h>
#ifdef __aarch64__
#include <lib/userabi/vdso-arm64.h>
#endif
#include <lib/userabi/vdso-constants.h>
#include <stddef.h>
#include <stdio.h>

static_assert(sizeof(FILE) == 16 && alignof(FILE) == 8);
static_assert(sizeof(vdso_constants) == 56 && alignof(vdso_constants) == 8);
static_assert(offsetof(vdso_constants, max_num_cpus) == 0);
static_assert(offsetof(vdso_constants, features) == 4);
static_assert(offsetof(vdso_constants, features.cpu) == 4);
static_assert(offsetof(vdso_constants, features.hw_breakpoint_count) == 8);
static_assert(offsetof(vdso_constants, features.hw_watchpoint_count) == 12);
static_assert(offsetof(vdso_constants, features.address_tagging) == 16);
static_assert(offsetof(vdso_constants, features.vm) == 20);
static_assert(offsetof(vdso_constants, features.cpu_sve) == 24);
static_assert(offsetof(vdso_constants, dcache_line_size) == 28);
static_assert(offsetof(vdso_constants, icache_line_size) == 32);
static_assert(offsetof(vdso_constants, page_size) == 36);
static_assert(offsetof(vdso_constants, physmem) == 40);
static_assert(offsetof(vdso_constants, version_string_len) == 48);
static_assert(offsetof(vdso_constants, version_string) == 56);
static_assert(sizeof(fasttime::internal::TimeValues) == 48 &&
              alignof(fasttime::internal::TimeValues) == 8);
static_assert(offsetof(fasttime::internal::TimeValues, version) == 0);
static_assert(offsetof(fasttime::internal::TimeValues, ticks_per_second) == 8);
static_assert(offsetof(fasttime::internal::TimeValues, boot_ticks_offset) == 16);
static_assert(offsetof(fasttime::internal::TimeValues, mono_ticks_offset) == 24);
static_assert(offsetof(fasttime::internal::TimeValues, ticks_to_time_numerator) == 32);
static_assert(offsetof(fasttime::internal::TimeValues, ticks_to_time_denominator) == 36);
static_assert(offsetof(fasttime::internal::TimeValues, usermode_can_access_ticks) == 40);
static_assert(offsetof(fasttime::internal::TimeValues, use_a73_errata_mitigation) == 41);
static_assert(offsetof(fasttime::internal::TimeValues, use_pct_instead_of_vct) == 42);
static_assert(offsetof(fasttime::internal::TimeValues, _padding) == 43);
// vdso.rs mirrors this as TIME_VALUES_VMO_NAME.
static_assert(sizeof(kTimeValuesVmoName) == sizeof("time_values") &&
              __builtin_memcmp(kTimeValuesVmoName, "time_values", sizeof("time_values")) == 0);
#ifdef __aarch64__
// LINT.IfChange
static_assert(ARM64_SYSCALL_SPECULATION_BARRIER_SIZE == 12);
// LINT.ThenChange(//zircon/kernel/lib/userabi/include/lib/userabi/vdso-arm64.h,
// //zircon/kernel/lib/userabi/vdso.rs)
#endif
