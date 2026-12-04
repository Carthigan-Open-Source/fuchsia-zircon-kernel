// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/576429247): Delete once there is enough testing in
// the boot-options Rust crate.

#include <lib/boot-options/boot-options.h>
#include <lib/unittest/unittest.h>
#include <string-file.h>

#include <fbl/alloc_checker.h>
#include <ktl/algorithm.h>
#include <ktl/array.h>
#include <ktl/string_view.h>
#include <ktl/unique_ptr.h>

#include <ktl/enforce.h>

// We exercise basic boot option functionality here, with an aim toward
// covering the (libc/ktl) behavior that would be sufficiently different in the
// phys and kernel environments. More generic and involved tests are left to
// userland.

namespace {

constexpr size_t kFileSizeMax = 64;

// Can be wrapped by FILE to give a file pointer whose contents may be
// trivially accessed.
class CapturedFile : public StringFile {
 public:
  CapturedFile() : StringFile(buffer_) {}

  bool ContentsMatchExactly(ktl::string_view expected) const {
    auto actual = used_region();
    if (actual.size() != expected.size()) {
      return false;
    }
    return ktl::string_view(actual.data(), actual.size()) == expected;
  }

  bool IsEmpty() const { return used_region().empty(); }

 private:
  ktl::array<char, kFileSizeMax> buffer_ = {};
};

#ifdef _KERNEL

using BootOptionsPtr = ktl::unique_ptr<BootOptions>;

#else  // !_KERNEL

using BootOptionsPtr = BootOptions*;

#endif

// Provides an instance of boot options->for a test to use.
BootOptionsPtr MakeBootOptions() {
#ifdef _KERNEL

  fbl::AllocChecker ac;
  auto options = ktl::make_unique<BootOptions>(&ac);
  if (!ac.check()) {
    options = nullptr;
  }
  return options;

#else  // !_KERNEL

  static BootOptions options;
  options = {};
  return &options;

#endif
}

bool ParseBool() {
  BEGIN_TEST;

  // Default value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    EXPECT_FALSE(options->aslr_disabled);
  }

  // true.
  {
    CapturedFile file;
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = false;
    options->SetMany("aslr.disable=true", &file);
    EXPECT_TRUE(options->aslr_disabled);
    EXPECT_TRUE(file.IsEmpty());
  }

  // false.
  {
    CapturedFile file;
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    options->SetMany("aslr.disable=false", &file);
    EXPECT_FALSE(options->aslr_disabled);
    EXPECT_TRUE(file.IsEmpty());
  }

  {  // "0" should be falsey.
    CapturedFile file;
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    options->SetMany("aslr.disable=0", &file);
    EXPECT_FALSE(options->aslr_disabled);
    EXPECT_TRUE(file.IsEmpty());
  }

  {  // "off" should be falsey.
    CapturedFile file;
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    options->SetMany("aslr.disable=off", &file);
    EXPECT_FALSE(options->aslr_disabled);
    EXPECT_TRUE(file.IsEmpty());
  }

  END_TEST;
}

bool UnparseBool() {
  BEGIN_TEST;

  // true.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;

    constexpr ktl::string_view kExpected = "aslr.disable=true\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("aslr.disable", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // false.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = false;

    constexpr ktl::string_view kExpected = "aslr.disable=false\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("aslr.disable", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  END_TEST;
}

bool ParseUint32() {
  BEGIN_TEST;

  // Default value
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    EXPECT_EQ(32u, options->ktrace_bufsize);
  }

  // 321.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->ktrace_bufsize = 0u;
    options->SetMany("ktrace.bufsize=321", &file);
    EXPECT_EQ(321u, options->ktrace_bufsize);
    EXPECT_TRUE(file.IsEmpty());
  }

  // 0x123: hex notation is kosher.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->ktrace_bufsize = 0u;
    options->SetMany("ktrace.bufsize=0x123", &file);
    EXPECT_EQ(0x123u, options->ktrace_bufsize);
    EXPECT_TRUE(file.IsEmpty());
  };

  // -123.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->ktrace_bufsize = 0u;
    options->SetMany("ktrace.bufsize=-123", &file);
    EXPECT_EQ(~uint32_t{123u} + 1, options->ktrace_bufsize);
    EXPECT_TRUE(file.IsEmpty());
  };

  // Unparsable values are reset to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->ktrace_bufsize = 456;
    options->SetMany("ktrace.bufsize=not-a-uint32", &file);
    EXPECT_EQ(32u, options->ktrace_bufsize);
    EXPECT_TRUE(file.IsEmpty());
  };

  // Bits after 32 are truncated.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->ktrace_bufsize = 0u;
    options->SetMany("ktrace.bufsize=0x987654321", &file);
    EXPECT_EQ(uint32_t{0x87654321}, options->ktrace_bufsize);
    EXPECT_TRUE(file.IsEmpty());
  };

  END_TEST;
}

