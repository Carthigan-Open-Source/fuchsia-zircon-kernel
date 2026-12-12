# The Zither zxgen_curry Backend

The Zither zxgen_curry backend is responsible for generating `#![no_std]` Rust
bindings for invoking Zircon syscalls directly through the vDSO, along with a
JSON summary of the lowered ABI, derived from the FIDL specifications of
library `zx`. These outputs are consumed by the verified components of
[//sdk/vx](/sdk/vx/README.md), whose proofs are checked against the same ABI
summary.

## Output layout

The following files are generated directly within the output directory:

* `vx_types_gen.rs`: type and constant declarations, intended to be included
  in the `vx_types` crate;
* `vx_sys_gen.rs`: raw `unsafe extern "C"` syscall declarations, written
  against and re-exporting `vx_types::*`;
* `vx_vdso_gen.rs`: a direct-vDSO dispatch table, its initialization from the
  vDSO image, and naked AArch64 trampolines for each syscall, written against
  the `vx_types` and `vx_vdso` crates;
* `zx_abi.json`: a versioned summary of all of the above.

## Syscall selection

By default, bindings are generated for all syscalls not annotated with
`@internal`, in lexicographic order of their C names. The `-syscalls` flag
instead takes a comma-separated list of C syscall names (e.g.,
`-syscalls=zx_handle_close,zx_channel_read`), giving the exact syscalls for
which bindings are generated and their order within the dispatch table.
Unknown, duplicate, or `@internal` syscalls are rejected.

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

### zx_abi.json

The JSON summary has the following top-level fields:

* `schema_version`: the version of this schema, currently 1;
* `library`: the FIDL library name;
* `consts`: the constants, each with `name`, `rust_type`, and `value`;
* `bits`, `enums`: each with `ir_name`, `rust_name`, `alias_name`,
  `rust_type`, and `members` (given as constants);
* `aliases`: each with `ir_name`, `rust_name`, `alias_name`, and `rust_type`;
* `structs`: each with `ir_name`, `rust_name`, `alias_name`, `size`,
  `alignment`, and `fields` (each with `rust_name`, `rust_type`, and `offset`);
* `syscalls`: in dispatch table order, each with `c_name`, `short_suffix`,
  `upper_name`, `slot`, `category`, `is_vdsocall`, `is_const`, `is_testonly`,
  `noreturn`, `blocking`, `rust_ret`, and `params`. Each parameter has a
  `name`, `rust_type`, AAPCS64 `reg_width` (`w32` or `x64`), and `param_loc`
  (`{"kind": "reg", "index_or_offset": <register index>}` for the first eight
  parameters, and `{"kind": "stack", "index_or_offset": <byte offset>}`
  thereafter).
