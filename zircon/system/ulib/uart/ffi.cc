// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ffi.h"

#include <lib/uart/uart.h>
#include <lib/zbi-format/driver-config.h>
#include <string.h>

#include <optional>
#include <string_view>
#include <type_traits>
#include <variant>

namespace {

// These give the arguments that uart::UnparseConfig() writes out for each
// configuration type. Which of them are used depends on the set of drivers,
// which varies by architecture.

[[maybe_unused]] void SetArgs(const uart::StubConfig& config, UartAllConfigParts& parts) {}

[[maybe_unused]] void SetArgs(const zbi_dcfg_simple_t& config, UartAllConfigParts& parts) {
  parts.args[0] = config.mmio_phys;
  parts.args[1] = config.irq;
  parts.args[2] = config.flags;
  parts.num_args = 3;
}

[[maybe_unused]] void SetArgs(const zbi_dcfg_simple_pio_t& config, UartAllConfigParts& parts) {
  parts.args[0] = config.base;
  parts.args[1] = config.irq;
  parts.num_args = 2;
}

}  // namespace

// The Rust `uart::all::Config` is moved and copied bytewise and never
// destroyed.
static_assert(std::is_trivially_copyable_v<uart::all::Config<>>);
static_assert(std::is_trivially_destructible_v<uart::all::Config<>>);

// The Rust `uart::all::Config::NULL` is all zeroes, which is taken to be the
// representation of a default-constructed uart::all::Config<>: the first
// variant alternative (the null driver) with a zeroed configuration. That
// the index of the first alternative is represented as zero is a matter of
// libc++'s std::variant implementation.
static_assert(std::is_same_v<std::variant_alternative_t<0, uart::all::Driver>, uart::null::Driver>);
static_assert(std::is_same_v<uart::null::Driver::config_type, uart::StubConfig>);
static_assert(uart::StubConfig{}.do_not_use == 0);

namespace {

// Gives a copy of a configuration held by Rust. Rust may have minted its
// bytes itself (as with `uart::all::Config::NULL`), in which case no C++
// object was ever constructed at `config`; copying the bytes into a local
// gives one that was.
uart::all::Config<> CopyFromRust(const uart::all::Config<>* config) {
  uart::all::Config<> copy;
  memcpy(static_cast<void*>(&copy), config, sizeof(copy));
  return copy;
}

}  // namespace

bool cpp_uart_all_config_eq(const uart::all::Config<>* lhs, const uart::all::Config<>* rhs) {
  uart::all::Config<> lhs_copy = CopyFromRust(lhs);
  uart::all::Config<> rhs_copy = CopyFromRust(rhs);
  bool equal = false;
  lhs_copy.Visit([&equal, &rhs_copy](const auto& lhs_config) {
    rhs_copy.Visit(
        [&equal, &lhs_config](const auto& rhs_config) { equal = lhs_config == rhs_config; });
  });
  return equal;
}

void cpp_uart_all_config_init_default(uart::all::Config<>* config) {
  new (config) uart::all::Config<>{};
}

UartAllConfigParts cpp_uart_all_config_parts(const uart::all::Config<>* config) {
  UartAllConfigParts parts{};
  CopyFromRust(config).Visit([&parts]<typename T>(const T& config) {
    std::string_view name = T::uart_type::kConfigName;
    parts.name = name.data();
    parts.name_len = name.size();
    SetArgs(*config, parts);
  });
  return parts;
}

bool cpp_uart_all_config_parse(const char* ptr, size_t len, uart::all::Config<>* config) {
  // An empty Rust string gives a dangling pointer, which is not to be touched.
  std::string_view string = len == 0 ? std::string_view{} : std::string_view{ptr, len};
  std::optional parsed = uart::all::Config<>::Match(string);
  if (!parsed) {
    return false;
  }
  new (config) uart::all::Config<>{*parsed};
  return true;
}
