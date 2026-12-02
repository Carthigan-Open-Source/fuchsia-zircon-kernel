// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/core-test-utils.h>
#include <lib/standalone-test/standalone.h>
#include <lib/zbi-format/board.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbitl/view.h>
#include <lib/zbitl/vmo.h>
#include <lib/zx/vmo.h>
#include <string.h>
#include <zircon/process.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>

#include <bit>
#include <optional>
#include <string>
#include <string_view>
#include <utility>

#include <zxtest/zxtest.h>

// TODO(https://fxbug.dev/363254896): The Cavium hardware is believed to be
// buggy in occasional cross-socket multi-core races such that tests dependent
// on hardware clock reads can fail.

namespace core_test_utils {
namespace {

#ifdef __aarch64__
constexpr std::string_view kCaviumMidr = "Cavium CN99XX";
constexpr std::string_view kQemuTcgMidr = "QEMU TCG";
#else
constexpr std::string_view kCaviumMidr{};
#endif

// `board_name` in the `ZBI_TYPE_PLATFORM_ID` item of Iris boot ZBIs.
constexpr std::string_view kIrisBoardName = "iris";

// Returns std::nullopt if no midr.txt was present (as distinguished from the
// empty string, which indicates that it was present and empty).
std::optional<std::string> ReadMidrTxt() {
  std::string midr;
  zx::unowned_vmo midr_vmo = standalone::GetVmo("midr.txt");
  if (!*midr_vmo) {
    return std::nullopt;
  }

  uint64_t size = 0;
  EXPECT_OK(midr_vmo->get_prop_content_size(&size));
  midr.resize(size);
  EXPECT_OK(midr_vmo->read(midr.data(), 0, midr.size()));
  EXPECT_STRNE(midr, "");
  printf("INFO: Contents of midr.txt: \"%s\"\n", midr.c_str());
  return midr;
}

// Caches the contents of `midr.txt` so it is read and logged at most once.
// The cache is intentionally leaked to avoid an exit-time destructor.
[[maybe_unused]] const std::optional<std::string>& CachedMidrTxt() {
  static const auto* const midr = new std::optional<std::string>(ReadMidrTxt());
  return *midr;
}

// Returns std::nullopt if we were unable to determine for certain whether we
// are on a Cavium (i.e., if no midr.txt was present on arm64).
[[maybe_unused]] std::optional<bool> CheckIsCavium() {
  if (kCaviumMidr.empty()) {
    return false;
  }

  // No midr.txt, so cannot determine Cavium-ness at this stage.
  const std::optional<std::string>& midr = CachedMidrTxt();
  if (!midr) {
    return std::nullopt;
  }
  return midr->starts_with(kCaviumMidr);
}

// Returns whether the `ZBI_TYPE_PLATFORM_ID` item in the boot ZBI identifies
// the board as Iris. `core-test-utils` is also linked into hosted core-test
// binaries, which have no "zbi" VMO and so are never considered to be on Iris.
bool CheckIsIris() {
  zx::unowned_vmo zbi_vmo = standalone::GetVmo("zbi");
  if (!zbi_vmo->is_valid()) {
    return false;
  }

  // As in the kernel, the last `ZBI_TYPE_PLATFORM_ID` item wins.
  bool is_iris = false;
  zbitl::View zbi(std::move(zbi_vmo));
  for (auto [header, payload] : zbi) {
    if (header->type != ZBI_TYPE_PLATFORM_ID || header->length < sizeof(zbi_platform_id_t)) {
      continue;
    }
    zbi_platform_id_t platform_id = {};
    if (zbi.storage()->read(&platform_id, payload, sizeof(platform_id)) != ZX_OK) {
      continue;
    }
    std::string_view board_name(platform_id.board_name,
                                strnlen(platform_id.board_name, sizeof(platform_id.board_name)));
    is_iris = board_name == kIrisBoardName;
  }
  zbi.ignore_error();
  return is_iris;
}

}  // namespace

// Returns std::nullopt if skipping should not occur, or else will return the
// message that should be passed to ZXTEST_SKIP().
std::optional<std::string_view> SkipBug363254896() {
#ifdef __aarch64__
  static std::optional<bool> is_cavium = CheckIsCavium();

  if (!is_cavium.has_value()) {
    return "WARNING: No midr.txt was present, so assuming the worst (i.e., that "
           "we're on a Cavium) and skipping per https://fxbug.dev/363254896\n";
  }
  if (*is_cavium) {
    return "We are on a Cavium, so skipping per https://fxbug.dev/363254896\n";
  }
#endif
  return std::nullopt;
}

std::optional<std::string_view> SkipSuspendOnIris() {
  static const bool is_iris = CheckIsIris();
  if (is_iris) {
    return "Standalone hardware suspend is not supported on Iris; skipping per "
           "https://fxbug.dev/585556915 and https://fxbug.dev/585679939";
  }
  return std::nullopt;
}

bool IsArm64QemuTcg() {
#ifdef __aarch64__
  const std::optional<std::string>& midr = CachedMidrTxt();
  return midr.has_value() && midr->starts_with(kQemuTcgMidr);
#else
  return false;
#endif
}

#ifdef __x86_64__
void X86LowestNonCanonicalAddr(uintptr_t& out) {
  zx_info_vmar_t vmar_info;
  ASSERT_OK(zx_object_get_info(zx_vmar_root_self(), ZX_INFO_VMAR, &vmar_info, sizeof(vmar_info),
                               nullptr, nullptr));
  // The end of the user's would-be address space may have been reserved (e.g.,
  // for "sysret" protection schemes), which means that the end of the VMAR may
  // be strictly smaller than the conventional hardware limit. We can recover
  // the latter however by taking the minimal power of 2 address greater or
  // equal to the computed end.
  out = std::bit_ceil(vmar_info.base + vmar_info.len);
}
#endif

}  // namespace core_test_utils
