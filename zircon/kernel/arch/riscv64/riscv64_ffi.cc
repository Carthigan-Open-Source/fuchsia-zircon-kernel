// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <arch/mp.h>
#include <arch/riscv64/riscv64_ffi.h>

void ArchIdlePowerThread::EnterIdleState() { arch_enter_idle_state(); }
