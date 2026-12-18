# The Zither zxgen_curry Backend

The Zither zxgen_curry backend is responsible for generating `#![no_std]` Rust
bindings for invoking Zircon syscalls directly through the vDSO and a
definitions-only Lean 4 ABI summary (`zx.lean`), derived from the FIDL
specifications of library `zx`. These outputs are consumed by the verified
components of [//sdk/vx](/sdk/vx/README.md), whose proofs are checked against
the same ABI summary.

## Output layout

The following files are generated directly within the output directory:

* `vx_types_gen.rs`: type and constant declarations, intended to be included
  in the `vx_types` crate;
* `vx_sys_gen.rs`: raw `unsafe extern "C"` syscall declarations, written
  against and re-exporting `vx_types::*`;
* `vx_vdso_gen.rs`: a direct-vDSO dispatch table, its initialization from the
  vDSO image, and naked AArch64 trampolines for each syscall, written against
  the `vx_types` and `vx_vdso` crates;
* `zx.lean`: a definitions-only Lean 4 `module` (zero theorems, zero tactics,
  zero imports outside Lean `Init`) declaring the lowered constants, bits,
  enums, struct layouts, and selected syscall ABI descriptors in namespace
  `Sdk.Vx.Tcb.Zircon.Types` by default (overridable via `-lean-namespace`;
  checked in at `//sdk/vx/tcb/zircon/types/Zx.lean` and verified by
  `:zx_golden_test`);
* `zx_syscalls.lean`: a definitions-only Lean 4 `module` declaring kernel trap
  syscall numbers (`ZX_SYS_<name>`), `ZX_SYS_COUNT`, and `syscallNumbers` in
  `zx-syscall-numbers.h` order (namespace `Sdk.Vx.Tcb.Zircon.SyscallNumbers` by
  default, overridable via `-lean-syscalls-namespace`).

## Syscall selection

By default, bindings are generated for all syscalls not annotated with
`@internal`, in lexicographic order of their C names. The `-syscalls` flag
instead takes a comma-separated list of C syscall names (e.g.,
`-syscalls=zx_handle_close,zx_channel_read`), giving the exact syscalls for
which bindings are generated and their order within the dispatch table.
Unknown, duplicate, or `@internal` syscalls are rejected unless
`-allow-internal-syscalls` is passed (intended for generating Lean TCB ABI
descriptors of `@internal` kernel-trap entry points, not runtime vDSO
dispatch tables).

## GN integration

`${fidl_target}_zither.zxgen_curry` generates the files, which are intended to
be accessed via `zither_golden_files()` in order to be checked in as source.

## Bazel integration

`${fidl_target}_zither.zxgen_curry` is a `filegroup()` of the generated files.

## Bindings

Any declaration type not mentioned below is ignored. Names are prefixed
according to the library name (i.e., `Zx`, `zx_`, and `ZX_` for library `zx`).

### Constants

Each constant yields a `pub const` of the same name (e.g., `ZX_OK`), typed by
the corresponding Rust primitive or by the type of its bits or enum.

### Bits and enums

Each bits or enum declaration yields a CamelCase type alias of its underlying
primitive type (e.g., `ZxObjType`), a C-style alias thereof (e.g.,
`zx_obj_type_t`), and one `pub const` per member (e.g., `ZX_OBJ_TYPE_PROCESS`;
members of `zx/Rights` use the singular `ZX_RIGHT_` prefix, e.g.,
`ZX_RIGHT_DUPLICATE`, matching `<zircon/rights.h>` and `zx-types`).

### Aliases and handles

Each type alias yields a CamelCase type alias (e.g., `ZxStatus`) and a C-style
alias thereof (e.g., `zx_status_t`). The `Handle` resource similarly yields
`ZxHandle` and `zx_handle_t`, aliasing `u32`.

### Structs

Each struct yields a `#[curry::stable] #[repr(C)]` struct (e.g.,
`ZxHandleInfo`), a C-style alias thereof (e.g., `zx_handle_info_t`), and
compile-time assertions of its size, alignment, and field offsets. Field names
that are Rust keywords are suffixed with `_`.

Structs that library `zx` does not yet fully model are omitted, so that they
may be defined by hand alongside the generated bindings: namely, empty structs
and those whose summarized layout differs from the equivalent C layout (e.g.,
on account of a member of an unsupported type, like a union).

### Syscalls

Each selected syscall yields

* an `unsafe extern "C"` declaration in `vx_sys_gen.rs`; and
* a dispatch table slot, a `call_*` helper invoking the resolved address, and
  a naked trampoline of the same name as the syscall in `vx_vdso_gen.rs`.

Parameters are lowered as in the C ABI: non-inputs and structs are passed by
pointer, and vectors are decayed into pointer and length parameters.
`@noreturn` syscalls return `!`.

### zx.lean

The Lean 4 ABI summary module (emitted in namespace `Sdk.Vx.Tcb.Zircon.Types`)
defines:

* `libraryName`, `RegWidth`, `ParamLoc`, `ParamAbi`, `StructFieldAbi`,
  `StructAbi`, `SyscallCategory`, `SyscallAbi`, and `zxErrOfInt`;
* `abbrev Zx<Name> := BitVec <width>` for each scalar alias, handle, `bits`,
  and `enum` (or `Bool` for `bool` aliases);
* each constant (`bits`-, `enum`-, and scalar-`alias`-typed constants with their
  `Zx<Name>` `BitVec <width>` or `Bool` alias, unaliased 8/16/32-bit unsigned
  integer constants with their exact `BitVec <width>` type, unaliased 64-bit
  unsigned and `usize` capacity constants as `Nat`, unaliased signed integer
  constants as `Int`, booleans as `Bool`, and strings as `String`);
* each `bits` and `enum` member as `Zx<Name>` (`BitVec <width>`, prepending
  `ZX_RIGHT_NONE : ZxRights := BitVec.ofNat 32 0` and `hasRights` to
  `zx/Rights`);
* `ZX_<STRUCT>_SIZE`, `ZX_<STRUCT>_ALIGN`,
  `ZX_<STRUCT>_<FIELD>_OFFSET : Nat`, and `ZX_<STRUCT>_<FIELD>_SIZE : Nat` for
  each representable struct, together with `structAbis : List StructAbi`
  recording each struct's IR/Rust/C names, size, alignment, and field
  offsets/sizes/types; and
* `abi_<syscall> : SyscallAbi` for each selected syscall in dispatch table
  order (including C/short/upper names, dispatch slot, parameter names, Rust
  types, AAPCS64 register widths and locations, return type, category, and
  attributes), together with `syscallCount`, `syscallAbis`, and `syscallNames`.

