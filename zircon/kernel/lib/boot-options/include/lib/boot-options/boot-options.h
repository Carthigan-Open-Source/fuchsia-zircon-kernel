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
// These give the global instance, and are defined by the Rust `boot_options`
// crate (//zircon/kernel/lib/boot-options/src/ffi.rs) in the environments in
// which there is one: see BootOptions::Get() and BootOptions::GetMut(), which
// are what to call.  Each always returns the same address.
[[gnu::const]] const BootOptions* rust_boot_options_get();
[[gnu::const]] BootOptions* rust_boot_options_get_mut();

// Sets options from a UTF-8 command line: see BootOptions::SetMany().
void rust_boot_options_set(BootOptions* opts, char* cmdline, size_t len);

// Layout and copy helpers for opaque BootOptions allocation from C++.
[[gnu::const]] size_t rust_boot_options_size();
[[gnu::const]] size_t rust_boot_options_align();
BootOptions* rust_boot_options_copy(void* dst, const BootOptions* src);

// Field accessors defined in //zircon/kernel/lib/boot-options/src/ffi.rs
// for the subset of fields accessed by C++ phys code and tests.
[[gnu::pure]] bool rust_boot_options_bypass_debuglog(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_cprng_seed_require_cmdline(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_debug_boot_spin(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_enable_virtual_heap(const BootOptions* opts);
[[gnu::const]] const RedactedHex* rust_boot_options_entropy_mixin(const BootOptions* opts);
[[gnu::pure]] uint64_t rust_boot_options_heap_max_size_mb(const BootOptions* opts);
[[gnu::pure]] uint64_t rust_boot_options_memory_limit_mb(const BootOptions* opts);
[[gnu::pure]] uint32_t rust_boot_options_phys_backtrace_max(const BootOptions* opts);
[[gnu::pure]] uint32_t rust_boot_options_phys_print_stack_max(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_phys_verbose(const BootOptions* opts);
[[gnu::const]] const SmallString* rust_boot_options_select(const BootOptions* opts);
[[gnu::const]] const uart::all::Config<>* rust_boot_options_serial(const BootOptions* opts);
[[gnu::const]] const SmallString* rust_boot_options_userboot(const BootOptions* opts);
#ifdef __aarch64__
[[gnu::pure]] Arm64AlternateVbar rust_boot_options_arm64_alternate_vbar(const BootOptions* opts);
[[gnu::pure]] Arm64Atomics rust_boot_options_arm64_atomics(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_arm64_phys_mmu(const BootOptions* opts);
[[gnu::pure]] Arm64PhysPsciReset rust_boot_options_arm64_phys_psci_reset(const BootOptions* opts);
#endif
#ifdef __riscv
[[gnu::pure]] bool rust_boot_options_riscv64_phys_mmu(const BootOptions* opts);
#endif
#ifdef __x86_64__
[[gnu::pure]] bool rust_boot_options_x86_disable_spec_mitigations(const BootOptions* opts);
#endif

#ifndef _KERNEL
// Mutable field accessors are only defined where the storage provided is
// mutable (i.e., in phys).
[[gnu::const]] RedactedHex* rust_boot_options_entropy_mixin_mut(BootOptions* opts);
[[gnu::const]] uart::all::Config<>* rust_boot_options_serial_mut(BootOptions* opts);
[[gnu::const]] stdbind::optional<RamReservation>* rust_boot_options_test_ram_reserve_mut(
    BootOptions* opts);
#endif

#ifdef _KERNEL
// Constructs a default BootOptions at `opts`. Used only by
// //zircon/kernel/tests/boot_options_tests.rs to check that the Rust defaults
// match.
//
// TODO(https://fxbug.dev/576429247): Remove once the C++ defaults (i.e., the
// .inc files) are deleted.
void cpp_boot_options_init_default(ffi::Uninitialized<BootOptions>* opts);
#endif
}

struct BootOptions {
  // This returns the only instance of BootOptions that is expected to live
  // outside of test code. It is reached through the Rust `boot_options`
  // crate, and where it lives is a link-time matter of the environment:
  //
  //  * In phys, the phys runtime provides constant-initialized static
  //    storage.  The instance holds default values until the options are
  //    parsed, and is filled via GetMut().
  //
  //  * In the kernel proper, the instance is the one physboot handed off via
  //    kBootConstants; it is only ever read.
  //
  // Either way it is always valid and always the same object.  Elsewhere
  // (e.g., userland and host code) there is no global instance at all and this
  // is not to be called.
  [[gnu::const]] static const BootOptions& Get() { return *rust_boot_options_get(); }

  // This returns the same object as Get(), for direct mutation.  It is only
  // to be called where the storage provided is mutable (i.e., in phys).  Rust
  // code must not use a reference that it obtained from the crate's
  // `BootOptions::get()` beforehand once the object is modified through this.
  [[gnu::const]] static BootOptions& GetMut() { return *rust_boot_options_get_mut(); }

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
  // Any complaints are printed via printf.
  //
  // `cmdline` must be valid UTF-8 and, when non-empty, backed by writable
  // memory that doesn't overlap with `*this`. Only callable where the Rust
  // `boot-options` crate is linked (i.e., in the kernel and phys).
  void SetMany(std::string_view cmdline) {
    rust_boot_options_set(this, const_cast<char*>(cmdline.data()), cmdline.size());
  }

  // Overloads parse values of various types.
  // |Parse| returns true on successfully parsing the value.
#define OPTION_TYPE(T) bool Parse(std::string_view, T BootOptions::* member)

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
