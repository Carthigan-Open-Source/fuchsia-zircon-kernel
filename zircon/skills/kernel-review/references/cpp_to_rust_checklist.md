# C++ to Rust porting checklist

Use this checklist in Step 3b (Tier 2) alongside the Step 3a (Tier 1) output of
`<fuchsia_repo_root>/zircon/skills/babeldiff/SKILL.md` and
[ffi_and_api_hygiene.md](ffi_and_api_hygiene.md). Because Step 4a (Tier 3)
automatically runs `<fuchsia_repo_root>/zircon/skills/cpp-to-rust-rubric/SKILL.md`
on files matching the `fuchsia-zircon-cpp-to-rust` config in
`<fuchsia_repo_root>/.agents/code-review/agent_configs.textproto`, focus here
on parity checks beyond automated `babeldiff` findings and cross-file C++/Rust
gaps.

## Manual comment checks beyond babeldiff

`babeldiff` already aligns inline/header comments (`comment`) and flags
`stale-cpp-reference`, so focus on what it can miss or under-check:

1.  **Struct field and enum variant comments**: All doc comments on C++ struct
    fields and enum variants are copied to the Rust definitions. When two C++
    types merge into one Rust type or a struct moves between headers, preserve
    doc comments from all source declarations.
2.  **Non-trivial inline "why" comments**: Spot-check important algorithmic or
    invariant comments inside C++ function bodies that `babeldiff` did not pair
    or flag.
