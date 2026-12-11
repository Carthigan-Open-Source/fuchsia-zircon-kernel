/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

-- DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
-- platform tool.
-- Definitions only (zero theorems, zero tactics) -- safe for `role = "trusted"`.

namespace Sdk.Vx.Tcb.Zircon.Types

def libraryName : String := "zx"

/-- AAPCS64 parameter register width (`w0..w7` vs `x0..x7`). -/
inductive RegWidth where
  | w32
  | x64
  deriving DecidableEq, Repr, BEq

/-- AAPCS64 argument passing location (`x0..x7` for `0..7`, caller stack `[sp + off]` for `>= 8`). -/
inductive ParamLoc where
  | reg (index : Nat)
  | stack (byteOffset : Nat)
  deriving DecidableEq, Repr, BEq

/-- Declarative C-ABI parameter descriptor for one Zircon syscall argument. -/
structure ParamAbi where
  name : String
  rustType : String
  width : RegWidth
  loc : ParamLoc
  deriving DecidableEq, Repr, BEq

/-- Declarative C-ABI field descriptor for a representable Zircon struct. -/
structure StructFieldAbi where
  rustName : String
  rustType : String
  offset : Nat
  size : Nat
  deriving DecidableEq, Repr, BEq

/-- Declarative C-ABI layout descriptor for a representable Zircon struct. -/
structure StructAbi where
  irName : String
  rustName : String
  aliasName : String
  size : Nat
  alignment : Nat
  fields : List StructFieldAbi
  deriving DecidableEq, Repr, BEq

/-- Syscall ABI category matching `zither`'s `SyscallCategory`. -/
inductive SyscallCategory where
  | basic
  | internal
  | next
  | testCategory1
  | testCategory2
  deriving DecidableEq, Repr, BEq

/-- Declarative Zircon vDSO syscall ABI descriptor generated from `zx.fidl.json`. -/
structure SyscallAbi where
  cName : String
  shortSuffix : String
  upperName : String
  slot : Nat
  params : List ParamAbi
  rustRet : String
  category : SyscallCategory
  isVdsocall : Bool
  isConst : Bool
  isTestonly : Bool
  noreturn : Bool
  blocking : Bool
  deriving DecidableEq, Repr, BEq

/-- Convert a signed Zircon status integer to two's-complement `BitVec 32`. -/
def zxErrOfInt (n : Int) : BitVec 32 :=
  BitVec.ofInt 32 n

/-! ## Scalar, Bits, and Enum Type Aliases -/

abbrev ZxTime := BitVec 64
abbrev ZxHandle := BitVec 32
abbrev ZxRights := BitVec 32
abbrev ZxStatus := BitVec 32
abbrev ZxSubtype := BitVec 32

/-! ## Constants (`const_declarations`) -/

def ZX_CHANNEL_MAX_MSG_BYTES : BitVec 32 := BitVec.ofNat 32 65536
def ZX_RIGHTS_BASIC : ZxRights := BitVec.ofNat 32 3

/-! ## Bits (`zx/Rights`) -/

def ZX_RIGHT_NONE : ZxRights := BitVec.ofNat 32 0
def ZX_RIGHT_DUPLICATE : ZxRights := BitVec.ofNat 32 1
def ZX_RIGHT_TRANSFER : ZxRights := BitVec.ofNat 32 2

/-- Returns `true` iff `rights` contains all bits in `required`. -/
def hasRights (rights required : ZxRights) : Bool :=
  (rights &&& required) == required

/-! ## Enum (`zx/Status`) -/

def ZX_STATUS_OK : ZxStatus := BitVec.ofNat 32 0
def ZX_STATUS_BAD : ZxStatus := BitVec.ofNat 32 1

/-! ## Enum (`zx/Subtype`) -/

def ZX_SUBTYPE_CHANNEL : ZxSubtype := BitVec.ofNat 32 1
def ZX_SUBTYPE_RESOURCE : ZxSubtype := BitVec.ofNat 32 2

/-! ## ABI Struct Layouts (Sizes, Alignments, and Field Offsets/Sizes) -/

def ZX_HANDLE_INFO_SIZE : Nat := 16
def ZX_HANDLE_INFO_ALIGN : Nat := 4
def ZX_HANDLE_INFO_HANDLE_OFFSET : Nat := 0
def ZX_HANDLE_INFO_HANDLE_SIZE : Nat := 4
def ZX_HANDLE_INFO_TY_OFFSET : Nat := 4
def ZX_HANDLE_INFO_TY_SIZE : Nat := 4
def ZX_HANDLE_INFO_RIGHTS_OFFSET : Nat := 8
def ZX_HANDLE_INFO_RIGHTS_SIZE : Nat := 4
def ZX_HANDLE_INFO_UNUSED_OFFSET : Nat := 12
def ZX_HANDLE_INFO_UNUSED_SIZE : Nat := 4
def ZX_IOVEC_SIZE : Nat := 16
def ZX_IOVEC_ALIGN : Nat := 8
def ZX_IOVEC_BUFFER_OFFSET : Nat := 0
def ZX_IOVEC_BUFFER_SIZE : Nat := 8
def ZX_IOVEC_CAPACITY_OFFSET : Nat := 8
def ZX_IOVEC_CAPACITY_SIZE : Nat := 8

