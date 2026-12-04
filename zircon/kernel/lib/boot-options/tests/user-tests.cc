// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/576429247): Delete once there is enough testing in
// the boot-options Rust crate.

#include <lib/boot-options/boot-options.h>
#include <lib/boot-options/types.h>
#include <lib/fit/defer.h>

#include <zxtest/zxtest.h>

namespace {

constexpr size_t kFileSizeMax = 64;

//
// Retrieves the BootOptions member that stands in for those of a given type.
//
template <typename OptionType>
OptionType GetValue(const BootOptions& options);

template <>
bool GetValue<bool>(const BootOptions& options) {
  return options.aslr_disabled;
}

template <>
uint32_t GetValue<uint32_t>(const BootOptions& options) {
  return options.ktrace_bufsize;
}

template <>
uint64_t GetValue<uint64_t>(const BootOptions& options) {
  return options.memory_limit_mb;
}

template <>
SmallString GetValue<SmallString>(const BootOptions& options) {
  return options.select;
}

template <>
SerialDebugSyscalls GetValue<SerialDebugSyscalls>(const BootOptions& options) {
  return options.enable_serial_syscalls;
}

template <>
RedactedHex GetValue<RedactedHex>(const BootOptions& options) {
  return options.entropy_mixin;
}

template <>
AutoOr<uint32_t> GetValue<AutoOr<uint32_t>>(const BootOptions& options) {
  return options.smp_max_cpus;
}

template <>
AutoOr<uint64_t> GetValue<AutoOr<uint64_t>>(const BootOptions& options) {
  return options.pmm_checker_fill_size;
}

template <>
stdbind::optional<RamReservation> GetValue<stdbind::optional<RamReservation>>(
    const BootOptions& options) {
  return options.test_ram_reserve;
}

//
// Updates the BootOptions member that stands in for those of a given type.
//
template <typename OptionType>
void SetManyValue(BootOptions* options, OptionType value);

template <>
void SetManyValue<bool>(BootOptions* options, bool value) {
  options->aslr_disabled = value;
}

template <>
void SetManyValue<uint32_t>(BootOptions* options, uint32_t value) {
  options->ktrace_bufsize = value;
}

template <>
void SetManyValue<uint64_t>(BootOptions* options, uint64_t value) {
  options->memory_limit_mb = value;
}

template <>
void SetManyValue<SmallString>(BootOptions* options, SmallString value) {
  options->select = value;
}

template <>
void SetManyValue<SerialDebugSyscalls>(BootOptions* options, SerialDebugSyscalls value) {
  options->enable_serial_syscalls = value;
}

template <>
void SetManyValue<RedactedHex>(BootOptions* options, RedactedHex value) {
  options->entropy_mixin = value;
}

template <>
void SetManyValue<AutoOr<uint32_t>>(BootOptions* options, AutoOr<uint32_t> value) {
  options->smp_max_cpus = value;
}

template <>
void SetManyValue<AutoOr<uint64_t>>(BootOptions* options, AutoOr<uint64_t> value) {
  options->pmm_checker_fill_size = value;
}

template <>
void SetManyValue<stdbind::optional<RamReservation>>(BootOptions* options,
                                                     stdbind::optional<RamReservation> value) {
  options->test_ram_reserve = value;
}

//
// Compares values of a particular option type.
//
template <typename OptionType>
void CompareValues(const OptionType& lhs, const OptionType& rhs) {
  EXPECT_EQ(lhs, rhs);
}

template <>
void CompareValues<SmallString>(const SmallString& lhs, const SmallString& rhs) {
  // SmallStrings are null-terminated.
  EXPECT_STREQ(lhs.data(), rhs.data());
}

template <>
void CompareValues<stdbind::optional<RamReservation>>(
    const stdbind::optional<RamReservation>& lhs, const stdbind::optional<RamReservation>& rhs) {
  ASSERT_EQ(lhs.has_value(), rhs.has_value());
  if (lhs.has_value()) {
    std::optional lhs_std = lhs.to_std();
    std::optional rhs_std = rhs.to_std();
    EXPECT_EQ(lhs_std->size, rhs_std->size);
    ASSERT_EQ(lhs_std->paddr.has_value(), rhs_std->paddr.has_value());
    if (lhs_std->paddr.has_value()) {
      EXPECT_EQ(*lhs_std->paddr.to_std(), *rhs_std->paddr.to_std());
    }
  }
}

//
// Tests, templated by option type.
//
template <typename OptionType>
void TestParsing(std::string_view name, std::string_view to_set, OptionType expected_value) {
  FILE* f = tmpfile();
  auto cleanup = fit::defer([f]() { fclose(f); });

  BootOptions options;
  options.SetMany(to_set, f);

  rewind(f);
  char buff[kFileSizeMax];
  size_t n = fread(buff, 1, kFileSizeMax, f);
  ASSERT_EQ(0, ferror(f), "failed to read file: %s", strerror(errno));
  ASSERT_EQ(0, n, "unexpected error while setting: %.*s", static_cast<int>(n), buff);

  auto actual_value = GetValue<OptionType>(options);
  CompareValues(expected_value, actual_value);
}

template <typename OptionType>
void TestUnparsing(std::string_view name, OptionType value, std::string_view expected_shown) {
  // TODO: use fbl::unique_FILE when available.
  FILE* f = tmpfile();
  auto cleanup = fit::defer([f]() { fclose(f); });

  BootOptions options;
  SetManyValue(&options, value);

  ASSERT_EQ(0, options.Show(name, false, f));

  char buff[kFileSizeMax];
  rewind(f);  // Without this line, test cases fail. tmpfile is being reused despite being closed?!
  size_t n = fread(buff, 1, kFileSizeMax, f);
  ASSERT_EQ(0, ferror(f), "failed to read file: %s", strerror(errno));
  ASSERT_EQ(expected_shown.size(), n, "did not show as much as expected: \"%.*s\"",
            static_cast<int>(n), buff);
  EXPECT_EQ(0, memcmp(expected_shown.data(), buff, n), "unexpected file contents: \"%.*s\"",
            static_cast<int>(n), buff);
}

TEST(ParsingTests, DefaultBoolValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "", false));
}