bool UnparseUint32() {
  BEGIN_TEST;

  // 123.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->ktrace_bufsize = 123u;

    constexpr ktl::string_view kExpected = "ktrace.bufsize=0x7b\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("ktrace.bufsize", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // 0x123.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->ktrace_bufsize = 0x123u;

    constexpr ktl::string_view kExpected = "ktrace.bufsize=0x123\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("ktrace.bufsize", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // -123.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->ktrace_bufsize = ~uint32_t{123u} + 1;

    constexpr ktl::string_view kExpected = "ktrace.bufsize=0xffffff85\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("ktrace.bufsize", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  END_TEST;
}

bool ParseUint64() {
  BEGIN_TEST;

  // Default value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    EXPECT_EQ(0u, options->memory_limit_mb);
  }

  // 654.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->memory_limit_mb = 0u;
    options->SetMany("kernel.memory-limit-mb=654", &file);
    EXPECT_EQ(654u, options->memory_limit_mb);
    EXPECT_TRUE(file.IsEmpty());
  }

  // 0x456: hex notation is kosher.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->memory_limit_mb = 0u;
    options->SetMany("kernel.memory-limit-mb=0x456", &file);
    EXPECT_EQ(0x456u, options->memory_limit_mb);
    EXPECT_TRUE(file.IsEmpty());
  };

  // -456.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->memory_limit_mb = 0u;
    options->SetMany("kernel.memory-limit-mb=-456", &file);
    EXPECT_EQ(~uint64_t{456u} + 1, options->memory_limit_mb);
    EXPECT_TRUE(file.IsEmpty());
  };

  // Unparsable values reset value to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->memory_limit_mb = 1234;
    options->SetMany("kernel.memory-limit-mb=not-a-uint64", &file);
    EXPECT_EQ(0u, options->memory_limit_mb);
    EXPECT_TRUE(file.IsEmpty());
  };

  // Bits after 64 are truncated.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->memory_limit_mb = 0u;
    options->SetMany("kernel.memory-limit-mb=0x87654321012345678", &file);
    EXPECT_EQ(uint64_t{0x7654321012345678}, options->memory_limit_mb);
    EXPECT_TRUE(file.IsEmpty());
  };

  END_TEST;
}

bool UnparseUint64() {
  BEGIN_TEST;

  // 456u.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->memory_limit_mb = 456u;

    constexpr ktl::string_view kExpected = "kernel.memory-limit-mb=0x1c8\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.memory-limit-mb", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // 0x456u.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->memory_limit_mb = 0x456u;

    constexpr ktl::string_view kExpected = "kernel.memory-limit-mb=0x456\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.memory-limit-mb", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // -456u.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->memory_limit_mb = ~uint64_t{456u} + 1;

    constexpr ktl::string_view kExpected = "kernel.memory-limit-mb=0xfffffffffffffe38\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.memory-limit-mb", false, &file));

    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  END_TEST;
}