def structAbis : List StructAbi := [
  { irName := "zx/HandleInfo", rustName := "ZxHandleInfo", aliasName := "zx_handle_info_t", size := 16, alignment := 4, fields := [{ rustName := "handle", rustType := "ZxHandle", offset := 0, size := 4 }, { rustName := "ty", rustType := "ZxSubtype", offset := 4, size := 4 }, { rustName := "rights", rustType := "ZxRights", offset := 8, size := 4 }, { rustName := "unused", rustType := "u32", offset := 12, size := 4 }] },
  { irName := "zx/Iovec", rustName := "ZxIovec", aliasName := "zx_iovec_t", size := 16, alignment := 8, fields := [{ rustName := "buffer", rustType := "*const u8", offset := 0, size := 8 }, { rustName := "capacity", rustType := "usize", offset := 8, size := 8 }] }
]

/-! ## Allowlisted Syscall ABI Descriptors (in dispatch-slot order) -/

def abi_zx_channel_create : SyscallAbi :=
  { cName := "zx_channel_create", shortSuffix := "channel_create", upperName := "ZX_CHANNEL_CREATE", slot := 0, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out0", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }, { name := "out1", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_read : SyscallAbi :=
  { cName := "zx_channel_read", shortSuffix := "channel_read", upperName := "ZX_CHANNEL_READ", slot := 1, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "handles", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 6 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 7 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_write : SyscallAbi :=
  { cName := "zx_channel_write", shortSuffix := "channel_write", upperName := "ZX_CHANNEL_WRITE", slot := 2, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "handles", rustType := "*const ZxHandle", width := .x64, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_get_monotonic : SyscallAbi :=
  { cName := "zx_clock_get_monotonic", shortSuffix := "clock_get_monotonic", upperName := "ZX_CLOCK_GET_MONOTONIC", slot := 3, params := [], rustRet := "ZxTime", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_handle_close_many : SyscallAbi :=
  { cName := "zx_handle_close_many", shortSuffix := "handle_close_many", upperName := "ZX_HANDLE_CLOSE_MANY", slot := 4, params := [{ name := "handles", rustType := "*const ZxHandle", width := .x64, loc := .reg 0 }, { name := "num_handles", rustType := "usize", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_ktrace_control : SyscallAbi :=
  { cName := "zx_ktrace_control", shortSuffix := "ktrace_control", upperName := "ZX_KTRACE_CONTROL", slot := 5, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "action", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "ptr", rustType := "*mut u8", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_nanosleep : SyscallAbi :=
  { cName := "zx_nanosleep", shortSuffix := "nanosleep", upperName := "ZX_NANOSLEEP", slot := 6, params := [{ name := "deadline", rustType := "ZxTime", width := .x64, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_process_exit : SyscallAbi :=
  { cName := "zx_process_exit", shortSuffix := "process_exit", upperName := "ZX_PROCESS_EXIT", slot := 7, params := [{ name := "retcode", rustType := "i64", width := .x64, loc := .reg 0 }], rustRet := "!", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := true, blocking := false }
def abi_zx_syscall_next : SyscallAbi :=
  { cName := "zx_syscall_next", shortSuffix := "syscall_next", upperName := "ZX_SYSCALL_NEXT", slot := 8, params := [], rustRet := "()", category := .next, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_syscall_test0 : SyscallAbi :=
  { cName := "zx_syscall_test0", shortSuffix := "syscall_test0", upperName := "ZX_SYSCALL_TEST0", slot := 9, params := [], rustRet := "()", category := .basic, isVdsocall := false, isConst := false, isTestonly := true, noreturn := false, blocking := false }
def abi_zx_syscall_test1 : SyscallAbi :=
  { cName := "zx_syscall_test1", shortSuffix := "syscall_test1", upperName := "ZX_SYSCALL_TEST1", slot := 10, params := [], rustRet := "()", category := .testCategory1, isVdsocall := false, isConst := false, isTestonly := true, noreturn := false, blocking := false }
def abi_zx_syscall_test2 : SyscallAbi :=
  { cName := "zx_syscall_test2", shortSuffix := "syscall_test2", upperName := "ZX_SYSCALL_TEST2", slot := 11, params := [], rustRet := "()", category := .testCategory2, isVdsocall := false, isConst := false, isTestonly := true, noreturn := false, blocking := false }
def abi_zx_system_get_page_size : SyscallAbi :=
  { cName := "zx_system_get_page_size", shortSuffix := "system_get_page_size", upperName := "ZX_SYSTEM_GET_PAGE_SIZE", slot := 12, params := [], rustRet := "u32", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }

def syscallCount : Nat := 13

def syscallAbis : List SyscallAbi := [
  abi_zx_channel_create,
  abi_zx_channel_read,
  abi_zx_channel_write,
  abi_zx_clock_get_monotonic,
  abi_zx_handle_close_many,
  abi_zx_ktrace_control,
  abi_zx_nanosleep,
  abi_zx_process_exit,
  abi_zx_syscall_next,
  abi_zx_syscall_test0,
  abi_zx_syscall_test1,
  abi_zx_syscall_test2,
  abi_zx_system_get_page_size
]

def syscallNames : List String := [
  "zx_channel_create",
  "zx_channel_read",
  "zx_channel_write",
  "zx_clock_get_monotonic",
  "zx_handle_close_many",
  "zx_ktrace_control",
  "zx_nanosleep",
  "zx_process_exit",
  "zx_syscall_next",
  "zx_syscall_test0",
  "zx_syscall_test1",
  "zx_syscall_test2",
  "zx_system_get_page_size"
]

end Sdk.Vx.Tcb.Zircon.Types