TEST(ParsingTests, FalseyBoolValues) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<bool>("aslr.disable", false, "aslr.disable=false\n"));

  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "aslr.disable=0", false));

  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "aslr.disable=off", false));
}

TEST(ParsingTests, TruthyBoolValues) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "aslr.disable=true", true));

  // A truthy value is by definition anything that isn't falsey (see above).
  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "aslr.disable=", true));
  ASSERT_NO_FATAL_FAILURE(TestParsing<bool>("aslr.disable", "aslr.disable=anything", true));
}

TEST(UnparsingTests, FalseBoolValue) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<bool>("aslr.disable", false, "aslr.disable=false\n"));
}

TEST(UnparsingTests, TrueBoolValue) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<bool>("aslr.disable", true, "aslr.disable=true\n"));
}

TEST(ParsingTests, DefaultUint32Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint32_t>("ktrace.bufsize", "", 32));
}

TEST(ParsingTests, BasicUint32Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint32_t>("ktrace.bufsize", "ktrace.bufsize=123", 123));
}

TEST(ParsingTests, HexUint32Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint32_t>("ktrace.bufsize", "ktrace.bufsize=0x123", 0x123));
}

TEST(ParsingTests, NegativeUint32Value) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<uint32_t>("ktrace.bufsize", "ktrace.bufsize=-123", ~uint32_t{123} + 1));
}

TEST(UnparsingTests, BasicUint32Value) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<uint32_t>("ktrace.bufsize", 123, "ktrace.bufsize=0x7b\n"));
}

TEST(ParsingTests, DefaultUint64Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint64_t>("kernel.memory-limit-mb", "", 0));
}

TEST(ParsingTests, BasicUint64Value) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<uint64_t>("kernel.memory-limit-mb", "kernel.memory-limit-mb=456", 456));
}

