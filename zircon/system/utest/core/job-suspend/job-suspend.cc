// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zx/job.h>
#include <lib/zx/suspend_token.h>
#include <zircon/errors.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <zxtest/zxtest.h>

#include "../needs-next.h"

NEEDS_NEXT_SYSCALL(zx_job_suspend);

namespace {

TEST(JobSuspend, StubReturnsNotSupported) {
  NEEDS_NEXT_SKIP(zx_job_suspend);

  zx::job job;
  ASSERT_OK(zx::job::create(*zx::job::default_job(), 0, &job));

  zx::suspend_token token;
  EXPECT_STATUS(job.suspend_job(&token), ZX_ERR_NOT_SUPPORTED);
  EXPECT_FALSE(token.is_valid());
}

}  // namespace
