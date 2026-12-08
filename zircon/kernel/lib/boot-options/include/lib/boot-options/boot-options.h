// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_
#define ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_

#include <lib/stdbind/optional.h>
#include <lib/uart/all.h>
#include <stdio.h>
#include <zircon/assert.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string_view>

#include "types.h"

#ifdef _KERNEL
#include <kernel/ffi.h>
#endif

struct BootOptions;

extern "C" {
#ifdef _KERNEL
// Returns the global instance. Used by the Rust `BootOptions::get()`
// (//zircon/kernel/lib/boot-options/src/lib.rs).
//
// TODO(https://fxbug.dev/576429247): Remove once the global instance is
// defined in Rust.
const BootOptions* cpp_boot_options_get();

// The rest are for testing the Rust BootOptions against this one, and are used
// only by //zircon/kernel/tests/boot_options_tests.rs.

// Constructs a default BootOptions at `opts`. Used to check that the Rust
// defaults match.
//
// TODO(https://fxbug.dev/576429247): Remove once the C++ defaults (i.e., the
// .inc files) are deleted.
void cpp_boot_options_init_default(ffi::Uninitialized<BootOptions>* opts);

// Writes out what BootOptions::Show() does to the given buffer, truncating if
// need be and leaving room for a NUL terminator. Returns the number of bytes
// written. Used to check that the Rust `for_each_option()` gives the same
// names, values, and defaults.
//
// TODO(https://fxbug.dev/576429247): Remove once BootOptions::Show() is
// deleted.
size_t cpp_boot_options_show(const BootOptions* opts, bool defaults, char* buffer, size_t size);
#endif
}

struct BootOptions {
  // This returns the only instance of BootOptions that is expected to live
  // outside of test code. Where that instance lives is a compile-time matter
  // of the environment:
  //
  //  * In phys, the library itself provides constant-initialized static
  //    storage.  The instance holds default values until the options are
  //    parsed, and is filled via GetMut().
  //
  //  * In the kernel proper, the instance is the one physboot handed off via
  //    kBootConstants; it is only ever read.
  //
  // Either way it is always valid and always the same object.  Elsewhere
  // (e.g., userland and host code) there is no global instance at all and this
  // is not defined.
  [[gnu::const]] static const BootOptions& Get();

  // This returns the same object as Get(), for direct mutation.  It is only
  // defined where the library provides the storage (i.e., in phys).
  [[gnu::const]] static BootOptions& GetMut();

  // General string values get this done to each character.
  static constexpr char SanitizeChar(char c) {
    switch (c) {
      // Only printable ASCII characters come through as is.
      case ' ' ... '~':
        return c;

        // Other whitespace chars become ' '.
      case '\n':
      case '\r':
      case '\t':
        return ' ';

        // Anything else becomes '.'.
      default:
        return '.';
    }
  }

  // Return the length in the out buffer filled with the sanitized contents of
  // the input string.
  static size_t SanitizeString(char* out, size_t out_size, std::string_view in) {
    ZX_ASSERT(out_size >= in.size());
    return std::transform(in.begin(), in.end(), out, SanitizeChar) - out;
  }

  // This modifies the string in place even though it's const.
  static void Redact(std::string_view string) {
    if (string.empty()) {
      return;
    }
    constexpr char kRedacted = 'x';
    char* begin = const_cast<char*>(string.data());
    char* end = begin + string.size();
    std::fill(begin, end, kRedacted);
  }

  // Parse a string to an integer in C syntax.
  static std::optional<int64_t> ParseInt(std::string_view, std::string_view* rest = nullptr);

  // Split the command line into words and parse each one as an option.  This
  // can be called multiple times with separate command line fragments.  Each
  // word is processed in order and sets its corresponding member in this
  // struct, replacing any earlier option argument or the initial default.
  // If complain is set, print messages there if a key is not recognized.
  void SetMany(std::string_view cmdline, FILE* complain = nullptr);

  // Display the key, its value, and its default.
  int Show(std::string_view key, bool defaults = true, FILE* out = stdout) const;

  // Display all keys, values, and defaults.
  void Show(bool defaults = true, FILE* out = stdout) const;

  // Write out "key=value".
  template <typename T>
  static void Print(std::string_view key, const T& value, FILE* out = stdout) {
    fprintf(out, "%.*s=", static_cast<int>(key.size()), key.data());
    PrintValue(value, out);
  }

  // Overloads parse and print values of various types.
  // |Parse| returns true on successfully parsing the value.
#define OPTION_TYPE(T)                                   \
  bool Parse(std::string_view, T BootOptions::* member); \
  static void PrintValue(const T& value, FILE* out = stdout)

  OPTION_TYPE(bool);
  OPTION_TYPE(uint64_t);
  OPTION_TYPE(uint32_t);
  OPTION_TYPE(uint8_t);
  OPTION_TYPE(SmallString);
  OPTION_TYPE(RedactedHex);
  OPTION_TYPE(AutoOr<uint32_t>);
  OPTION_TYPE(AutoOr<uint64_t>);
  OPTION_TYPE(OomBehavior);
  OPTION_TYPE(EntropyTestSource);
  OPTION_TYPE(SerialDebugSyscalls);
  OPTION_TYPE(PageTableEvictionPolicy);
  OPTION_TYPE(FairPlacementAffinity);
  OPTION_TYPE(RootJobBehavior);
  OPTION_TYPE(ScannerLruAction);
  OPTION_TYPE(CompressionStrategy);
  OPTION_TYPE(CompressionStorageStrategy);
  OPTION_TYPE(CheckFailAction);
  OPTION_TYPE(CheckerEnable);
  OPTION_TYPE(stdbind::optional<RamReservation>);

#ifdef __aarch64__
  ARM64_OPTION_TYPES(OPTION_TYPE)
#endif

#ifdef __riscv
  RISCV64_OPTION_TYPES(OPTION_TYPE)
#endif

#ifdef __x86_64__
  X86_OPTION_TYPES(OPTION_TYPE)
#endif

  OPTION_TYPE(uart::all::Config<>);

#undef OPTION_TYPE

  struct WordResult {
    std::string_view key;
    bool known = false;
  };

  // Returns true if the command-line word matches a known "key=value" or "key"
  // string.  If the value was parsable for the type of the key's member, then
  // the member was updated, else it wasn't touched (but still returns true).
  WordResult ParseWord(std::string_view);

#define DEFINE_OPTION(name, type, member, init) type member init;
#include "options.inc"
#undef DEFINE_OPTION
};

#endif  // ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_