TEST(ParsingTests, HexUint64Value) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<uint64_t>("kernel.memory-limit-mb", "kernel.memory-limit-mb=0x456", 0x456));
}

TEST(ParsingTests, NegativeUint64Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint64_t>("kernel.memory-limit-mb",
                                                "kernel.memory-limit-mb=-456", ~uint64_t{456} + 1));
}

TEST(ParsingTests, LargeUint64Value) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<uint64_t>(
      "kernel.memory-limit-mb", "kernel.memory-limit-mb=0x87654321012345678", 0x7654321012345678));
}

TEST(UnparsingTests, BasicUint64Value) {
  ASSERT_NO_FATAL_FAILURE(
      TestUnparsing<uint64_t>("kernel.memory-limit-mb", 456, "kernel.memory-limit-mb=0x1c8\n"));
}

TEST(ParsingTests, DefaultSmallStringValue) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<SmallString>("kernel.select", "", {'z', 'i', 'r', 'c', 'o', 'n', '\0'}));
}

TEST(ParsingTests, BasicSmallStringValue) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<SmallString>("kernel.select", "kernel.select=new-value",
                               {'n', 'e', 'w', '-', 'v', 'a', 'l', 'u', 'e', '\0'}));
}

TEST(ParsingTests, LargeSmallStringValue) {
  constexpr SmallString kSevenAlphabetsTruncated = {
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', 'd',  'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',  //
      'o', 'p', 'q', 'r',  's', 't', 'u', 'v', 'w', 'x', 'y', 'z',            //
      'a', 'b', 'c', '\0',                                                    //
  };

  ASSERT_NO_FATAL_FAILURE(TestParsing<SmallString>("kernel.select",
                                                   "kernel.select="  // Seven alphabets.
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz"
                                                   "abcdefghijklmnopqrstuvwxyz",
                                                   kSevenAlphabetsTruncated));
}

TEST(UnparsingTests, BasicSmallStringValue) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<SmallString>(
      "kernel.select", {'n', 'e', 'w', '-', 'v', 'a', 'l', 'u', 'e', '\0'},
      "kernel.select=new-value\n"));
}

TEST(ParsingTests, DefaultEnumValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>("kernel.enable-serial-syscalls", "",
                                                           SerialDebugSyscalls::kDisabled));
  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>(
      "kernel.enable-serial-syscalls", "kernel.enable-serial-syscalls=notanenum",
      SerialDebugSyscalls::kDisabled));
}

TEST(ParsingTests, BasicEnumValues) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>("kernel.enable-serial-syscalls",
                                                           "kernel.enable-serial-syscalls=false",
                                                           SerialDebugSyscalls::kDisabled));

  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>("kernel.enable-serial-syscalls",
                                                           "kernel.enable-serial-syscalls=true",
                                                           SerialDebugSyscalls::kEnabled));

  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>(
      "kernel.enable-serial-syscalls", "kernel.enable-serial-syscalls=output-only",
      SerialDebugSyscalls::kOutputOnly));
}

TEST(ParsingTests, UnknownEnumValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<SerialDebugSyscalls>("kernel.enable-serial-syscalls",
                                                           "kernel.enable-serial-syscalls=unknown",
                                                           SerialDebugSyscalls::kDisabled));
}

TEST(UnparsingTests, BasicEnumValues) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<SerialDebugSyscalls>(
      "kernel.enable-serial-syscalls", SerialDebugSyscalls::kDisabled,
      "kernel.enable-serial-syscalls=false\n"));

  ASSERT_NO_FATAL_FAILURE(TestUnparsing<SerialDebugSyscalls>(
      "kernel.enable-serial-syscalls", SerialDebugSyscalls::kEnabled,
      "kernel.enable-serial-syscalls=true\n"));

  ASSERT_NO_FATAL_FAILURE(TestUnparsing<SerialDebugSyscalls>(
      "kernel.enable-serial-syscalls", SerialDebugSyscalls::kOutputOnly,
      "kernel.enable-serial-syscalls=output-only\n"));
}

