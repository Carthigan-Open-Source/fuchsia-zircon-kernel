// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <zircon/types.h>

#include "threads_impl.h"

#define BEGIN_TEST

#define END_TEST return true

#define ASSERT_EQ(lhs, rhs, msg)          \
  if ((lhs) != (rhs)) {                   \
    fprintf(stderr, "failed: %s\n", msg); \
    return false;                         \
  }

#define ASSERT_NE(lhs, rhs, msg)          \
  if ((lhs) == (rhs)) {                   \
    fprintf(stderr, "failed: %s\n", msg); \
    return false;                         \
  }

#define ASSERT_GE(lhs, rhs, msg)          \
  if ((lhs) < (rhs)) {                    \
    fprintf(stderr, "failed: %s\n", msg); \
    return false;                         \
  }

#define BEGIN_TEST_CASE(name) int main(int argc, char** argv) {
#define END_TEST_CASE(name) \
  return 0;                 \
  }

#define RUN_TEST(function_name)            \
  fprintf(stderr, "%s\n", #function_name); \
  if (!function_name()) {                  \
    return 1;                              \
  }

static bool stdio_handle_to_tid_mapping(void) {
  BEGIN_TEST;

  // Basic expectations.
  ASSERT_EQ(__thread_handle_to_filelock_tid(0b0011), 0, "");
  ASSERT_EQ(__thread_handle_to_filelock_tid(0b0111), 1, "");
  ASSERT_EQ(__thread_handle_to_filelock_tid(0x123f), 0x48f, "");
  ASSERT_EQ(__thread_handle_to_filelock_tid(0x80000000), 0x20000000, "");
  ASSERT_EQ(__thread_handle_to_filelock_tid(0xffffffff), 0x3fffffff, "");
  ASSERT_EQ(__thread_handle_to_filelock_tid(0xffffffff), 0x3fffffff, "");

  zx_handle_t last_h0 = 0;
  for (zx_handle_t h0 = ZX_HANDLE_FIXED_BITS_MASK; h0 > last_h0;
       last_h0 = h0, h0 += ZX_HANDLE_FIXED_BITS_MASK + 1) {
    // Ensure no handles are ever mapped to negative.
    ASSERT_GE(__thread_handle_to_filelock_tid(h0), 0, "pid_t must be >= 0");
  }

  END_TEST;
}

static bool strptime_parse_percent_p(void) {
  BEGIN_TEST;

  struct tm tm = {0};
  const char* input = "AM";
  // Regression test for https://fxrev.dev/539032; parse pointer wasn't advanced
  // past the parse of %p, so the return value was incorrect.
  const char* result = strptime(input, "%p", &tm);
  ASSERT_NE(result, input, "didn't advance");
  ASSERT_NE(result, NULL, "null");

  END_TEST;
}

#ifdef __clang__
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wfortify-source"
// Prevent LLVM's LibCallSimplifier from folding overflowing fwrite() calls
// whose wrapped size * nmemb equals 0 (e.g., ((SIZE_MAX / 2) + 1) * 2).
__attribute__((no_builtin("fread", "fwrite")))
#endif
static bool fread_fwrite_overflow(void) {
  BEGIN_TEST;

  const size_t wrap_zero_size = (SIZE_MAX / 2) + 1;
  const size_t wrap_two_size = (SIZE_MAX / 2) + 2;
  const size_t count_two = 2;

  // Test fread with overflowing size * nmemb (both wrapping to 0 and wrapping to 2).
  char src_data[] = "abcdefgh";
  FILE* rf = fmemopen(src_data, sizeof(src_data) - 1, "r");
  ASSERT_NE(rf, NULL, "fmemopen for read failed");

  unsigned char dest[8];
  memset(dest, 0xaa, sizeof(dest));

  errno = 0;
  ASSERT_EQ(fread(dest, wrap_zero_size, count_two, rf), 0u, "fread wrap-to-zero must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fread wrap-to-zero must set EOVERFLOW");
  ASSERT_NE(ferror(rf), 0, "fread wrap-to-zero must set stream error");
  ASSERT_EQ(ftell(rf), 0, "fread wrap-to-zero must not advance stream");
  ASSERT_EQ(dest[0], 0xaa, "fread wrap-to-zero must not modify dest");

  clearerr(rf);
  errno = 0;
  ASSERT_EQ(fread(dest, wrap_two_size, count_two, rf), 0u, "fread wrap-to-two must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fread wrap-to-two must set EOVERFLOW");
  ASSERT_NE(ferror(rf), 0, "fread wrap-to-two must set stream error");
  ASSERT_EQ(ftell(rf), 0, "fread wrap-to-two must not advance stream");
  ASSERT_EQ(dest[0], 0xaa, "fread wrap-to-two must not modify dest");

  clearerr(rf);
  errno = 0;
  ASSERT_EQ(fread(dest, count_two, wrap_two_size, rf), 0u, "fread swapped overflow must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fread swapped overflow must set EOVERFLOW");
  ASSERT_NE(ferror(rf), 0, "fread swapped overflow must set stream error");

  // Non-overflowing zero-element / zero-size reads must not fail.
  clearerr(rf);
  errno = 0;
  ASSERT_EQ(fread(dest, 0, SIZE_MAX, rf), 0u, "fread size=0 must return 0");
  ASSERT_EQ(ferror(rf), 0, "fread size=0 must not set stream error");
  ASSERT_EQ(errno, 0, "fread size=0 must not set errno");
  ASSERT_EQ(fread(dest, SIZE_MAX, 0, rf), 0u, "fread nmemb=0 must return 0");
  ASSERT_EQ(ferror(rf), 0, "fread nmemb=0 must not set stream error");
  ASSERT_EQ(errno, 0, "fread nmemb=0 must not set errno");

  // Populate stream buffer via fgetc, then verify overflowing fread leaves buffered data intact.
  ASSERT_EQ(fgetc(rf), 'a', "fgetc before buffered overflow failed");
  errno = 0;
  ASSERT_EQ(fread(dest, wrap_two_size, count_two, rf), 0u, "buffered fread overflow must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "buffered fread overflow must set EOVERFLOW");
  ASSERT_NE(ferror(rf), 0, "buffered fread overflow must set stream error");
  ASSERT_EQ(ftell(rf), 1, "buffered fread overflow must not advance stream");
  ASSERT_EQ(dest[0], 0xaa, "buffered fread overflow must not modify dest");

  // Normal fread still works after clearing error.
  clearerr(rf);
  ASSERT_EQ(fread(dest, 1, 3, rf), 3u, "normal fread after clearerr failed");
  ASSERT_EQ(memcmp(dest, "bcd", 3), 0, "normal fread data mismatch");
  ASSERT_EQ(fclose(rf), 0, "fclose read stream failed");

  // Test fwrite with overflowing size * nmemb (both wrapping to 0 and wrapping to 2).
  unsigned char dst_buf[8];
  memset(dst_buf, 0xbb, sizeof(dst_buf));
  FILE* wf = fmemopen(dst_buf, sizeof(dst_buf), "w");
  ASSERT_NE(wf, NULL, "fmemopen for write failed");

  const unsigned char payload[] = "XYZ";
  errno = 0;
  ASSERT_EQ(fwrite(payload, wrap_zero_size, count_two, wf), 0u,
            "fwrite wrap-to-zero must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fwrite wrap-to-zero must set EOVERFLOW");
  ASSERT_NE(ferror(wf), 0, "fwrite wrap-to-zero must set stream error");
  ASSERT_EQ(ftell(wf), 0, "fwrite wrap-to-zero must not advance stream");
  ASSERT_EQ(dst_buf[0], 0xbb, "fwrite wrap-to-zero must not modify buffer");

  clearerr(wf);
  errno = 0;
  ASSERT_EQ(fwrite(payload, wrap_two_size, count_two, wf), 0u, "fwrite wrap-to-two must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fwrite wrap-to-two must set EOVERFLOW");
  ASSERT_NE(ferror(wf), 0, "fwrite wrap-to-two must set stream error");
  ASSERT_EQ(ftell(wf), 0, "fwrite wrap-to-two must not advance stream");
  ASSERT_EQ(dst_buf[0], 0xbb, "fwrite wrap-to-two must not modify buffer");

  clearerr(wf);
  errno = 0;
  ASSERT_EQ(fwrite(payload, count_two, wrap_two_size, wf), 0u,
            "fwrite swapped overflow must return 0");
  ASSERT_EQ(errno, EOVERFLOW, "fwrite swapped overflow must set EOVERFLOW");
  ASSERT_NE(ferror(wf), 0, "fwrite swapped overflow must set stream error");

  // Non-overflowing zero-element / zero-size writes must not fail.
  clearerr(wf);
  errno = 0;
  ASSERT_EQ(fwrite(payload, 0, SIZE_MAX, wf), 0u, "fwrite size=0 must return 0");
  ASSERT_EQ(ferror(wf), 0, "fwrite size=0 must not set stream error");
  ASSERT_EQ(errno, 0, "fwrite size=0 must not set errno");
  ASSERT_EQ(fwrite(payload, SIZE_MAX, 0, wf), 0u, "fwrite nmemb=0 must return 0");
  ASSERT_EQ(ferror(wf), 0, "fwrite nmemb=0 must not set stream error");
  ASSERT_EQ(errno, 0, "fwrite nmemb=0 must not set errno");

  // Normal fwrite still works after clearing error.
  clearerr(wf);
  ASSERT_EQ(fwrite(payload, 1, 3, wf), 3u, "normal fwrite after clearerr failed");
  ASSERT_EQ(fflush(wf), 0, "fflush write stream failed");
  ASSERT_EQ(memcmp(dst_buf, "XYZ", 3), 0, "normal fwrite data mismatch");
  ASSERT_EQ(fclose(wf), 0, "fclose write stream failed");

  END_TEST;
}
#ifdef __clang__
#pragma clang diagnostic pop
#endif

BEGIN_TEST_CASE(musl_tests)
RUN_TEST(stdio_handle_to_tid_mapping);
RUN_TEST(strptime_parse_percent_p);
RUN_TEST(fread_fwrite_overflow);
END_TEST_CASE(musl_tests)
