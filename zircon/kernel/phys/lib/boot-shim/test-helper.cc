// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-shim/testing/test-helper.h>
#include <lib/zbitl/image.h>
#include <stdio.h>
#include <stdlib.h>

#include <algorithm>

#include <zxtest/zxtest.h>

namespace boot_shim::testing {

BufferOwner BufferOwner::New(size_t size) {
  BufferOwner result;
  result.owner.reset(new std::byte[size]);
  result.buffer = {result.owner.get(), size};
  return result;
}

TestHelper::TestHelper()
    :
#if defined(__Fuchsia__) || defined(__GLIBC__)
      log_(open_memstream(&log_buffer_, &log_buffer_size_))
#else
      log_(tmpfile())
#endif
{
}

TestHelper::~TestHelper() {
  if (log_) {
    fclose(log_);
  }
  free(log_buffer_);
}

BufferOwner TestHelper::GetZbiBuffer(size_t size) {
  BufferOwner result = BufferOwner::New(size);
  zbitl::Image zbi(result.buffer);
  EXPECT_TRUE(zbi.clear().is_ok());
  return result;
}

std::vector<std::string> TestHelper::LogLines() {
  std::vector<std::string> lines;
#if defined(__Fuchsia__) || defined(__GLIBC__)
  // open_memstream() produces a write-only stream per POSIX (musl sets F_NORD),
  // so flush into the backing buffer and split lines directly rather than
  // reading back through the FILE*.
  fflush(log_);
  std::string_view remaining(log_buffer_, log_buffer_size_);
  while (!remaining.empty()) {
    size_t nl = remaining.find('\n');
    if (nl == std::string_view::npos) {
      lines.emplace_back(remaining);
      break;
    }
    lines.emplace_back(remaining.substr(0, nl));
    remaining.remove_prefix(nl + 1);
  }
#else
  rewind(log_);
  char* buffer = nullptr;
  size_t buffer_size = 0;
  while (!feof(log_) && !ferror(log_)) {
    ssize_t n = getline(&buffer, &buffer_size, log_);
    if (n < 0) {
      break;
    }
    size_t len = static_cast<size_t>(n);
    if (len > 0 && buffer[len - 1] == '\n') {
      --len;
    }
    lines.emplace_back(buffer, len);
  }
  free(buffer);
#endif
  return lines;
}

void TestHelper::ExpectLogLines(std::initializer_list<std::string_view> expected) {
  auto log = LogLines();
  EXPECT_EQ(log.size(), expected.size());
  for (size_t i = 0; i < std::min(log.size(), expected.size()); ++i) {
    std::string_view line = log[i];
    std::string_view expected_line = std::data(expected)[i];
    if (expected_line.front() == ':') {
      line = line.substr(line.find_last_of(':'));
    }
    EXPECT_STREQ(expected_line, line, "\nGot: \"%.*s\" != \"%.*s\"", static_cast<int>(line.size()),
                 line.data(), static_cast<int>(expected_line.size()), expected_line.data());
  }
}

}  // namespace boot_shim::testing