TEST(ParsingTests, DefaultRedatedHexValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<RedactedHex>("kernel.entropy-mixin", "", {}));
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<RedactedHex>("kernel.entropy-mixin", "kernel.entropy-mixin=THISISNOTHEX", {}));
}

TEST(ParsingTests, BasicRedatedHexValue) {
  // If we inline, the string will point to rodata, which will result in a
  // segmentation fault on redaction.
  const char to_set[] = "kernel.entropy-mixin=abc123";
  ASSERT_NO_FATAL_FAILURE(TestParsing<RedactedHex>("kernel.entropy-mixin", to_set,
                                                   {
                                                       .hex = {'a', 'b', 'c', '1', '2', '3', '\0'},
                                                       .len = 6,
                                                   }));
  EXPECT_STREQ("kernel.entropy-mixin=xxxxxx", to_set);
}

TEST(ParsingTests, NonHexRedatedHexValue) {
  // We expect neither the updating of the BootOptions member nor redaction
  // when non-hex characters are present (e.g., 'x', 'y', or 'z').
  const char to_set[] = "kernel.entropy-mixin=xyz123";
  ASSERT_NO_FATAL_FAILURE(TestParsing<RedactedHex>("kernel.entropy-mixin", to_set, {}));
  EXPECT_STREQ("kernel.entropy-mixin=xyz123", to_set);
}

TEST(UnparsingTests, BasicRedatedHexValue) {
  ASSERT_NO_FATAL_FAILURE(
      TestUnparsing<RedactedHex>("kernel.entropy-mixin",
                                 {
                                     .hex = {'a', 'b', 'c', '1', '2', '3', '\0'},
                                     .len = 6,
                                 },
                                 "kernel.entropy-mixin=<redacted.6.hex.chars>\n"));
}

TEST(UnparsingTests, EmptyRedatedHexValue) {
  ASSERT_NO_FATAL_FAILURE(
      TestUnparsing<RedactedHex>("kernel.entropy-mixin", {}, "kernel.entropy-mixin=\n"));
}

TEST(ParsingTests, AutoOrUint32Default) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint32_t>>("kernel.smp.maxcpus", "", {}));
}

TEST(ParsingTests, AutoOrUint32Auto) {
  ASSERT_NO_FATAL_FAILURE(
      TestParsing<AutoOr<uint32_t>>("kernel.smp.maxcpus", "kernel.smp.maxcpus=auto", {}));
}

TEST(ParsingTests, AutoOrUint32BasicValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint32_t>>(
      "kernel.smp.maxcpus", "kernel.smp.maxcpus=123", AutoOr<uint32_t>{123}));
}

TEST(ParsingTests, AutoOrUint32Unparsable) {
  // We expect no change if an unparsable value.
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint32_t>>(
      "kernel.smp.maxcpus", "kernel.smp.maxcpus=neither-auto-nor-int", {}));

  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint32_t>>(
      "kernel.smp.maxcpus", "kernel.smp.maxcpus=123", AutoOr<uint32_t>{123}));

  // And we expect a formerly set value to be reset with an unparsable one.
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint32_t>>(
      "kernel.smp.maxcpus", "kernel.smp.maxcpus=neither-auto-nor-int", AutoOr<uint32_t>{}));
}

TEST(UnparsingTests, AutoOrUint32Auto) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<AutoOr<uint32_t>>("kernel.smp.maxcpus", AutoOr<uint32_t>{},
                                                          "kernel.smp.maxcpus=auto\n"));
}

TEST(UnparsingTests, AutoOrUint32BasicValue) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<AutoOr<uint32_t>>(
      "kernel.smp.maxcpus", AutoOr<uint32_t>{123}, "kernel.smp.maxcpus=0x7b\n"));
}

TEST(ParsingTests, AutoOrUint64Default) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>("kernel.pmm-checker.fill-size", "", {}));
}

