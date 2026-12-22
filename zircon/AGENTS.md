# Zircon Agent Guide

This guide covers Zircon kernel and library guidance on top of the
repository-wide rules in [`//AGENTS.md`](../AGENTS.md), and routes coding agents
to the canonical checklists enforced by
[`/kernel-review`](skills/kernel-review/SKILL.md).

## Always-on invariants

*   **Never use `spin_loop()`**: `core::hint::spin_loop()` and
    `std::hint::spin_loop()` are broken on `arm64` emulators and are a blocking
    review violation. Use `libarch::r#yield()` instead (in both kernel and
    host/shared builds).
*   **Fallible allocation**: All kernel allocations must be fallible
    (`kalloc::Box`, `try_new`, `fbl::AllocChecker`, `Status::NO_MEMORY`).
*   **Callee-owned FFI**: Place `extern "C"` shims (`cpp_*` / `rust_*`),
    `*_ffi.{cc,h,rs}`, `OpaqueFacade` types, and
    `zr::define_opaque_storage_ffi!` storage in the callee subsystem that owns
    the underlying C++ API, never in a caller's local `*_ffi.{cc,rs}`. Reuse
    existing facades or Rust implementations; never route Rust -> `extern "C"`
    -> Rust.
*   **Explicit `#[repr(...)]` across FFI**: Any Rust type mirrored by C++
    `OpaqueStorage<SIZE, ALIGN>` must specify an explicit `#[repr(C)]`,
    `#[repr(u8)]`, `#[repr(C, u8)]`, or `#[repr(transparent)]` layout and
    assert `size_of` and `align_of` with `zr::static_assert!`.
*   **Borrow lifetimes across blocking, unlock, or teardown**: Never hold
    `&Self`, a non-owning `&Thread`, or a lifetime-unified lock guard across
    blocking, rescheduling, page-fault, deferred-delete, VM-exit, or
    lock-release calls where another CPU or thread can destroy the object or
    write a bare `Freeze` field. Concurrent writes to interior-mutable fields
    do not invalidate `&Self` or `&Thread`, so `&Thread` is sound whenever
    liveness is guaranteed (owning handle, initialized current thread outside
    exit teardown, or lifetime-pinning lock). Scope `*mut Thread` and raw
    subfield accessors to non-owning teardown boundaries, split-locked
    sub-structs without every covering lock, and `arm64` hot-path alignment.
*   **No safe API loopholes**: Every `pub fn` or `extern "C" fn` whose safety
    relies on unchecked caller, boot-phase, interrupt, or CPU-state
    preconditions must be `unsafe` with a `# Safety` doc comment. Enforce
    soundness preconditions on safe APIs with release `assert!()`, never
    `debug_assert!()`.
*   **Kernel build and test scope**: When modifying any file under
    `//zircon/kernel`, build and test `x86` plus any modified arch directory,
    and run `core-tests` (see [Kernel boot tests](#kernel-boot-tests)).
*   **100-column line limit**: Wrap all added `.rs`, `.cc`, and `.h` lines to
    `<= 100` columns, including comments (`//`, `///`, `//!`), strings, and
    macro bodies (which `fx format-code` does not wrap).

## Canonical checklists by task

Read the relevant checklist before finalizing changes in these areas:

Task | Canonical reference
---- | -------------------
Porting C++ to Rust (including `// Safety invariant:` and `fbl::RefCounted` bindgen wrappers) | [`cpp-to-rust-rubric/SKILL.md`](skills/cpp-to-rust-rubric/SKILL.md) and [`cpp_to_rust_checklist.md`](skills/kernel-review/references/cpp_to_rust_checklist.md)
FFI shims, facades, dead-code cleanup, or pinning | [`ffi_and_api_hygiene.md`](skills/kernel-review/references/ffi_and_api_hygiene.md)
Locks, atomics, deferred teardown, or Rust provenance | [`concurrency_and_provenance.md`](skills/kernel-review/references/concurrency_and_provenance.md)
`unsafe` Rust, lock tokens, inline `asm!`, or secrets | [`unsafe_rust_checklist.md`](skills/kernel-review/references/unsafe_rust_checklist.md)
Kernel unit/regression tests, ABI blast radius, macros, or `cold_path()` | [`zircon_checklist.md`](skills/kernel-review/references/zircon_checklist.md)
Hot paths, stack/SafeStack spills, or disassembly | [`performance_codegen.md`](skills/kernel-review/references/performance_codegen.md)
Formatting, `rustdoc` lists, `TODO`s, `clang-tidy`, or `LINT.IfChange` | [`formatting_and_lint.md`](skills/kernel-review/references/formatting_and_lint.md)

## Kernel boot tests

`fx run-boot-test` runs kernel boot tests and provides more control over the
test environment than `fx test`. It is useful to run Zircon's core tests.
`fx core-tests` wraps `fx run-boot-test core-tests.eng`, and
`--kernel-unittest <suite>` runs a kernel `ut` suite (C++ or Rust) instead of
the core tests.

When running QEMU boot tests (`fx run-boot-test`, `fx core-tests`, `fx qemu`)
from a shell command harness or other non-interactive shell:

*   **Detach stdin.** QEMU runs with `-nographic`, which connects the serial
    console to stdin. If it is started from a background job, the shell stops
    it with SIGTTIN/SIGTTOU (state `T` in `ps`, no CPU time) and it looks like
    a hang. Start it with `setsid -w ... </dev/null` (use `-w`/`--wait` so `setsid` blocks until completion).
*   **Disable halt-on-panic.** `fx qemu` (`zircon/scripts/run-zircon`) always
    adds `kernel.halt-on-panic=true`, so a kernel panic halts in the panic
    shell and QEMU never exits. Override it with
    `-c kernel.halt-on-panic=false` (the last value wins). Together with the
    `-no-reboot` that `fx run-boot-test` passes, a panic then makes QEMU exit.
    Only leave `kernel.halt-on-panic=true` when you explicitly intend to
    interact with the panic shell.
*   **Bound and log.** Wrap the command in `timeout` and redirect its output
    to a file. Do not pipe it into `grep`, which hides all progress until QEMU
    exits.
*   **Check the log, not just the exit code.** Look for `All tests passed`
    (kernel `ut` suites) and `[  PASSED  ]` (core-tests). A fully passing run
    can still exit nonzero (e.g. 31 on x64 after `graceful-shutdown`).

```bash
setsid -w timeout 1800 fx run-boot-test core-tests.eng \
  -c kernel.halt-on-panic=false --kernel-unittest <suite> \
  </dev/null > /tmp/boot-test.log 2>&1
```

## Changing syscall structs

Never change the layout, size, or field meaning of a struct that crosses the
stable Zircon syscall boundary in place (for example, `zx_info_*_t` structs,
or anything under `zircon/system/public/zircon/` or `sdk/rust/zx-types`;
structs used only by `@next` syscalls in `zircon/syscalls-next.h` are exempt).
Instead, add a new versioned struct and keep the old one until no callers use
it. Read
[`syscall_struct_versioning.md`](../docs/development/kernel/syscall_struct_versioning.md)
(and the [`zircon-syscall-struct-versioning`](../.agents/skills/zircon-syscall-struct-versioning/SKILL.md)
skill checklist) before making such a change.
