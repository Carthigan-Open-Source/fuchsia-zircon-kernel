// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/576429247): Delete once there is enough testing in
// the boot-options Rust crate.

#include <lib/boot-options/boot-options.h>
#include <lib/unittest/unittest.h>

#include <fbl/alloc_checker.h>
#include <ktl/string_view.h>
#include <ktl/unique_ptr.h>

#include <ktl/enforce.h>

// We exercise basic boot option functionality here, with an aim toward
// covering the (libc/ktl) behavior that would be sufficiently different in the
// phys and kernel environments. More generic and involved tests are left to
// userland.

namespace {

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

// Copies `cmdline` into writable storage before calling `SetMany`, which may
// redact values in place.
void SetMany(BootOptions& options, ktl::string_view cmdline) {
  char buf[256];
  ZX_ASSERT(cmdline.size() <= sizeof(buf));
  memcpy(buf, cmdline.data(), cmdline.size());
  options.SetMany({buf, cmdline.size()});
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
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = false;
    SetMany(*options, "aslr.disable=true");
    EXPECT_TRUE(options->aslr_disabled);
  }

  // false.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    SetMany(*options, "aslr.disable=false");
    EXPECT_FALSE(options->aslr_disabled);
  }

  {  // "0" should be falsey.
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    SetMany(*options, "aslr.disable=0");
    EXPECT_FALSE(options->aslr_disabled);
  }

  {  // "off" should be falsey.
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->aslr_disabled = true;
    SetMany(*options, "aslr.disable=off");
    EXPECT_FALSE(options->aslr_disabled);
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
    options->ktrace_bufsize = 0u;
    SetMany(*options, "ktrace.bufsize=321");
    EXPECT_EQ(321u, options->ktrace_bufsize);
  }

  // 0x123: hex notation is kosher.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->ktrace_bufsize = 0u;
    SetMany(*options, "ktrace.bufsize=0x123");
    EXPECT_EQ(0x123u, options->ktrace_bufsize);
  };

  // Unparsable values are reset to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->ktrace_bufsize = 456;
    SetMany(*options, "ktrace.bufsize=not-a-uint32");
    EXPECT_EQ(32u, options->ktrace_bufsize);
  };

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
    options->memory_limit_mb = 0u;
    SetMany(*options, "kernel.memory-limit-mb=654");
    EXPECT_EQ(654u, options->memory_limit_mb);
  }

  // 0x456: hex notation is kosher.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->memory_limit_mb = 0u;
    SetMany(*options, "kernel.memory-limit-mb=0x456");
    EXPECT_EQ(0x456u, options->memory_limit_mb);
  };

  // Unparsable values reset value to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->memory_limit_mb = 1234;
    SetMany(*options, "kernel.memory-limit-mb=not-a-uint64");
    EXPECT_EQ(0u, options->memory_limit_mb);
  };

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
    options->select = {};
    SetMany(*options, "kernel.select=new-value");
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kNew.data(), options->select.data()));
  }

  {  // Multi-word values are not permitted.
    constexpr SmallString kFirst = {'f', 'i', 'r', 's', 't', '\0'};
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->select = {};
    SetMany(*options, "kernel.select=first second");
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kFirst.data(), options->select.data()));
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
    options->select = {};
    SetMany(*options,
            "kernel.select="  // Seven alphabets.
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz"
            "abcdefghijklmnopqrstuvwxyz");
    ASSERT_EQ(options->select.data()[options->select.size() - 1], '\0');
    EXPECT_EQ(0, strcmp(kSevenAlphabetsTruncated.data(), options->select.data()));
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
    options->enable_serial_syscalls = SerialDebugSyscalls::kDisabled;
    SetMany(*options, "kernel.enable-serial-syscalls=true");
    EXPECT_EQ(SerialDebugSyscalls::kEnabled, options->enable_serial_syscalls);
  }

  // kOutputOnly.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->enable_serial_syscalls = SerialDebugSyscalls::kDisabled;
    SetMany(*options, "kernel.enable-serial-syscalls=output-only");
    EXPECT_EQ(SerialDebugSyscalls::kOutputOnly, options->enable_serial_syscalls);
  }

  // Unparsable values reset value to default.
  {
    auto options = MakeBootOptions();
    ASSERT_TRUE(options);
    options->enable_serial_syscalls = SerialDebugSyscalls::kOutputOnly;
    SetMany(*options, "kernel.enable-serial-syscalls=unknown");
    EXPECT_EQ(SerialDebugSyscalls::kDisabled, options->enable_serial_syscalls);
  }

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(boot_option_tests)
UNITTEST("bool parsing", ParseBool)
UNITTEST("uint32 parsing", ParseUint32)
UNITTEST("uint64 parsing", ParseUint64)
UNITTEST("smallstring parsing", ParseSmallString)
UNITTEST("enum parsing", ParseEnum)
UNITTEST_END_TESTCASE(boot_option_tests, "boot-options", "Tests of boot options library")