TEST(ParsingTests, AutoOrUint64Auto) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>("kernel.pmm-checker.fill-size",
                                                        "kernel.pmm-checker.fill-size=auto", {}));
}

TEST(ParsingTests, AutoOrUint64BasicValue) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>(
      "kernel.pmm-checker.fill-size", "kernel.pmm-checker.fill-size=456", AutoOr<uint64_t>{456}));
}

TEST(ParsingTests, AutoOrUint64Unparsable) {
  // We expect no change if an unparsable value.
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>(
      "kernel.pmm-checker.fill-size", "kernel.pmm-checker.fill-size=neither-auto-nor-int", {}));

  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>(
      "kernel.pmm-checker.fill-size", "kernel.pmm-checker.fill-size=456", AutoOr<uint64_t>{456}));

  // And we expect a formerly set value to be reset with an unparsable one.
  ASSERT_NO_FATAL_FAILURE(TestParsing<AutoOr<uint64_t>>(
      "kernel.pmm-checker.fill-size", "kernel.pmm-checker.fill-size=neither-auto-nor-int",
      AutoOr<uint64_t>{}));
}

TEST(UnparsingTests, AutoOrUint64Auto) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<AutoOr<uint64_t>>(
      "kernel.pmm-checker.fill-size", AutoOr<uint64_t>{}, "kernel.pmm-checker.fill-size=auto\n"));
}

TEST(UnparsingTests, AutoOrUint64BasicValue) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<AutoOr<uint64_t>>("kernel.pmm-checker.fill-size",
                                                          AutoOr<uint64_t>{456},
                                                          "kernel.pmm-checker.fill-size=0x1c8\n"));
}

TEST(ParsingTests, SetManyAdditivity) {
  FILE* f = tmpfile();
  auto cleanup = fit::defer([f]() { fclose(f); });

  BootOptions options;
  options.aslr_disabled = false;
  options.ktrace_bufsize = 0;
  options.memory_limit_mb = 0;

  options.SetMany("aslr.disable=true ktrace.bufsize=123", f);
  EXPECT_TRUE(options.aslr_disabled);
  EXPECT_EQ(123, options.ktrace_bufsize);
  EXPECT_EQ(0, options.memory_limit_mb);

  options.SetMany("aslr.disable=false kernel.memory-limit-mb=456", f);
  EXPECT_FALSE(options.aslr_disabled);
  EXPECT_EQ(123, options.ktrace_bufsize);
  EXPECT_EQ(456, options.memory_limit_mb);

  char buff[kFileSizeMax];
  size_t n = fread(buff, 1, kFileSizeMax, f);
  ASSERT_EQ(0, ferror(f), "failed to read file: %s", strerror(errno));
  ASSERT_EQ(0, n, "unexpected error while setting: %.*s", static_cast<int>(n), buff);
}

TEST(ParsingTests, UnknownValueResetsToDefault) {
  FILE* f = tmpfile();
  auto cleanup = fit::defer([f]() { fclose(f); });

  BootOptions options;
  // Needs to be backed by mutable storage, so Redact can update in place.
  std::string command_line =
      "ktrace.bufsize=1 kernel.memory-limit-mb=1 "
      "kernel.enable-serial-syscalls=true "
      "ktrace.bufsize=notint kernel.memory-limit-mb=notint "
      "kernel.enable-serial-syscalls=notenum";

  // valid then invalid values.
  options.SetMany(command_line, f);
  EXPECT_EQ(32, options.ktrace_bufsize);
  EXPECT_EQ(0, options.memory_limit_mb);
  EXPECT_EQ(SerialDebugSyscalls::kDisabled, options.enable_serial_syscalls);

  command_line =
      "ktrace.bufsize=1 kernel.memory-limit-mb=1 "
      "kernel.enable-serial-syscalls=true "
      "ktrace.bufsize=notint kernel.memory-limit-mb=notint "
      "kernel.enable-serial-syscalls=notenum "
      "ktrace.bufsize=1 kernel.memory-limit-mb=1 "
      "kernel.enable-serial-syscalls=output-only";
  // Now repeat with a valid option after an unknown value.
  options.SetMany(command_line, f);
  EXPECT_EQ(1, options.ktrace_bufsize);
  EXPECT_EQ(1, options.memory_limit_mb);
  EXPECT_EQ(SerialDebugSyscalls::kOutputOnly, options.enable_serial_syscalls);

  char buff[kFileSizeMax];
  size_t n = fread(buff, 1, kFileSizeMax, f);
  ASSERT_EQ(0, ferror(f), "failed to read file: %s", strerror(errno));
  ASSERT_EQ(0, n, "unexpected error while setting: %.*s", static_cast<int>(n), buff);
}

