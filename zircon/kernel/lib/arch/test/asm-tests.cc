// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/asm.h>

#include <cstdint>
#include <span>

#include <gtest/gtest.h>

namespace {

constexpr int32_t DecodeSleb128(std::span<const uint8_t> bytes) {
  uint32_t result = 0;
  unsigned int shift = 0;
  uint32_t byte = 0;
  for (uint8_t b : bytes) {
    byte = b;
    result |= (byte & 0x7fu) << shift;
    shift += 7;
    if ((byte & 0x80u) == 0) {
      break;
    }
  }
  if (shift < 32 && (byte & 0x40u) != 0) {
    result |= (~0u << shift);
  }
  return static_cast<int32_t>(result);
}

TEST(ArchAsmTests, Sleb128OneByteBounds) {
  EXPECT_FALSE(SLEB128_IS_1BYTE(-0x41));
  EXPECT_TRUE(SLEB128_IS_1BYTE(-0x40));
  EXPECT_TRUE(SLEB128_IS_1BYTE(-1));
  EXPECT_TRUE(SLEB128_IS_1BYTE(0));
  EXPECT_TRUE(SLEB128_IS_1BYTE(1));
  EXPECT_TRUE(SLEB128_IS_1BYTE(0x3f));
  EXPECT_FALSE(SLEB128_IS_1BYTE(0x40));

  for (int32_t value : {-0x40, -1, 0, 1, 0x3f}) {
    const uint8_t encoded[] = {
        static_cast<uint8_t>(SLEB128_1BYTE(value)),  // NOLINT(bugprone-signed-bitwise)
    };
    EXPECT_EQ(static_cast<unsigned int>(encoded[0]) & 0x80u, 0u);
    EXPECT_EQ(DecodeSleb128(encoded), value);
  }
}

TEST(ArchAsmTests, Sleb128TwoByteBounds) {
  EXPECT_FALSE(SLEB128_IS_2BYTE(-0x2001));
  EXPECT_TRUE(SLEB128_IS_2BYTE(-0x2000));
  EXPECT_TRUE(SLEB128_IS_2BYTE(-0x41));
  EXPECT_FALSE(SLEB128_IS_2BYTE(-0x40));
  EXPECT_FALSE(SLEB128_IS_2BYTE(0));
  EXPECT_FALSE(SLEB128_IS_2BYTE(0x3f));
  EXPECT_TRUE(SLEB128_IS_2BYTE(0x40));
  EXPECT_TRUE(SLEB128_IS_2BYTE(0x1fff));
  EXPECT_FALSE(SLEB128_IS_2BYTE(0x2000));

  for (int32_t value : {-0x2000, -0x41, 0x40, 0x1fff}) {
    const int encoded_ints[] = {SLEB128_2BYTE(value)};  // NOLINT(bugprone-signed-bitwise)
    const uint8_t encoded[] = {
        static_cast<uint8_t>(encoded_ints[0]),
        static_cast<uint8_t>(encoded_ints[1]),
    };
    EXPECT_NE(static_cast<unsigned int>(encoded[0]) & 0x80u, 0u);
    EXPECT_EQ(static_cast<unsigned int>(encoded[1]) & 0x80u, 0u);
    EXPECT_EQ(DecodeSleb128(encoded), value);
  }
}

}  // namespace