3.  **Stale cross-references, positional warnings, identifiers, and syntax**:
    Apply the canonical ported/moved comment accuracy rules in
    [ffi_and_api_hygiene.md](ffi_and_api_hygiene.md#api-complexity-and-comment-hygiene).
4.  **No references or comparisons to deleted C++**: Confirm any remaining
    comments beyond `babeldiff`'s `stale-cpp-reference` check state invariants
    in present terms rather than citing C++ code deleted in the same CL (e.g.,
    a `DEBUG_ASSERT` from a deleted `.cc` file).
5.  **Facade header comments and variant accuracy**:
    *   New Rust facade methods for unported C++ functions must copy the C++
        `.h` declaration doc comments verbatim rather than inventing new
        summaries.
    *   Verify comments copied between `*_locked` and unlocked variants
        accurately reflect whether the lock was just released, and do not
        reference obsolete lock types (e.g., calling a mutex a spinlock).
    *   Ensure temporary shim `TODO` markers follow the
        `TODO(https://fxbug.dev/...):` rule in
        [formatting_and_lint.md](formatting_and_lint.md).

## Preserving C++ tests and 1:1 test parity

1.  **Keep C++ tests while FFI facades remain**: Existing C++ unit test files
    (`*_tests.cc` / `UNITTEST(...)`) must **not** be deleted in the same CL that
    ports a component or adds Rust unit tests while C++ headers or FFI facades
    remain, unless both fundamentally cannot coexist. C++ tests validate the FFI
    shims/facades and behavioral parity until facades are pruned in a follow-up
    CL. Conversely, when a CL **completely deletes** the C++ implementation and
    headers (leaving no C++ FFI shims or facades) and the Rust test suite
    exercises the full path end-to-end, retire the duplicate `*_tests.cc` file
    in the same CL and give the Rust test suite the canonical `<name>_tests`
    name (without a `_rust` suffix).
2.  **1:1 test case and parameterized variant parity**: Enumerate every
    `TEST`/`UNITTEST` in the C++ test file, and every enum variant or mode in
    parameterized test helpers (e.g., `Signal::kKill` and `Signal::kSuspend`),
    and verify each is ported to the Rust test suite whenever the underlying
    Rust APIs are available.
3.  **No redundant C++ layout `static_assert`s in `*_tests.cc`**: When
    `zr::static_assert!` (`size_of`, `align_of`, `offset_of!`) in Rust already
    verifies layout against `bindgen`, do not move or duplicate C++-only
    `static_assert(offsetof(...))` checks into `*_tests.cc`.

## Struct and state fidelity

1.  **Type changes and atomics require an actual concurrent race**: Plain C++
    fields or globals must not be silently changed to `Atomic*` (or duplicated
    in a parallel shadow wrapper like `AtomicFoo` that can lose sync with `Foo`)
    when the C++ original used non-atomic reads/writes, especially when
    `#[unsafe(export_name = "...")]` shares the symbol with non-atomic C++
    declarations. Changing a non-atomic type to `Atomic*` is allowed **only when
    there is an actual concurrent read/write access that would otherwise be a
    data race (UB) in Rust, accompanied by a comment justifying why `Atomic*` is
    required** (without unacceptable benchmark overhead). A comment merely
    explaining why `Ordering::Relaxed` is sufficient on a global written once
    during single-threaded boot before secondary CPUs start proves there is *no*
    concurrent race and does **not** justify `Atomic*`. When genuine C++ atomics
    are ported, prefer matching typed kernel atomics (`AtomicCpuMask`,
    `AtomicBool`, `AtomicPtr<T>`, `zr::AtomicConstPtr<T>`) over raw integer
    atomics.
2.  **No dropped fields, downgraded types, or hand-rolled intrusive lists**:
    Flag omitted C++ struct fields (even if unused by functions in the current
    CL), helper types (e.g., `EventLimiter`) replaced with raw primitives, or
    C++ `fbl` intrusive containers (`DoublyLinkedList`, `SinglyLinkedList`,
    `WAVLTree`) replaced with hand-rolled raw-pointer linked lists when Rust
    `fbl` intrusive containers exist (for `fbl::RefPtr<ConcreteSubType>`
    retention, see [ffi_and_api_hygiene.md](ffi_and_api_hygiene.md)). Defer
    cross-object API/ownership restructures until C++ counterparts are removed
    unless strictly required to avoid UB in Rust.
3.  **Derived default values**: Ensure default values derived from C++ struct
    initializers or configuration objects (e.g.,
    `BootOptions{}.pmm_checker_action`) are not replaced with hardcoded
    constants in Rust.
4.  **Strict C++ `private:` visibility parity**: Keep ported C++ `private:`
    methods and constructors at the narrowest Rust visibility following the
    visibility rule in [ffi_and_api_hygiene.md](ffi_and_api_hygiene.md).
5.  **Moved-from `optional` and secret-state parity**: A `cpp_*_take_*` shim
    that moves a value out of a `std::optional` / `ktl::optional` must call
    `opt.reset()` afterwards, because a moved-from `optional` still reports
    `has_value()` and still runs the payload destructor. Ports of secret-bearing
    or cryptographic types must also satisfy the scrubbing rules in
    [unsafe_rust_checklist.md](unsafe_rust_checklist.md#secret-bearing-types-and-cryptographic-context-scrubbing).
6.  Also verify `#[repr(...)]` / `OpaqueStorage` safety, pinning fidelity, FFI
    enum pinning, and `TA_REQ` capability shims in
    [ffi_and_api_hygiene.md](ffi_and_api_hygiene.md).

## C++ inheritance and class naming

1.  When porting a C++ derived class (e.g., `Derived : public Base`), do not
    flatten/inline the shared base class into the derived struct; convert C++
    inheritance into a Rust trait and/or composed member to preserve intent.
2.  When a C++ class delegates its implementation over FFI to Rust, keep the
    original C++ class name (e.g., `class RunQueue`) rather than renaming it to
    `RustFoo` (`RustRunQueue`), which implies two separate types.
3.  Conversely, when a Rust shim/facade wraps an unported C++ concrete class
    (e.g., `VmSlotPageStorage`, `VmLz4Compressor`), name the Rust struct after
    the C++ class directly rather than `CppFoo` plus a `pub type Foo = CppFoo`
    alias.

## Idiomatic Rust signatures and in-tree utilities

1.  **Standard-library and in-tree utilities**: Prefer standard-library and
    existing in-tree utilities (`core::mem::DropGuard`, `zr::InlineFn` /
    `zr::SendInlineFnMut`, `Box::try_pin_init`, `write_pin_init`,
    `pin_init::pin_init_array_from_fn`, `fbl::Vector::truncate`,
    `&CStr` with `{:s}` in `kprint!`,
    `DurationMono::from_seconds(1).into_nanos()`, `div_ceil`, and
    `UnsafeCell::get_mut()` when holding `Pin<&mut Self>`) over hand-rolled
    `Drop` cleanup structs, bespoke `(func, ctx)` closure erasure structs and
    `extern "C"` trampolines, hand-rolled `unsafe` closures,
    hand-written ceiling divisions (`(n + d - 1) / d`), magic numbers
    (`1_000_000_000`), or raw pointer dereferences in `Drop`. (For nullable
    empty C/FFI slices, use `zr::slice_from_raw_parts[_mut]` per
    [unsafe_rust_checklist.md](unsafe_rust_checklist.md).)
2.  **`snprintf` length hygiene**: When C++ formats a stack buffer via
    `snprintf(buf, sizeof(buf), ...)` for a Rust FFI function taking
    `(const char*, size_t)` that truncates to `ZX_MAX_NAME_LEN - 1`, pass
    `strlen(buf)` rather than manually clamping `snprintf`'s `int` return value.
3.  **Uninitialized out-buffers and signed C return casts**: Take
    `&mut [MaybeUninit<u8>]` rather than `&mut [u8]` for destination/output byte
    buffers (e.g., compression, decompression, or VMO/crashlog reads) so callers
    do not have to zero-initialize buffers up front. Never cast signed C/FFI
    return values (`c_int` / `ssize_t`, e.g., `FILE::write`) directly `as usize`
    without clamping or checking `< 0` (e.g., `max(res, 0) as usize`), which
    sign-extends negative errors into huge unsigned counts.
4.  **Existing types to format text**: Do not write a custom buffer or console
    sink implementing `core::fmt::Write`, in tests either (thin test adapters
    like a shared `RefCell` wrapper are fine). In the kernel, use:
    *   `fbl::StringBuffer<N>` for a buffer that stores its bytes inline. `N`
        includes the null terminator. Read it with `valid_utf8_prefix()`,
        `as_cstr()` or as bytes.
    *   `fbl::NameArray::from_fmt` for an object name. It also stores its bytes
        inline.
    *   `libc::stdio::StringFile` to write into an existing `&mut [u8]`, or to
        pass a `FILE*` to C++ (`with_file`).
    *   `debug::KernelConsoleWriter` where a `core::fmt::Write` has to print to
        the console. Otherwise use `kprint!`.
    *   `kprint::kformat!`, which is a macro and not a type, to format into a
        `&mut [u8]` without `core::fmt`.

    Check these points:
    *   All but `KernelConsoleWriter` drop what does not fit and report no
        error. They can cut a UTF-8 character in half, so do not use
        `from_utf8_unchecked` on the result. `StringBuffer::valid_utf8_prefix()`
        leaves out the incomplete character.
    *   A large inline buffer in a local variable uses that much kernel stack.
        If there is existing memory to write to, use `StringFile`.

## Behavioral, debug-switch, branch-hint, and control-flow parity

1.  **Branch hints, `#[inline]`, and `#[must_use]` parity**: Preserve C++
    `unlikely(...)` and `likely(...)` branch hints using
    `core::hint::cold_path()` (see
    [Cold-path hint placement](zircon_checklist.md#cold-path-hint-placement)).
    Add `#[inline]` to trivial accessors or hot-path methods to match C++ `inline`
    definitions or sibling Rust methods, and annotate Rust types or functions
    with `#[must_use]` (or `#[must_use = "..."]`) when they represent saved
    state, guards, or results that must not be silently dropped (e.g., saved
    interrupt state, try-acquire results), matching C++ `[[nodiscard]]` or
    `__WARN_UNUSED_RESULT`.
2.  **`ASSERT` vs. `DEBUG_ASSERT` and fail-fast parity**: Flag unintended
    upgrades of `DEBUG_ASSERT` to `ASSERT` or `debug_assert!` to `assert!`
    (especially when `assert!` calls an FFI function like `ints_disabled()` in a
    hot path), flag replacing a C++ release-build silent return on null
    (`DEBUG_ASSERT(p); if (!p) return;`) with an unconditional `.unwrap()`, and
    conversely flag unintended *downgrades* of C++ release-build panics to
    `.ok()` + `debug_assert!` or moving top-of-function single-init
    `ASSERT(!instance_)` checks after side-effecting mutations. When a safe Rust
    function adds a non-debug `assert!` or saturating `c_int::try_from` check
    absent from C++ because safe callers could pass arbitrary slice lengths into
    an `unsafe` C call, require a comment explaining why soundness requires it.
3.  **Compile-time debug, feature gates, and trace macros**: Do not hardcode C++
    `LK_DEBUGLEVEL` checks (e.g., `WAIT_QUEUE_VALIDATION`) to `false` in Rust;
    wire them to `cfg!(...)`. Verify `#[cfg(...)]` and `BUILD.gn` gates (such as
    KASAN/sanitizer or `kernel_no_userabi` configs) match C++ build conditions
    rather than compiling out needed modules, and ensure cross-language
    conditional compilation matches across FFI boundaries (e.g., if Rust FFI
    declarations or exports are gated by `#[cfg(target_arch = "x86_64")]`, the
    corresponding C++ declarations and `#include`s in `*_ffi.{cc,h}` must be
    guarded by `#if ARCH_X86`). For trace macros and conditionally compiled
    logging (e.g., `oom_ktrace_duration!`), verify the exact C++ release-build
    expansion so C++ macros that unconditionally emit runtime traces in certain
    configurations are not compiled out by overly strict `cfg!(...)` gates. In
    C++ headers using `<zircon/assert.h>`, use `#if ZX_DEBUG_ASSERT_IMPLEMENTED`
    consistently.
4.  **Control-flow, panic formatting, and helper parity**: Keep function
    boundaries and control flow aligned with C++ (avoid inventing extra helper
    functions like `flush_range` or manual
    `if cond { #[cold] #[inline(never)] fn panic_*() -> ! { panic!(...) } }`
    invariant wrappers when inline code, `panic!`, or Zircon's `assert!` (which
    already emits its `__assert_failed` panic path cold and out-of-line)
    suffices, and flag edits to existing functions outside the scope of the
    port). Use existing string-formatting helpers (e.g.,
    `page_state_to_string(state)`) instead of `{:?}` (`Debug`) when matching C++
    panic/log messages, and omit trailing `\n` in Rust `panic!` messages.
5.  **Hardware wait and mitigation ordering**: When porting sensitive hardware
    synchronization, CPU vulnerability mitigations (e.g., RSB stuffing via
    `x86_ras_fill`), or idle wait sequences (e.g., `MONITOR`/`MWAIT`), strictly
    preserve the exact statement ordering of the C++ original. Do not hoist
    function calls, global memory loads, timestamp sampling, or tracing scopes
    into an armed hardware wait window, and do not place them between a
    mitigation macro/call and the sensitive instruction it protects.
