// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/asm.h>

.function TestCallUsed, global
  .cfi.all_call_used .cfi_undefined
  ret
.end_function

.function TestShadowCallSp, global
  .prologue.shadow_call_sp
  .epilogue.shadow_call_sp
  ret
.end_function
