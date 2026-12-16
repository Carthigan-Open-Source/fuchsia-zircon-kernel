// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/availability.h>

// //zircon/vdso:zx models the in-tree HEAD/PLATFORM ABI (including
// <zircon/syscalls-next.h>, which cannot be included when targeting NEXT or a
// frozen stable API level in IDK/CTF sub-builds).
#if FUCHSIA_API_LEVEL_AT_LEAST(HEAD)

#include <stddef.h>
#include <stdint.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls/iob.h>
#include <zircon/syscalls/iommu.h>
#include <zircon/syscalls/log.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/port.h>
#include <zircon/syscalls/profile.h>
#include <zircon/syscalls/resource.h>
#include <zircon/syscalls/scheduler.h>
#include <zircon/syscalls/smc.h>
#include <zircon/syscalls/system.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <type_traits>

// Pre-existing declarations in //zircon/vdso:zx that do not yet have a
// matching C typedef or macro name in <zircon/*.h>. These are placed at global
// scope (never inside an anonymous namespace) so that adding any of them to
// <zircon/*.h> causes a redefinition/preprocessor error rather than silently
// shadowing the header:
//
// - `alias Result = int32` (RFC-0286, https://fxbug.dev/565438974) has no
//   `zx_result_t` typedef in <zircon/types.h> yet.
using zx_result_t = int32_t;

// - `const MAX_CPUS` in zx_common.fidl corresponds to `ZX_CPU_SET_MAX_CPUS` in
//   <zircon/types.h>.
#ifdef ZX_MAX_CPUS
#error "ZX_MAX_CPUS is now defined in <zircon/types.h>; remove this shim."
#endif
constexpr uint64_t ZX_MAX_CPUS = ZX_CPU_SET_MAX_CPUS;

// - `@next type PowerDomainInfo` in object.fidl does not yet have a C struct
//   definition in <zircon/syscalls-next.h>. Declare a conflicting global alias
//   so adding `zx_power_domain_info_t` to a header fails compilation, and skip
//   its struct assertions until the header defines it.
struct zx_power_domain_info_unmodeled_in_c_headers;
using zx_power_domain_info_t = zx_power_domain_info_unmodeled_in_c_headers;
#define ZX_SKIP_STRUCT_zx_power_domain_info_t ZX_SKIP_PROBE()

namespace {

[[maybe_unused]] constexpr bool StringsEqual(const char* a, const char* b) {
  while (*a != '\0' && *a == *b) {
    ++a;
    ++b;
  }
  return *a == *b;
}

#define ZX_SKIP_PROBE(...) ~, 1
#define ZX_SKIP_SECOND(a, b, ...) b
#define ZX_IS_SKIPPED_PROBE(...) ZX_SKIP_SECOND(__VA_ARGS__, 0)
#define ZX_CAT(a, b) ZX_CAT_I(a, b)
#define ZX_CAT_I(a, b) a##b
#define ZX_IF_CHECKED_0(...) __VA_ARGS__
#define ZX_IF_CHECKED_1(...)
#define ZX_IF_STRUCT_CHECKED(type_name, ...) \
  ZX_CAT(ZX_IF_CHECKED_, ZX_IS_SKIPPED_PROBE(ZX_SKIP_STRUCT_##type_name))(__VA_ARGS__)

#define ZX_CHECK_SIGNED_CONST(name, value) \
  static_assert(static_cast<int64_t>(name) == (value), #name);
#define ZX_CHECK_UNSIGNED_CONST(name, value) \
  static_assert(static_cast<uint64_t>(name) == (value), #name);
#define ZX_CHECK_BOOL_CONST(name, value) static_assert(static_cast<bool>(name) == (value), #name);
#define ZX_CHECK_STRING_CONST(name, value) static_assert(StringsEqual((name), (value)), #name);
#define ZX_CHECK_TYPE(type, size) static_assert(sizeof(type) == (size), #type " size");
#define ZX_CHECK_INT_TYPE(type, size, is_signed)              \
  static_assert(sizeof(type) == (size), #type " size");       \
  static_assert(std::is_integral_v<type>, #type " integral"); \
  static_assert(std::is_signed_v<type> == (is_signed), #type " signed");
#define ZX_CHECK_STRUCT(type, size, align)                                         \
  ZX_IF_STRUCT_CHECKED(type, static_assert(sizeof(type) == (size), #type " size"); \
                       static_assert(alignof(type) == (align), #type " align");)
#define ZX_CHECK_STRUCT_FIELD(type, field, offset, size)                                  \
  ZX_IF_STRUCT_CHECKED(                                                                   \
      type, static_assert(offsetof(type, field) == (offset), #type "." #field " offset"); \
      static_assert(sizeof(type::field) == (size), #type "." #field " size");)

#include <lib/syscalls/declarations.inc>

#undef ZX_CHECK_SIGNED_CONST
#undef ZX_CHECK_UNSIGNED_CONST
#undef ZX_CHECK_BOOL_CONST
#undef ZX_CHECK_STRING_CONST
#undef ZX_CHECK_TYPE
#undef ZX_CHECK_INT_TYPE
#undef ZX_CHECK_STRUCT
#undef ZX_CHECK_STRUCT_FIELD
#undef ZX_IF_STRUCT_CHECKED
#undef ZX_IF_CHECKED_1
#undef ZX_IF_CHECKED_0
#undef ZX_CAT_I
#undef ZX_CAT
#undef ZX_IS_SKIPPED_PROBE
#undef ZX_SKIP_SECOND
#undef ZX_SKIP_PROBE

}  // namespace

#undef ZX_SKIP_STRUCT_zx_power_domain_info_t

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(HEAD)
