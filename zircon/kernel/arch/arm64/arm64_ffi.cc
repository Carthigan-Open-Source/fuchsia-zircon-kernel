// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <arch/arm64/arm64_ffi.h>
#include <arch/ops.h>

void ArchIdlePowerThread::EnterIdleState() { arch_enter_idle_state(); }