TEST(BootOptionTests, StringSanitization) {
  // Printable ASCII characters are left alone.
  {
    constexpr std::string_view kIn =
        " !\"#$%&\'()*+,-./"
        "0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";
    std::string_view expected = kIn;

    char out[kIn.size()];
    std::string_view sanitized{out, BootOptions::SanitizeString(out, sizeof(out), kIn)};
    ASSERT_EQ(expected.size(), sanitized.size());
    EXPECT_BYTES_EQ(expected.data(), sanitized.data(), expected.size());
  }

  // All whitespace becomes plain space.
  {
    constexpr std::string_view kIn = "abc\t\n\r123";
    std::string_view expected = "abc   123";

    char out[kIn.size()];
    std::string_view sanitized{out, BootOptions::SanitizeString(out, sizeof(out), kIn)};
    ASSERT_EQ(expected.size(), sanitized.size());
    EXPECT_BYTES_EQ(expected.data(), sanitized.data(), expected.size());
  }

  // Other characters become periods.
  {
    // \t, \n, \r are 9, 10, 13, respectively.
    constexpr char kIn[] = {'a', 'b', 'c', 0,  1,  2,  3,  4,  5,   6,   7,   8,
                            11,  12,  14,  15, 16, 17, 18, 19, 20,  21,  22,  23,
                            24,  25,  26,  27, 28, 29, 30, 31, 127, '1', '2', '3'};
    std::string_view expected = "abc..............................123";

    char out[std::size(kIn)];
    std::string_view sanitized{out,
                               BootOptions::SanitizeString(out, sizeof(out), {kIn, sizeof(kIn)})};
    ASSERT_EQ(expected.size(), sanitized.size());
    EXPECT_BYTES_EQ(expected.data(), sanitized.data(), expected.size());
  }
}

TEST(ParsingTests, EmptyRamReservation) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", "kernel.test.ram.reserve=", stdbind::optional<RamReservation>{}));
}

TEST(UnparsingTests, EmptyRamReservation) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", stdbind::optional<RamReservation>{},
      "kernel.test.ram.reserve=\n"));
}

constexpr RamReservation kTestRamReservation = {.size = 0x8000};
constexpr RamReservation kTestRamReservationWithPaddr = {
    .paddr = 0x1234000,
    .size = 0x8000,
};

TEST(ParsingTests, RamReservation) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", "kernel.test.ram.reserve=0x8000",
      stdbind::optional<RamReservation>{kTestRamReservation}));
}

TEST(UnparsingTests, RamReservation) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", stdbind::optional<RamReservation>{kTestRamReservation},
      "kernel.test.ram.reserve=0x8000\n"));
}

TEST(ParsingTests, RamReservationWithPaddr) {
  ASSERT_NO_FATAL_FAILURE(TestParsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", "kernel.test.ram.reserve=0x8000,0x1234000",
      stdbind::optional<RamReservation>{kTestRamReservationWithPaddr}));
}

TEST(UnparsingTests, RamReservationWithPaddr) {
  ASSERT_NO_FATAL_FAILURE(TestUnparsing<stdbind::optional<RamReservation>>(
      "kernel.test.ram.reserve", stdbind::optional<RamReservation>{kTestRamReservationWithPaddr},
      "kernel.test.ram.reserve=0x8000,0x1234000\n"));
}

}  // namespace
