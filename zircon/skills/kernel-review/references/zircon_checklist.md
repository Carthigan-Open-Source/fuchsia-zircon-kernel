# Zircon kernel review checklist

Step 4b (Tier 2) checklist. Focus solely on these Zircon-specific checks against
the diff and surrounding code (Step 4a runs `.agents/skills/review/SKILL.md`
later in Tier 3 after Gate 2 passes, or in parallel in `exhaustive` mode).

## Bug-fix regression tests and kernel test hygiene

*   If the commit is a bug fix or behavioral change (rather than a pure
    refactoring/porting change) and does not include a new or updated test,
    check whether a userspace core test (`//zircon/system/utest/core/...`) or
    kernel unit test (`#[unittest::test]`) can be written to demonstrate the fix
    or behavior change.
*   In kernel unit tests (`#[test]` / `#[unittest::test]`), prefer test harness
    macros (`unittest::assert_*`, `expect_*`, `unwrap_ok!`) over `core::assert!`
    or `.unwrap()` which panic the kernel. Inside IRQ-disabled or spinlock
    critical sections, **must** use non-short-circuiting `expect_true!`,
    `expect_eq!`, etc., rather than `assert_*`, so a failure does not
    early-return while holding a spinlock or leaving interrupts disabled.
*   When adding tests for generic or multi-variant primitives (e.g., locks with
    and without Priority Inheritance, or multiple hardware variants), verify
    that test assertions and coverage are symmetric across all variants, and do
    not silently swallow fallible operations with `let _ = ...` (prefer
    `.unwrap()` / `.expect(...)` in tests).

## Cold-path hint placement

Independently of C++ parity, analyze conditional branches across added or
modified Rust functions to identify rare, slow-path, fallback, error/abort,
contention, or diagnostic/logging branches inside hot or inline functions where
calling `core::hint::cold_path()` would improve branch layout and keep fast-path
code generation compact.

## Hard ban on spin loop

Treat any use of `core::hint::spin_loop()` or `std::hint::spin_loop()` in kernel
or shared Zircon Rust code as a **blocking** issue (it is broken on `arm64`
emulators); require `arch_rs::r#yield()` in kernel code (`libarch::r#yield()` in
host/shared builds).

## Macro, bitfield, boot-static, and closure hygiene

*   **Macro hygiene (`$crate::` and `cfg_select!`)**: Ensure types and traits
    referenced inside `macro_rules!` expansions are fully qualified with
    `$crate::` (e.g., `$crate::LockPolicy`) so callers in other modules do not
    need imports, and verify `cfg_select!` invocations handle all target
    architectures (`x86_64`, `aarch64`, `riscv64`).
*   **Bitfield and packed representation limits**: Verify that maximum values
    for bitfields, packed representations, or shifting bounds do not overflow
    into reserved indices (e.g., index 0), and require compile-time assertions
    (`zr::static_assert!`) to validate packed representation limits.
*   **Early-boot statics, DRY helpers, and closure idioms**: Prefer
    `LazyInit<..., lazy_init::NoCheck>` for static variables initialized
    unconditionally during early boot phases (e.g., `LK_INIT_LEVEL_EARLIEST`),
    factor duplicated pointer-provenance extraction or lock-acquisition logic
    across methods/FFI trampolines into shared helpers, and omit unnecessary
    `return` keywords in closure bodies.

## Scope discipline and avoiding transitional churn

Flag unrelated subsystem changes or secondary optimizations bundled into a port
or delicate lock-free/concurrency CL so they can be split into separate CLs, and
question churning transitional single-TU C++ headers or FFI shims that will soon
be deleted altogether when ongoing porting finishes.

## Cross-cutting FFI, API, dead-code, and pinning checks

Especially when Step 3 was skipped (e.g., on FFI-pruning or standalone Rust/C++
CLs), also evaluate the commit against
[ffi_and_api_hygiene.md](ffi_and_api_hygiene.md).