bool ParseSmallString() {
  BEGIN_TEST;

  // Default value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    constexpr SmallString kDefault = {'z', 'i', 'r', 'c', 'o', 'n', '\0'};
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kDefault.data(), options->select.data()));
  }

  // new-value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    constexpr SmallString kNew = {'n', 'e', 'w', '-', 'v', 'a', 'l', 'u', 'e', '\0'};
    CapturedFile file;
    options->select = {};
    options->SetMany("kernel.select=new-value", &file);
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kNew.data(), options->select.data()));
    EXPECT_TRUE(file.IsEmpty());
  }

  {  // Multi-world values are not permitted.
    constexpr SmallString kFirst = {'f', 'i', 'r', 's', 't', '\0'};
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->select = {};
    options->SetMany("kernel.select=first second", &file);
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kFirst.data(), options->select.data()));
    EXPECT_FALSE(file.IsEmpty());  // File your complaints here.
  }

  {  // Too big.

    // clang-format off
    constexpr SmallString kSevenAlphabetsTruncated = {
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n',
      'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
      'a', 'b', 'c', '\0',
    };

    // clang-format on
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->select = {};
    options->SetMany(
        "kernel.select="  // Seven alphabets.
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz"
        "abcdefghijklmnopqrstuvwxyz",
        &file);
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kSevenAlphabetsTruncated.data(), options->select.data()));
    EXPECT_TRUE(file.IsEmpty());
  }

  END_TEST;
}

bool UnparseSmallString() {
  BEGIN_TEST;

  // new-value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->select = {'n', 'e', 'w', '-', 'v', 'a', 'l', 'u', 'e', '\0'};

    constexpr ktl::string_view kExpected = "kernel.select=new-value\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.select", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  END_TEST;
}

bool ParseEnum() {
  BEGIN_TEST;

  // Default value.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    EXPECT_EQ(SerialDebugSyscalls::kDisabled, options->enable_serial_syscalls);
  }

  // kEnabled.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->enable_serial_syscalls = SerialDebugSyscalls::kDisabled;
    options->SetMany("kernel.enable-serial-syscalls=true", &file);
    EXPECT_EQ(SerialDebugSyscalls::kEnabled, options->enable_serial_syscalls);
    EXPECT_TRUE(file.IsEmpty());
  }

  // kOutputOnly.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->enable_serial_syscalls = SerialDebugSyscalls::kDisabled;
    options->SetMany("kernel.enable-serial-syscalls=output-only", &file);
    EXPECT_EQ(SerialDebugSyscalls::kOutputOnly, options->enable_serial_syscalls);
    EXPECT_TRUE(file.IsEmpty());
  }

  // Unparsable values reset value to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    CapturedFile file;
    options->enable_serial_syscalls = SerialDebugSyscalls::kOutputOnly;
    options->SetMany("kernel.enable-serial-syscalls=unknown", &file);
    EXPECT_EQ(SerialDebugSyscalls::kDisabled, options->enable_serial_syscalls);
    EXPECT_TRUE(file.IsEmpty());
  }

  END_TEST;
}

bool UnparseEnum() {
  BEGIN_TEST;

  // kDisabled.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->enable_serial_syscalls = SerialDebugSyscalls::kDisabled;

    constexpr ktl::string_view kExpected = "kernel.enable-serial-syscalls=false\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.enable-serial-syscalls", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
    ;
  }

  // kEnabled.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->enable_serial_syscalls = SerialDebugSyscalls::kEnabled;

    constexpr ktl::string_view kExpected = "kernel.enable-serial-syscalls=true\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.enable-serial-syscalls", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  // kOutputOnly.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->enable_serial_syscalls = SerialDebugSyscalls::kOutputOnly;

    constexpr ktl::string_view kExpected = "kernel.enable-serial-syscalls=output-only\n";
    CapturedFile file;
    ASSERT_EQ(0, options->Show("kernel.enable-serial-syscalls", false, &file));
    ASSERT_TRUE(file.ContentsMatchExactly(kExpected));
  }

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(boot_option_tests)
UNITTEST("bool parsing", ParseBool)
UNITTEST("bool unparsing", UnparseBool)
UNITTEST("uint32 parsing", ParseUint32)
UNITTEST("uint32 unparsing", UnparseUint32)
UNITTEST("uint64 parsing", ParseUint64)
UNITTEST("uint64 unparsing", UnparseUint64)
UNITTEST("smallstring parsing", ParseSmallString)
UNITTEST("smallstring unparsing", UnparseSmallString)
UNITTEST("enum parsing", ParseEnum)
UNITTEST("enum unparsing", UnparseEnum)
UNITTEST_END_TESTCASE(boot_option_tests, "boot-options", "Tests of boot options library")
