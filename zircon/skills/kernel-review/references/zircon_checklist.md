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
*   Verify a bug-fix test genuinely fails without the fix with lockdep off and
    without relying on `debug_assert!` (i.e., it also fails on
    `lk_debug_level_0`). A test that only trips lockdep or a `debug_assert!`
    does not fail where those are off. When the trigger cannot be reached at
    runtime (e.g., it needs a precise race or interleaving), the commit message
    must say so explicitly rather than present the test as a regression test.
*   In kernel unit tests (`#[unittest::suite]` / `#[unittest::test]`), use test
    harness macros (`unittest::assert_*`, `expect_*`, `assert_ok!`,
    `expect_ok!`, `unwrap_ok!`, `unwrap_some!`) rather than `core::assert!`,
    `.unwrap()`, or `.expect(...)`, which panic the kernel instead of failing
    the test. Because those macros expand to `record_failure!()` and `return
    false`, they cannot be used directly in a spawned
    `extern "C" fn(...) -> i32` thread entry; wrap the thread body in
    `unittest::subtest!` and report its `bool` result back to the test (and
    never `.unwrap()` / `.expect(...)` inside the thread either). A helper
    function that uses these macros should be annotated with
    `#[unittest::test_helper]` and declared `-> bool`, which gives it its own
    status and makes it return whether its assertions passed, rather than
    wrapping its body in a `subtest!` closure. Inside
    IRQ-disabled or spinlock critical sections, **must** use non-short-circuiting
    `expect_true!`, `expect_eq!`, etc., rather than `assert_*`, so a failure
    does not early-return while holding a spinlock or leaving interrupts
    disabled.
*   Outside such critical sections, enforce every precondition of a following
    `unsafe` block with a short-circuiting `assert_*!` / `unwrap_ok!`, never
    `expect_*!`: `expect_*!` records the failure and keeps going into the
    `unsafe` code with the precondition violated. Inside an IRQ-disabled or
    spinlock section (where early return is forbidden), check with `expect_*!`,
    then skip the `unsafe` block on failure (`if cond { unsafe { ... } }`).
*   Keep tests bounded and self-cleaning: give every wait a deadline rather than
    waiting forever, prefer stack fixtures (`stack_pin_init!`) over heap or
    global state, and register cleanup with `core::mem::DropGuard` *before* the
    first early return (`assert_*!`, `?`) so a failing test does not leak
    threads, timers, or locks.
*   Do not wait for `TaskRuntimeStats` (or other scheduler accounting) to change
    in a bare `thread::r#yield()` loop: thread stats are updated only as threads
    change state, so the loop can spin indefinitely. Block on an event or sleep,
    and bound the wait with a deadline.
*   When adding tests for generic or multi-variant primitives (e.g., locks with
    and without Priority Inheritance, or multiple hardware variants), verify
    that test assertions and coverage are symmetric across all variants, and do
    not silently swallow fallible operations with `let _ = ...` (check them with
    `assert_ok!` / `expect_ok!` / `unwrap_ok!` in kernel suites; `.unwrap()` /
    `.expect(...)` are for userspace and host `#[test]` suites).

## Userspace ABI blast radius and soft transitions

When a kernel change adapts existing userspace code or tests in the same CL (a
sign that an assumption about kernel behavior changed):

*   **Audit every holder of the old assumption**, not only the code the CL
    happens to touch: search `sdk/`, `src/`, `zircon/system/`, `third_party/`,
    and sibling repositories (e.g., `vendor/`), including sibling language
    implementations of the same logic (C++, Rust, Go) and SDK surfaces that
    out-of-tree code builds against.
*   **Make userspace adaptations work on both old and new kernels for
    ABI-visible changes** (SDK surfaces, prebuilts, or other behavior that does
    not ship atomically with the kernel) so the change can soft-transition:
    prebuilts, SDK consumers, and rollbacks run new userspace on an old kernel
    and old userspace on a new one. (Purely in-tree behavior shipped atomically
    with the kernel does not need dual-kernel compatibility.)
*   **State compatibility and landing order in the commit message**: which side
    must land first, what happens with each old/new pairing, and when the
    compatibility path can be removed.

## Cold-path hint placement

Independently of C++ parity, analyze conditional branches across added or
modified Rust functions to identify rare, slow-path, fallback, error/abort,
contention, or diagnostic/logging branches inside hot or inline functions where
calling `core::hint::cold_path()` would improve branch layout and keep fast-path
code generation compact.

## Hard ban on spin loop

Treat any use of `core::hint::spin_loop()` or `std::hint::spin_loop()` in kernel
or shared Zircon Rust code as a **blocking** issue (it is broken on `arm64`
emulators); require `libarch::r#yield()` (in both kernel and host/shared
builds).

## Macro, bitfield, and boot-static hygiene

*   **Macro hygiene (`$crate::` and `cfg_select!`)**: Ensure types and traits
    referenced inside `macro_rules!` expansions are fully qualified with
    `$crate::` (e.g., `$crate::LockPolicy`) so callers in other modules do not
    need imports, and verify `cfg_select!` invocations handle all target
    architectures (`x86_64`, `aarch64`, `riscv64`).
*   **Bitfield and packed representation limits**: Verify that maximum values
    for bitfields, packed representations, or shifting bounds do not overflow
    into reserved indices (e.g., index 0), and require compile-time assertions
    (`zr::static_assert!`) to validate packed representation limits.
*   **Early-boot statics and DRY helpers**: Prefer
    `LazyInit<..., lazy_init::NoCheck>` for static variables initialized
    unconditionally during early boot phases (e.g., `LK_INIT_LEVEL_EARLIEST`),
    and factor duplicated pointer-provenance extraction or lock-acquisition
    logic across methods/FFI trampolines into shared helpers.

## Avoiding transitional and core-subsystem churn

Question churning transitional single-TU C++ headers or FFI shims that will soon
be deleted altogether when ongoing porting finishes. For speculative
optimizations, tuning changes, or invasive additions to sensitive core
subsystems (`timer`, `scheduler`, `vm`, `arch`), check whether simpler local
state avoids core-subsystem churn (bundled out-of-scope edits are checked in
Step 1).

## Cross-cutting FFI, API, dead-code, and pinning checks

Especially when Step 3 was skipped (e.g., on FFI-pruning or standalone Rust/C++
CLs), also evaluate the commit against
[ffi_and_api_hygiene.md](ffi_and_api_hygiene.md).
