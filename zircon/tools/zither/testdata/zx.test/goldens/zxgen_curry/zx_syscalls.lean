/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

-- DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
-- platform tool.
-- Definitions only (zero theorems, zero tactics) -- safe for `role = "trusted"`.

module

namespace Sdk.Vx.Tcb.Zircon.SyscallNumbers

@[expose] public section

/-! ## Kernel Syscall Trap Numbers (`zx-syscall-numbers.h`) -/

def ZX_SYS_channel_create : Nat := 0
def ZX_SYS_channel_read : Nat := 1
def ZX_SYS_channel_write : Nat := 2
def ZX_SYS_clock_get_monotonic_via_kernel : Nat := 3
def ZX_SYS_handle_close_many : Nat := 4
def ZX_SYS_ktrace_control : Nat := 5
def ZX_SYS_nanosleep : Nat := 6
def ZX_SYS_process_exit : Nat := 7
def ZX_SYS_syscall_next : Nat := 8
def ZX_SYS_syscall_test0 : Nat := 9
def ZX_SYS_syscall_test1 : Nat := 10
def ZX_SYS_syscall_test2 : Nat := 11

/-- Total number of kernel syscall trap numbers (`0..ZX_SYS_COUNT - 1`). -/
def ZX_SYS_COUNT : Nat := 12

/-- Ordered `(name, number)` table matching `zx-syscall-numbers.h`. -/
def syscallNumbers : List (String × Nat) := [
  ("channel_create", ZX_SYS_channel_create),
  ("channel_read", ZX_SYS_channel_read),
  ("channel_write", ZX_SYS_channel_write),
  ("clock_get_monotonic_via_kernel", ZX_SYS_clock_get_monotonic_via_kernel),
  ("handle_close_many", ZX_SYS_handle_close_many),
  ("ktrace_control", ZX_SYS_ktrace_control),
  ("nanosleep", ZX_SYS_nanosleep),
  ("process_exit", ZX_SYS_process_exit),
  ("syscall_next", ZX_SYS_syscall_next),
  ("syscall_test0", ZX_SYS_syscall_test0),
  ("syscall_test1", ZX_SYS_syscall_test1),
  ("syscall_test2", ZX_SYS_syscall_test2)
]

end

end Sdk.Vx.Tcb.Zircon.SyscallNumbers
