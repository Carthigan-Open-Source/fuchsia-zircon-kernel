// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <regex.h>
#include <stdint.h>
#include <stdlib.h>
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
// Prevent LLVM's LibCallSimplifier from folding overflowing fwrite() calls
// whose wrapped size * nmemb equals 0 (e.g., ((SIZE_MAX / 2) + 1) * 2).
__attribute__((no_builtin("fread", "fwrite")))
#endif
static bool fread_fwrite_overflow(void) {
  BEGIN_TEST;

  const struct {
    size_t size;
    size_t nmemb;
    bool overflow;
  } cases[] = {
      {(SIZE_MAX / 2) + 1, 2, true}, {(SIZE_MAX / 2) + 2, 2, true}, {2, (SIZE_MAX / 2) + 2, true},
      {0, SIZE_MAX, false},          {SIZE_MAX, 0, false},
  };

  char src[] = "abcdefgh";
  unsigned char dst[8];
  memset(dst, 0xaa, sizeof(dst));
  FILE* rf = fmemopen(src, sizeof(src) - 1, "r");
  ASSERT_NE(rf, NULL, "fmemopen for read failed");

  unsigned char out[8];
  memset(out, 0xbb, sizeof(out));
  FILE* wf = fmemopen(out, sizeof(out), "w");
  ASSERT_NE(wf, NULL, "fmemopen for write failed");
  const unsigned char payload[] = "XYZ";

  for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
    int want_err = cases[i].overflow ? EOVERFLOW : 0;

    clearerr(rf);
    errno = 0;
    ASSERT_EQ(fread(dst, cases[i].size, cases[i].nmemb, rf), 0u, "fread must return 0");
    ASSERT_EQ(errno, want_err, "fread unexpected errno");
    ASSERT_EQ(ferror(rf) != 0, cases[i].overflow, "fread unexpected ferror");
    ASSERT_EQ(ftell(rf), 0, "fread must not advance stream");
    ASSERT_EQ(dst[0], 0xaa, "fread must not modify dest");

    clearerr(wf);
    errno = 0;
    ASSERT_EQ(fwrite(payload, cases[i].size, cases[i].nmemb, wf), 0u, "fwrite must return 0");
    ASSERT_EQ(errno, want_err, "fwrite unexpected errno");
    ASSERT_EQ(ferror(wf) != 0, cases[i].overflow, "fwrite unexpected ferror");
    ASSERT_EQ(ftell(wf), 0, "fwrite must not advance stream");
    ASSERT_EQ(out[0], 0xbb, "fwrite must not modify buffer");
  }

  // Normal I/O still works after clearing error.
  clearerr(rf);
  ASSERT_EQ(fread(dst, 1, 3, rf), 3u, "normal fread failed");
  ASSERT_EQ(memcmp(dst, "abc", 3), 0, "normal fread data mismatch");
  ASSERT_EQ(fclose(rf), 0, "fclose read stream failed");

  clearerr(wf);
  ASSERT_EQ(fwrite(payload, 1, 3, wf), 3u, "normal fwrite failed");
  ASSERT_EQ(fflush(wf), 0, "fflush write stream failed");
  ASSERT_EQ(memcmp(out, "XYZ", 3), 0, "normal fwrite data mismatch");
  ASSERT_EQ(fclose(wf), 0, "fclose write stream failed");

  END_TEST;
}

static bool regcomp_overflow_checks(void) {
  BEGIN_TEST;

  regex_t re;
  const size_t huge_len = 1024000;
  char* huge_pattern = malloc(huge_len + 1);
  ASSERT_NE(huge_pattern, NULL, "malloc failed");
  memset(huge_pattern, 'a', huge_len);
  huge_pattern[huge_len] = '\0';
  int rc = regcomp(&re, huge_pattern, REG_EXTENDED);
  free(huge_pattern);
  ASSERT_EQ(rc, REG_ESPACE, "oversized pattern should return REG_ESPACE");

  ASSERT_EQ(regcomp(&re, "^a(b+)c$", REG_EXTENDED), 0, "valid regcomp failed");
  ASSERT_EQ(regexec(&re, "abbbc", 0, NULL, 0), 0, "valid regexec failed");
  regfree(&re);

  END_TEST;
}

BEGIN_TEST_CASE(musl_tests)
RUN_TEST(stdio_handle_to_tid_mapping);
RUN_TEST(strptime_parse_percent_p);
RUN_TEST(fread_fwrite_overflow);
RUN_TEST(regcomp_overflow_checks);
END_TEST_CASE(musl_tests)
